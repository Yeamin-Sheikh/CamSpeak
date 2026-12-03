//! Native Windows 11 System Tray icon with dynamic status colors, live hover tooltips,
//! and right-click context menu.
//!
//! Why native Win32 `Shell_NotifyIconW` instead of third-party tray wrappers:
//! - Properly populates `NOTIFYICONDATAW.cbSize` (required on Windows 11 Build 26300+, where
//!   `cbSize = 0` causes `Shell_NotifyIconW(NIM_ADD)` to silently reject registration).
//! - Sets a stable `NIF_GUID` so Windows 11 remembers pinned taskbar placement across updates.
//! - Listens for `TaskbarCreated` so restarting Windows Explorer automatically restores the icon.
//! - Dynamically updates icon color (gray idle, blue connecting, emerald connected, amber paused,
//!   red error) and plain-English hover tooltip with device name or error details.

use camspeak_core::stats::{ConnectionState, TelemetrySnapshot};
use std::cell::RefCell;
use std::mem::size_of;
use std::sync::mpsc::Sender;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Shell::{
    NIF_GUID, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY, NOTIFYICONDATAW,
    Shell_NotifyIconW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreateIcon, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyIcon,
    DestroyMenu, DestroyWindow, GetCursorPos, HICON, MF_CHECKED, MF_DISABLED, MF_GRAYED,
    MF_SEPARATOR, MF_STRING, PostMessageW, RegisterClassW, RegisterWindowMessageW,
    SetForegroundWindow, SetMenuDefaultItem, TPM_BOTTOMALIGN, TPM_LEFTALIGN, TPM_NONOTIFY,
    TPM_RETURNCMD, TrackPopupMenu, WM_LBUTTONDBLCLK, WM_LBUTTONUP, WM_NULL, WM_RBUTTONUP,
    WM_USER, WNDCLASSW, WS_EX_TOOLWINDOW, WS_OVERLAPPED,
};
use windows_core::{GUID, HSTRING, PCWSTR};

const WM_TRAY_CALLBACK: u32 = WM_USER + 478;
const TRAY_UID: u32 = 1;

// Stable GUID identifying CamSpeak's tray icon in Windows 11 taskbar settings.
const TRAY_GUID: GUID = GUID::from_u128(0x6C4B91E2_2F85_4E7A_B3D1_9F428C10A785);

const CMD_OPEN: u32 = 1001;
const CMD_RECONNECT: u32 = 1002;
const CMD_TOGGLE_PAUSE: u32 = 1003;
const CMD_TOGGLE_MUTE: u32 = 1004;
const CMD_CHECK_UPDATES: u32 = 1005;
const CMD_EXIT: u32 = 1006;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayVisualState {
    Idle,
    Connecting,
    Connected,
    Paused,
    Error,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrayStatusSnapshot {
    pub visual: TrayVisualState,
    pub tooltip: String,
    pub menu_status_line: String,
    pub video_paused: bool,
    pub audio_muted: bool,
    pub connected: bool,
    pub app_version: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayAction {
    OpenWindow,
    Reconnect,
    TogglePause,
    ToggleMute,
    CheckUpdates,
    Exit,
}

/// Computes the exact tray icon color, plain-English hover tooltip, and menu header line
/// from live CamSpeak telemetry.
pub fn compute_tray_status(snap: &TelemetrySnapshot, app_version: &str) -> TrayStatusSnapshot {
    let latest_err = snap.recent_errors.first();
    let device_label = if !snap.phone_name.trim().is_empty() {
        snap.phone_name.trim().to_string()
    } else if !snap.phone_model.trim().is_empty() {
        snap.phone_model.trim().to_string()
    } else {
        "Android phone".to_string()
    };

    let transport_label = match snap.transport.as_str() {
        "usb" => "USB",
        "wifi" => "Wi-Fi",
        _ => "",
    };

    let (visual, tooltip, menu_line, connected) = match snap.state {
        ConnectionState::Streaming => {
            if snap.video_paused {
                (
                    TrayVisualState::Paused,
                    format!("CamSpeak - Connected to {device_label} (Camera paused)"),
                    format!("Connected: {device_label} (Paused)"),
                    true,
                )
            } else {
                let mut detail = Vec::new();
                if !transport_label.is_empty() {
                    detail.push(transport_label.to_string());
                }
                if snap.video_height > 0 {
                    detail.push(format!("{}p {:.0}fps", snap.video_height, snap.video_fps.max(0.0)));
                }
                if snap.audio_muted {
                    detail.push("Mic muted".to_string());
                }
                let suffix = if detail.is_empty() {
                    String::new()
                } else {
                    format!(" ({})", detail.join(", "))
                };
                (
                    TrayVisualState::Connected,
                    format!("CamSpeak - Connected to {device_label}{suffix}"),
                    format!("Connected: {device_label}{suffix}"),
                    true,
                )
            }
        }
        ConnectionState::Pairing => (
            TrayVisualState::Connecting,
            "CamSpeak - Connecting to phone...".to_string(),
            "Status: Connecting...".to_string(),
            false,
        ),
        ConnectionState::Reconnecting => (
            TrayVisualState::Connecting,
            "CamSpeak - Reconnecting to phone...".to_string(),
            "Status: Reconnecting...".to_string(),
            false,
        ),
        ConnectionState::Error => {
            let err_text = latest_err
                .map(|e| format!("{}: {}", e.title, e.reason))
                .unwrap_or_else(|| "Connection error".to_string());
            (
                TrayVisualState::Error,
                format!("CamSpeak - Error: {err_text}"),
                format!("Error: {}", latest_err.map(|e| e.title.as_str()).unwrap_or("Connection issue")),
                false,
            )
        }
        ConnectionState::Listening => {
            // Surface active non-recoverable or recent error clearly on hover while idle.
            if let Some(err) = latest_err {
                if matches!(
                    err.severity,
                    camspeak_core::error::ErrorSeverity::Error
                        | camspeak_core::error::ErrorSeverity::Fatal
                ) {
                    (
                        TrayVisualState::Error,
                        format!("CamSpeak - Error: {} - {}", err.title, err.reason),
                        format!("Error: {}", err.title),
                        false,
                    )
                } else {
                    (
                        TrayVisualState::Idle,
                        "CamSpeak - Idle (waiting for phone)".to_string(),
                        format!("CamSpeak v{app_version} - Idle"),
                        false,
                    )
                }
            } else {
                (
                    TrayVisualState::Idle,
                    "CamSpeak - Idle (waiting for phone)".to_string(),
                    format!("CamSpeak v{app_version} - Idle"),
                    false,
                )
            }
        }
    };

    TrayStatusSnapshot {
        visual,
        tooltip: truncate_tooltip(&tooltip),
        menu_status_line: truncate_tooltip(&menu_line),
        video_paused: snap.video_paused,
        audio_muted: snap.audio_muted,
        connected,
        app_version: app_version.to_string(),
    }
}

fn truncate_tooltip(s: &str) -> String {
    // Windows `NOTIFYICONDATAW.szTip` holds 128 UTF-16 code units including the NUL terminator.
    const MAX_CHARS: usize = 124;
    let chars: Vec<char> = s.chars().collect();
    if chars.len() <= MAX_CHARS {
        s.to_string()
    } else {
        let head: String = chars[..MAX_CHARS - 3].iter().collect();
        format!("{head}...")
    }
}

/// Renders a crisp 32x32 4x4-supersampled CamSpeak geometric badge icon (rounded tile, camera
/// lens ring, pupil dot, and acoustic wave arc) in the state's exact status color.
fn build_state_hicon(state: TrayVisualState) -> Result<HICON, String> {
    let (br, bg, bb): (f32, f32, f32) = match state {
        TrayVisualState::Idle => (100.0, 116.0, 139.0),      // Neutral slate gray (#64748B)
        TrayVisualState::Connecting => (2.0, 132.0, 199.0),  // Sky blue (#0284C7)
        TrayVisualState::Connected => (16.0, 185.0, 129.0),  // Emerald green (#10B981)
        TrayVisualState::Paused => (217.0, 119.0, 6.0),      // Warm amber (#D97706)
        TrayVisualState::Error => (220.0, 38.0, 38.0),       // Alert red (#DC2626)
    };

    const SIZE: usize = 32;
    let mut bgra = vec![0u8; SIZE * SIZE * 4];
    let mut and_mask = vec![0u8; (SIZE * SIZE) / 8];

    for py in 0..SIZE {
        for px in 0..SIZE {
            let mut acc_r = 0.0f32;
            let mut acc_g = 0.0f32;
            let mut acc_b = 0.0f32;
            let mut acc_a = 0.0f32;

            // 4x4 supersampling keeps curved lens rings and rounded corners crisp at 16-32 px.
            for sy in 0..4 {
                for sx in 0..4 {
                    let x = (px as f32 + (sx as f32 + 0.5) * 0.25) * 2.0; // 0..64 design space
                    let y = (py as f32 + (sy as f32 + 0.5) * 0.25) * 2.0;

                    // Rounded square badge: [3..61] with corner radius 15
                    let dx = (x - 32.0).abs() - 14.0;
                    let dy = (y - 32.0).abs() - 14.0;
                    let qx = dx.max(0.0);
                    let qy = dy.max(0.0);
                    let sdf_tile = (qx * qx + qy * qy).sqrt() + dx.max(dy).min(0.0) - 15.0;

                    if sdf_tile <= 0.0 {
                        // Camera lens center at (27, 32): outer ring r=11.5 (stroke 3.8), pupil r=4.4
                        let ldx = x - 27.0;
                        let ldy = y - 32.0;
                        let lr = (ldx * ldx + ldy * ldy).sqrt();
                        let on_ring = (lr - 11.5).abs() <= 2.2;
                        let on_pupil = lr <= 4.3;

                        // Two acoustic wave arcs on right side centered around (29, 32)
                        let wdx = x - 29.0;
                        let wdy = y - 32.0;
                        let wr = (wdx * wdx + wdy * wdy).sqrt();
                        let angle = wdy.atan2(wdx).abs();
                        let on_wave1 = (wr - 18.5).abs() <= 2.1 && wdx > 8.0 && angle <= 0.72;
                        let on_wave2 = (wr - 25.0).abs() <= 2.0 && wdx > 12.0 && angle <= 0.62;

                        if on_ring || on_pupil || on_wave1 || on_wave2 {
                            acc_r += 255.0;
                            acc_g += 255.0;
                            acc_b += 255.0;
                            acc_a += 1.0;
                        } else {
                            acc_r += br;
                            acc_g += bg;
                            acc_b += bb;
                            acc_a += 1.0;
                        }
                    }
                }
            }

            let samples = 16.0;
            let a = (acc_a / samples).clamp(0.0, 1.0);
            let idx = (py * SIZE + px) * 4;
            if acc_a > 0.0 {
                let r = (acc_r / acc_a).clamp(0.0, 255.0) as u8;
                let g = (acc_g / acc_a).clamp(0.0, 255.0) as u8;
                let b = (acc_b / acc_a).clamp(0.0, 255.0) as u8;
                bgra[idx] = b;
                bgra[idx + 1] = g;
                bgra[idx + 2] = r;
                bgra[idx + 3] = (a * 255.0).round() as u8;
            }
            if a < 0.05 {
                let bit_index = py * SIZE + px;
                and_mask[bit_index / 8] |= 0x80 >> (bit_index % 8);
            }
        }
    }

    let hicon = unsafe {
        CreateIcon(
            None,
            SIZE as i32,
            SIZE as i32,
            1,
            32,
            and_mask.as_ptr(),
            bgra.as_ptr(),
        )
    }
    .map_err(|e| format!("CreateIcon failed: {e}"))?;

    Ok(hicon)
}

struct TrayShared {
    action_tx: Sender<TrayAction>,
    status: TrayStatusSnapshot,
    taskbar_created_msg: u32,
    icon_idle: HICON,
    icon_connecting: HICON,
    icon_connected: HICON,
    icon_paused: HICON,
    icon_error: HICON,
}

impl TrayShared {
    fn hicon_for(&self, state: TrayVisualState) -> HICON {
        match state {
            TrayVisualState::Idle => self.icon_idle,
            TrayVisualState::Connecting => self.icon_connecting,
            TrayVisualState::Connected => self.icon_connected,
            TrayVisualState::Paused => self.icon_paused,
            TrayVisualState::Error => self.icon_error,
        }
    }
}

thread_local! {
    static TRAY_STATE: RefCell<Option<TrayShared>> = const { RefCell::new(None) };
}

pub struct NativeTray {
    hwnd: HWND,
}

impl NativeTray {
    pub fn create(
        initial: TrayStatusSnapshot,
        action_tx: Sender<TrayAction>,
    ) -> Result<Self, String> {
        let icon_idle = build_state_hicon(TrayVisualState::Idle)?;
        let icon_connecting = build_state_hicon(TrayVisualState::Connecting)?;
        let icon_connected = build_state_hicon(TrayVisualState::Connected)?;
        let icon_paused = build_state_hicon(TrayVisualState::Paused)?;
        let icon_error = build_state_hicon(TrayVisualState::Error)?;

        let class_name = HSTRING::from("CamSpeakNativeTrayClassV1");
        let hinstance = unsafe { GetModuleHandleW(None) }
            .map_err(|e| format!("GetModuleHandleW failed: {e}"))?;
        let taskbar_created_msg =
            unsafe { RegisterWindowMessageW(PCWSTR(HSTRING::from("TaskbarCreated").as_ptr())) };

        let wc = WNDCLASSW {
            lpfnWndProc: Some(tray_wnd_proc),
            hInstance: hinstance.into(),
            lpszClassName: PCWSTR(class_name.as_ptr()),
            ..Default::default()
        };
        unsafe {
            let _ = RegisterClassW(&wc);
        }

        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_TOOLWINDOW,
                PCWSTR(class_name.as_ptr()),
                PCWSTR(HSTRING::from("CamSpeakTrayHost").as_ptr()),
                WS_OVERLAPPED,
                0,
                0,
                0,
                0,
                None,
                None,
                hinstance,
                None,
            )
        }
        .map_err(|e| format!("CreateWindowExW for tray failed: {e}"))?;

        let init_visual = initial.visual;
        let init_tooltip = initial.tooltip.clone();
        let init_hicon = match init_visual {
            TrayVisualState::Idle => icon_idle,
            TrayVisualState::Connecting => icon_connecting,
            TrayVisualState::Connected => icon_connected,
            TrayVisualState::Paused => icon_paused,
            TrayVisualState::Error => icon_error,
        };

        TRAY_STATE.with(|slot| {
            *slot.borrow_mut() = Some(TrayShared {
                action_tx,
                status: initial,
                taskbar_created_msg,
                icon_idle,
                icon_connecting,
                icon_connected,
                icon_paused,
                icon_error,
            });
        });

        let ok = unsafe { add_or_update_notify_icon(hwnd, NIM_ADD, init_hicon, &init_tooltip) };
        if !ok {
            // Fallback without NIF_GUID in case an older shell registration collides on the GUID.
            let ok_fallback =
                unsafe { add_or_update_notify_icon_no_guid(hwnd, NIM_ADD, init_hicon, &init_tooltip) };
            if !ok_fallback {
                let _ = unsafe { DestroyWindow(hwnd) };
                return Err("Shell_NotifyIconW(NIM_ADD) failed".to_string());
            }
        }

        tracing::info!("Windows System Tray icon registered cleanly");
        Ok(Self { hwnd })
    }

    pub fn update(&self, next: TrayStatusSnapshot) {
        let mut changed_icon_or_tip = false;
        let mut hicon = HICON::default();
        let mut tip = String::new();

        TRAY_STATE.with(|slot| {
            if let Some(shared) = slot.borrow_mut().as_mut() {
                if shared.status != next {
                    changed_icon_or_tip =
                        shared.status.visual != next.visual || shared.status.tooltip != next.tooltip;
                    shared.status = next;
                    hicon = shared.hicon_for(shared.status.visual);
                    tip = shared.status.tooltip.clone();
                }
            }
        });

        if changed_icon_or_tip {
            unsafe {
                if !add_or_update_notify_icon(self.hwnd, NIM_MODIFY, hicon, &tip) {
                    let _ = add_or_update_notify_icon_no_guid(self.hwnd, NIM_MODIFY, hicon, &tip);
                }
            }
        }
    }
}

impl Drop for NativeTray {
    fn drop(&mut self) {
        unsafe {
            let mut nid = NOTIFYICONDATAW {
                cbSize: size_of::<NOTIFYICONDATAW>() as u32,
                hWnd: self.hwnd,
                uID: TRAY_UID,
                uFlags: NIF_GUID,
                guidItem: TRAY_GUID,
                ..Default::default()
            };
            if !Shell_NotifyIconW(NIM_DELETE, &nid).as_bool() {
                nid.uFlags = Default::default();
                let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
            }
            let _ = DestroyWindow(self.hwnd);
        }

        TRAY_STATE.with(|slot| {
            if let Some(shared) = slot.borrow_mut().take() {
                unsafe {
                    let _ = DestroyIcon(shared.icon_idle);
                    let _ = DestroyIcon(shared.icon_connecting);
                    let _ = DestroyIcon(shared.icon_connected);
                    let _ = DestroyIcon(shared.icon_paused);
                    let _ = DestroyIcon(shared.icon_error);
                }
            }
        });
    }
}

fn fill_sz_tip(dst: &mut [u16; 128], text: &str) {
    dst.fill(0);
    for (i, unit) in text.encode_utf16().take(127).enumerate() {
        dst[i] = unit;
    }
}

unsafe fn add_or_update_notify_icon(
    hwnd: HWND,
    message: windows::Win32::UI::Shell::NOTIFY_ICON_MESSAGE,
    hicon: HICON,
    tooltip: &str,
) -> bool {
    let mut nid = NOTIFYICONDATAW {
        cbSize: size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: TRAY_UID,
        uFlags: NIF_MESSAGE | NIF_ICON | NIF_TIP | NIF_GUID,
        uCallbackMessage: WM_TRAY_CALLBACK,
        hIcon: hicon,
        guidItem: TRAY_GUID,
        ..Default::default()
    };
    fill_sz_tip(&mut nid.szTip, tooltip);
    Shell_NotifyIconW(message, &nid).as_bool()
}

unsafe fn add_or_update_notify_icon_no_guid(
    hwnd: HWND,
    message: windows::Win32::UI::Shell::NOTIFY_ICON_MESSAGE,
    hicon: HICON,
    tooltip: &str,
) -> bool {
    let mut nid = NOTIFYICONDATAW {
        cbSize: size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: TRAY_UID,
        uFlags: NIF_MESSAGE | NIF_ICON | NIF_TIP,
        uCallbackMessage: WM_TRAY_CALLBACK,
        hIcon: hicon,
        ..Default::default()
    };
    fill_sz_tip(&mut nid.szTip, tooltip);
    Shell_NotifyIconW(message, &nid).as_bool()
}

unsafe fn show_context_menu(hwnd: HWND) {
    let status = TRAY_STATE.with(|slot| slot.borrow().as_ref().map(|s| s.status.clone()));
    let Some(st) = status else {
        return;
    };

    let Ok(hmenu) = CreatePopupMenu() else {
        return;
    };

    let status_h = HSTRING::from(&st.menu_status_line);
    let open_h = HSTRING::from("Open CamSpeak");
    let reconnect_h = HSTRING::from("Reconnect phone");
    let pause_h = HSTRING::from(if st.video_paused {
        "Resume camera"
    } else {
        "Pause camera"
    });
    let mute_h = HSTRING::from(if st.audio_muted {
        "Unmute microphone"
    } else {
        "Mute microphone"
    });
    let update_h = HSTRING::from(format!("Check for updates (v{})", st.app_version));
    let exit_h = HSTRING::from("Exit CamSpeak");

    let _ = AppendMenuW(
        hmenu,
        MF_STRING | MF_DISABLED | MF_GRAYED,
        0,
        PCWSTR(status_h.as_ptr()),
    );
    let _ = AppendMenuW(hmenu, MF_SEPARATOR, 0, PCWSTR::null());
    let _ = AppendMenuW(hmenu, MF_STRING, CMD_OPEN as usize, PCWSTR(open_h.as_ptr()));
    let _ = SetMenuDefaultItem(hmenu, CMD_OPEN, 0);
    let _ = AppendMenuW(
        hmenu,
        MF_STRING,
        CMD_RECONNECT as usize,
        PCWSTR(reconnect_h.as_ptr()),
    );

    let pause_flags = if st.video_paused {
        MF_STRING | MF_CHECKED
    } else {
        MF_STRING
    };
    let mute_flags = if st.audio_muted {
        MF_STRING | MF_CHECKED
    } else {
        MF_STRING
    };
    let _ = AppendMenuW(
        hmenu,
        pause_flags,
        CMD_TOGGLE_PAUSE as usize,
        PCWSTR(pause_h.as_ptr()),
    );
    let _ = AppendMenuW(
        hmenu,
        mute_flags,
        CMD_TOGGLE_MUTE as usize,
        PCWSTR(mute_h.as_ptr()),
    );
    let _ = AppendMenuW(hmenu, MF_SEPARATOR, 0, PCWSTR::null());
    let _ = AppendMenuW(
        hmenu,
        MF_STRING,
        CMD_CHECK_UPDATES as usize,
        PCWSTR(update_h.as_ptr()),
    );
    let _ = AppendMenuW(hmenu, MF_SEPARATOR, 0, PCWSTR::null());
    let _ = AppendMenuW(hmenu, MF_STRING, CMD_EXIT as usize, PCWSTR(exit_h.as_ptr()));

    let mut pt = POINT::default();
    let _ = GetCursorPos(&mut pt);
    // Required by Windows Shell so clicking outside the popup closes it cleanly.
    let _ = SetForegroundWindow(hwnd);
    let cmd = TrackPopupMenu(
        hmenu,
        TPM_LEFTALIGN | TPM_BOTTOMALIGN | TPM_RETURNCMD | TPM_NONOTIFY,
        pt.x,
        pt.y,
        0,
        hwnd,
        None,
    );
    let _ = PostMessageW(hwnd, WM_NULL, WPARAM(0), LPARAM(0));
    let _ = DestroyMenu(hmenu);

    let action = match cmd.0 as u32 {
        CMD_OPEN => Some(TrayAction::OpenWindow),
        CMD_RECONNECT => Some(TrayAction::Reconnect),
        CMD_TOGGLE_PAUSE => Some(TrayAction::TogglePause),
        CMD_TOGGLE_MUTE => Some(TrayAction::ToggleMute),
        CMD_CHECK_UPDATES => Some(TrayAction::CheckUpdates),
        CMD_EXIT => Some(TrayAction::Exit),
        _ => None,
    };

    if let Some(act) = action {
        TRAY_STATE.with(|slot| {
            if let Some(shared) = slot.borrow().as_ref() {
                let _ = shared.action_tx.send(act);
            }
        });
    }
}

unsafe extern "system" fn tray_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if msg == WM_TRAY_CALLBACK {
        let ev = (lparam.0 & 0xFFFF) as u32;
        if ev == WM_LBUTTONUP || ev == WM_LBUTTONDBLCLK {
            TRAY_STATE.with(|slot| {
                if let Some(shared) = slot.borrow().as_ref() {
                    let _ = shared.action_tx.send(TrayAction::OpenWindow);
                }
            });
            return LRESULT(0);
        }
        if ev == WM_RBUTTONUP {
            show_context_menu(hwnd);
            return LRESULT(0);
        }
    }

    // Re-register tray icon automatically if Windows Explorer restarts.
    let is_taskbar_recreated = TRAY_STATE.with(|slot| {
        slot.borrow()
            .as_ref()
            .map(|s| s.taskbar_created_msg != 0 && msg == s.taskbar_created_msg)
            .unwrap_or(false)
    });
    if is_taskbar_recreated {
        TRAY_STATE.with(|slot| {
            if let Some(shared) = slot.borrow().as_ref() {
                let hicon = shared.hicon_for(shared.status.visual);
                if !add_or_update_notify_icon(hwnd, NIM_ADD, hicon, &shared.status.tooltip) {
                    let _ =
                        add_or_update_notify_icon_no_guid(hwnd, NIM_ADD, hicon, &shared.status.tooltip);
                }
            }
        });
        return LRESULT(0);
    }

    DefWindowProcW(hwnd, msg, wparam, lparam)
}
