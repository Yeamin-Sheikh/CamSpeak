//! Centered, High-DPI native Windows desktop window with System Tray residency (`tao` + `wry` + `tray-icon`).
//!
//! Why System Tray residency matters for Google Meet / Zoom / Discord:
//! - Closing the window hides CamSpeak into the Windows notification area while keeping
//!   `CamSpeak Camera` and `CABLE Input` active 24/7 with minimal RAM/CPU.
//! - Clicking the tray icon or re-launching CamSpeak from Start Menu wakes and focuses the window.

use crate::state::AppState;
use crate::ui_server::trigger_reconnect_flow;
use crate::updater::check_for_updates;
use crate::vcam_host::VcamHost;
use std::path::PathBuf;
use std::sync::Arc;
use tao::dpi::{LogicalSize, PhysicalPosition};
use tao::event::{Event, WindowEvent};
use tao::event_loop::{ControlFlow, EventLoopBuilder};
use tao::window::{Icon as WindowIcon, WindowBuilder};
use tray_icon::menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon as TrayIconImg, MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use windows::Win32::Foundation::{HANDLE, WAIT_OBJECT_0};
use windows::Win32::System::Threading::WaitForSingleObject;
use wry::{WebContext, WebViewBuilder};

const LOGO_PNG_BYTES: &[u8] = include_bytes!("../../../assets/logo/camspeak-512.png");

#[derive(Debug, Clone)]
enum UserEvent {
    ShowWindow,
    Reconnect,
    CheckUpdates,
    Quit,
}

fn load_tray_icon() -> Option<TrayIconImg> {
    let img = image::load_from_memory(LOGO_PNG_BYTES).ok()?;
    let small = img.resize_exact(32, 32, image::imageops::FilterType::Lanczos3);
    let rgba = small.to_rgba8();
    TrayIconImg::from_rgba(rgba.into_raw(), 32, 32).ok()
}

fn load_window_icon() -> Option<WindowIcon> {
    let img = image::load_from_memory(LOGO_PNG_BYTES).ok()?;
    let small = img.resize_exact(64, 64, image::imageops::FilterType::Lanczos3);
    let rgba = small.to_rgba8();
    WindowIcon::from_rgba(rgba.into_raw(), 64, 64).ok()
}

/// Resolves a guaranteed-writable WebView2 user-data directory under `%LOCALAPPDATA%\CamSpeak\WebView2`
/// so running from read-only `C:\Program Files\CamSpeak` never fails with access denied.
fn webview_data_dir() -> PathBuf {
    let base = std::env::var("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(|_| std::env::temp_dir());
    let dir = base.join("CamSpeak").join("WebView2");
    let _ = std::fs::create_dir_all(&dir);
    dir
}

pub fn run_desktop_window(
    ui_port: u16,
    start_minimized: bool,
    wake_event: HANDLE,
    state: Arc<AppState>,
    vcam: Arc<VcamHost>,
    rt_handle: tokio::runtime::Handle,
) -> Result<(), String> {
    let event_loop = EventLoopBuilder::<UserEvent>::with_user_event().build();
    let proxy = event_loop.create_proxy();

    let mut builder = WindowBuilder::new()
        .with_title("CamSpeak")
        .with_inner_size(LogicalSize::new(1080.0, 696.0))
        .with_min_inner_size(LogicalSize::new(900.0, 600.0))
        .with_visible(false);
    if let Some(icon) = load_window_icon() {
        builder = builder.with_window_icon(Some(icon));
    }
    let window = builder
        .build(&event_loop)
        .map_err(|e| format!("failed to build desktop window: {e}"))?;

    // Center window on primary monitor accounting for DPI scaling.
    if let Some(monitor) = window.current_monitor().or_else(|| window.primary_monitor()) {
        let mon_size = monitor.size();
        let mon_pos = monitor.position();
        let win_size = window.outer_size();
        let x = mon_pos.x + ((mon_size.width as i32 - win_size.width as i32) / 2).max(0);
        let y = mon_pos.y + ((mon_size.height as i32 - win_size.height as i32) / 2).max(0);
        window.set_outer_position(PhysicalPosition::new(x, y));
    }

    let url = format!("http://127.0.0.1:{ui_port}/");
    let mut web_context = WebContext::new(Some(webview_data_dir()));
    let _webview = WebViewBuilder::with_web_context(&mut web_context)
        .with_url(&url)
        .with_devtools(cfg!(debug_assertions))
        .build(&window)
        .map_err(|e| format!("failed to initialize WebView2: {e}"))?;

    // Build native Windows System Tray icon + menu
    let item_open = MenuItem::new("Open CamSpeak", true, None);
    let item_reconnect = MenuItem::new("Reconnect phone", true, None);
    let item_updates = MenuItem::new("Check for updates", true, None);
    let item_quit = MenuItem::new("Quit CamSpeak", true, None);

    let open_id = item_open.id().clone();
    let reconnect_id = item_reconnect.id().clone();
    let updates_id = item_updates.id().clone();
    let quit_id = item_quit.id().clone();

    let tray_menu = Menu::new();
    let _ = tray_menu.append(&item_open);
    let _ = tray_menu.append(&item_reconnect);
    let _ = tray_menu.append(&item_updates);
    let _ = tray_menu.append(&PredefinedMenuItem::separator());
    let _ = tray_menu.append(&item_quit);

    let _tray = load_tray_icon().and_then(|icon| {
        TrayIconBuilder::new()
            .with_menu(Box::new(tray_menu))
            .with_tooltip("CamSpeak — Phone Camera & Microphone")
            .with_icon(icon)
            .build()
            .ok()
    });

    // Forward tray menu clicks into the event loop cleanly
    let menu_proxy = proxy.clone();
    MenuEvent::set_event_handler(Some(move |ev: MenuEvent| {
        if ev.id == open_id {
            let _ = menu_proxy.send_event(UserEvent::ShowWindow);
        } else if ev.id == reconnect_id {
            let _ = menu_proxy.send_event(UserEvent::Reconnect);
        } else if ev.id == updates_id {
            let _ = menu_proxy.send_event(UserEvent::CheckUpdates);
        } else if ev.id == quit_id {
            let _ = menu_proxy.send_event(UserEvent::Quit);
        }
    }));

    // Left-clicking the tray icon restores the CamSpeak window immediately.
    let tray_proxy = proxy.clone();
    TrayIconEvent::set_event_handler(Some(move |ev: TrayIconEvent| {
        if let TrayIconEvent::Click {
            button: MouseButton::Left,
            button_state: MouseButtonState::Up,
            ..
        } = ev
        {
            let _ = tray_proxy.send_event(UserEvent::ShowWindow);
        }
    }));

    // Background thread listening for single-instance wake signals (Start Menu / Desktop clicks).
    if !wake_event.is_invalid() {
        let wake_raw = wake_event.0 as usize;
        let wake_proxy = proxy.clone();
        std::thread::Builder::new()
            .name("camspeak-wake-watcher".into())
            .spawn(move || {
                let h = HANDLE(wake_raw as *mut std::ffi::c_void);
                loop {
                    let wait = unsafe { WaitForSingleObject(h, 500) };
                    if wait == WAIT_OBJECT_0 {
                        let _ = wake_proxy.send_event(UserEvent::ShowWindow);
                    }
                }
            })
            .ok();
    }

    if !start_minimized {
        window.set_visible(true);
    }

    event_loop.run(move |event, _, control_flow| {
        *control_flow = ControlFlow::Wait;
        match event {
            Event::WindowEvent {
                event: WindowEvent::CloseRequested,
                ..
            } => {
                if state.config.lock().minimize_to_tray && _tray.is_some() {
                    window.set_visible(false);
                } else {
                    *control_flow = ControlFlow::Exit;
                }
            }
            Event::UserEvent(UserEvent::ShowWindow) => {
                window.set_minimized(false);
                window.set_visible(true);
                window.set_focus();
            }
            Event::UserEvent(UserEvent::Reconnect) => {
                let st = state.clone();
                let vc = vcam.clone();
                rt_handle.spawn(async move {
                    trigger_reconnect_flow(st, vc);
                });
            }
            Event::UserEvent(UserEvent::CheckUpdates) => {
                window.set_minimized(false);
                window.set_visible(true);
                window.set_focus();
                let st = state.clone();
                rt_handle.spawn(async move {
                    let url = st.config.lock().update_url.clone();
                    if let Ok(Ok(info)) = tokio::task::spawn_blocking(move || check_for_updates(&url)).await {
                        *st.update_status.lock() = Some(info);
                    }
                });
            }
            Event::UserEvent(UserEvent::Quit) => {
                *control_flow = ControlFlow::Exit;
            }
            _ => {}
        }
    });
}
