//! Centered, High-DPI native Windows desktop window with System Tray residency (`tao` + `wry`)
//! and dynamic native Win32 tray icon (`tray.rs`).
//!
//! Low-resource idle architecture:
//! - Starting with `--minimized` (Windows startup) never spawns WebView2 at all (~12 MB RAM, 0% CPU).
//! - Closing to the System Tray or minimizing the window drops the `WebView` controller immediately,
//!   terminating all `msedgewebview2.exe` child processes while `CamSpeak Camera`, `CABLE Input`,
//!   auto-connect, and the live status tray icon keep running seamlessly.
//! - Clicking the tray icon, Start Menu, or Desktop shortcut recreates WebView2 lazily in ~150 ms.

use crate::state::AppState;
use crate::tray::{NativeTray, TrayAction, TrayStatusSnapshot, compute_tray_status};
use crate::ui_server::trigger_reconnect_flow;
use crate::updater::{check_for_updates, current_version};
use crate::vcam_host::VcamHost;
use camspeak_core::protocol::ControlCommand;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::Duration;
use tao::dpi::{LogicalSize, PhysicalPosition};
use tao::event::{Event, StartCause, WindowEvent};
use tao::event_loop::{ControlFlow, EventLoopBuilder};
use tao::window::{Icon as WindowIcon, Window, WindowBuilder};
use windows::Win32::Foundation::{HANDLE, WAIT_OBJECT_0};
use windows::Win32::System::Threading::WaitForSingleObject;
use wry::{WebContext, WebView, WebViewBuilder};

const LOGO_PNG_BYTES: &[u8] = include_bytes!("../../../assets/logo/camspeak-512.png");

#[derive(Debug, Clone)]
enum UserEvent {
    ShowWindow,
    OpenViewer,
    Reconnect,
    TogglePause,
    ToggleMute,
    CheckUpdates,
    SyncTray(TrayStatusSnapshot),
    Quit,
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

/// Creates a WebView2 surface attached to `window` only while the desktop UI is visible.
/// Dropping the returned `WebView` closes the Chromium controller and terminates all WebView2
/// child processes while CamSpeak sits idle in the Windows System Tray.
fn create_webview(window: &Window, web_context: &mut WebContext, url: &str) -> Option<WebView> {
    match WebViewBuilder::with_web_context(web_context)
        .with_url(url)
        .with_background_color((11, 14, 18, 255))
        .with_devtools(cfg!(debug_assertions))
        .build(window)
    {
        Ok(wv) => Some(wv),
        Err(err) => {
            tracing::error!("Failed to initialize WebView2 UI surface: {err}");
            None
        }
    }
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
    let viewer_url = format!("http://127.0.0.1:{ui_port}/viewer");
    let mut web_context = WebContext::new(Some(webview_data_dir()));
    let mut webview: Option<WebView> = if start_minimized {
        None
    } else {
        create_webview(&window, &mut web_context, &url)
    };
    let mut viewer_window: Option<(Window, WebView)> = None;

    // Bridge Pop-out Screen Viewer button clicks from the HTTP API onto the tao event loop.
    {
        let mut viewer_rx = state.open_viewer_tx.subscribe();
        let viewer_proxy = proxy.clone();
        rt_handle.spawn(async move {
            while viewer_rx.recv().await.is_ok() {
                if viewer_proxy.send_event(UserEvent::OpenViewer).is_err() {
                    break;
                }
            }
        });
    }

    // Bridge native Win32 tray menu clicks onto tao's event loop cleanly.
    let (action_tx, action_rx) = mpsc::channel::<TrayAction>();
    let action_proxy = proxy.clone();
    std::thread::Builder::new()
        .name("camspeak-tray-actions".into())
        .spawn(move || {
            while let Ok(act) = action_rx.recv() {
                let ev = match act {
                    TrayAction::OpenWindow => UserEvent::ShowWindow,
                    TrayAction::Reconnect => UserEvent::Reconnect,
                    TrayAction::TogglePause => UserEvent::TogglePause,
                    TrayAction::ToggleMute => UserEvent::ToggleMute,
                    TrayAction::CheckUpdates => UserEvent::CheckUpdates,
                    TrayAction::Exit => UserEvent::Quit,
                };
                if action_proxy.send_event(ev).is_err() {
                    break;
                }
            }
        })
        .ok();

    // Background watcher that syncs tray icon color and hover tooltip only when state changes.
    let stop_watchers = Arc::new(AtomicBool::new(false));
    {
        let sync_state = state.clone();
        let sync_proxy = proxy.clone();
        let stop_flag = stop_watchers.clone();
        std::thread::Builder::new()
            .name("camspeak-tray-sync".into())
            .spawn(move || {
                let mut last: Option<TrayStatusSnapshot> = None;
                while !stop_flag.load(Ordering::Acquire) {
                    let snap = sync_state.snapshot();
                    let next = compute_tray_status(&snap, current_version());
                    if last.as_ref() != Some(&next) {
                        last = Some(next.clone());
                        if sync_proxy.send_event(UserEvent::SyncTray(next)).is_err() {
                            break;
                        }
                    }
                    std::thread::sleep(Duration::from_millis(450));
                }
            })
            .ok();
    }

    // Background thread listening for single-instance wake signals (Start Menu / Desktop clicks).
    if !wake_event.is_invalid() {
        let wake_raw = wake_event.0 as usize;
        let wake_proxy = proxy.clone();
        let stop_flag = stop_watchers.clone();
        std::thread::Builder::new()
            .name("camspeak-wake-watcher".into())
            .spawn(move || {
                let h = HANDLE(wake_raw as *mut std::ffi::c_void);
                while !stop_flag.load(Ordering::Acquire) {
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

    let mut tray: Option<NativeTray> = None;
    let mut tray_action_tx = Some(action_tx);

    event_loop.run(move |event, event_loop_target, control_flow| {
        *control_flow = ControlFlow::Wait;
        match event {
            Event::NewEvents(StartCause::Init) => {
                if let Some(tx) = tray_action_tx.take() {
                    let initial = compute_tray_status(&state.snapshot(), current_version());
                    match NativeTray::create(initial, tx) {
                        Ok(t) => tray = Some(t),
                        Err(err) => tracing::error!("Failed to register System Tray icon: {err}"),
                    }
                }
            }
            Event::WindowEvent {
                window_id,
                event: WindowEvent::CloseRequested,
                ..
            } => {
                if viewer_window.as_ref().map(|(w, _)| w.id()) == Some(window_id) {
                    viewer_window = None;
                    tracing::info!("Closed CamSpeak Screen pop-out viewer.");
                    return;
                }
                if state.config.lock().minimize_to_tray && tray.is_some() {
                    // Drop WebView2 completely when hiding into the System Tray so Chromium child
                    // processes exit and idle memory drops to just the lightweight Rust backend.
                    webview = None;
                    window.set_visible(false);
                    tracing::info!("CamSpeak hidden to System Tray (WebView2 suspended)");
                } else {
                    stop_watchers.store(true, Ordering::Release);
                    viewer_window = None;
                    webview = None;
                    tray = None;
                    *control_flow = ControlFlow::Exit;
                }
            }
            Event::WindowEvent {
                window_id,
                event: WindowEvent::Resized(size),
                ..
            } => {
                if window_id != window.id() {
                    return;
                }
                if window.is_minimized() || size.width == 0 || size.height == 0 {
                    if webview.is_some() {
                        webview = None;
                        tracing::info!("CamSpeak minimized (WebView2 suspended)");
                    }
                } else if window.is_visible() && webview.is_none() {
                    webview = create_webview(&window, &mut web_context, &url);
                    tracing::info!("CamSpeak restored (WebView2 resumed)");
                }
            }
            Event::UserEvent(UserEvent::ShowWindow) => {
                window.set_minimized(false);
                window.set_visible(true);
                if webview.is_none() {
                    webview = create_webview(&window, &mut web_context, &url);
                }
                window.set_focus();
            }
            Event::UserEvent(UserEvent::OpenViewer) => {
                if let Some((ref vw, _)) = viewer_window {
                    vw.set_minimized(false);
                    vw.set_visible(true);
                    vw.set_focus();
                } else {
                    let mut vb = WindowBuilder::new()
                        .with_title("CamSpeak Screen")
                        .with_inner_size(LogicalSize::new(1280.0, 720.0))
                        .with_min_inner_size(LogicalSize::new(480.0, 270.0))
                        .with_visible(false);
                    if let Some(icon) = load_window_icon() {
                        vb = vb.with_window_icon(Some(icon));
                    }
                    if let Ok(vw) = vb.build(event_loop_target) {
                        if let Some(mon) = vw.current_monitor().or_else(|| vw.primary_monitor()) {
                            let ms = mon.size();
                            let mp = mon.position();
                            let ws = vw.outer_size();
                            let x = mp.x + ((ms.width as i32 - ws.width as i32) / 2).max(0);
                            let y = mp.y + ((ms.height as i32 - ws.height as i32) / 2).max(0);
                            vw.set_outer_position(PhysicalPosition::new(x, y));
                        }
                        if let Some(vw_wv) = create_webview(&vw, &mut web_context, &viewer_url) {
                            vw.set_visible(true);
                            vw.set_focus();
                            viewer_window = Some((vw, vw_wv));
                        }
                    }
                }
            }
            Event::UserEvent(UserEvent::Reconnect) => {
                let st = state.clone();
                let vc = vcam.clone();
                rt_handle.spawn(async move {
                    trigger_reconnect_flow(st, vc);
                });
            }
            Event::UserEvent(UserEvent::TogglePause) => {
                let next_paused = {
                    let mut p = state.local_video_paused.lock();
                    *p = !*p;
                    *p
                };
                if next_paused {
                    vcam.set_paused();
                }
                state.telemetry.lock().video_paused = next_paused;
                let _ = state.send_control(ControlCommand::SetVideoPaused {
                    paused: next_paused,
                });
            }
            Event::UserEvent(UserEvent::ToggleMute) => {
                let next_muted = {
                    let mut cfg = state.config.lock();
                    cfg.audio_muted = !cfg.audio_muted;
                    cfg.audio_muted
                };
                state.audio_buf.set_muted(next_muted);
                state.save_config();
                state.telemetry.lock().audio_muted = next_muted;
                let _ = state.send_control(ControlCommand::SetAudioMuted { muted: next_muted });
            }
            Event::UserEvent(UserEvent::CheckUpdates) => {
                window.set_minimized(false);
                window.set_visible(true);
                if webview.is_none() {
                    webview = create_webview(&window, &mut web_context, &url);
                }
                window.set_focus();
                let st = state.clone();
                rt_handle.spawn(async move {
                    let url = st.config.lock().update_url.clone();
                    match tokio::task::spawn_blocking(move || check_for_updates(&url)).await {
                        Ok(Ok(info)) => {
                            *st.update_status.lock() = Some(info);
                        }
                        Ok(Err(err)) => {
                            st.push_error(err);
                        }
                        Err(_) => {}
                    }
                });
            }
            Event::UserEvent(UserEvent::SyncTray(next)) => {
                if let Some(ref t) = tray {
                    t.update(next);
                }
            }
            Event::UserEvent(UserEvent::Quit) => {
                stop_watchers.store(true, Ordering::Release);
                viewer_window = None;
                webview = None;
                tray = None;
                *control_flow = ControlFlow::Exit;
            }
            _ => {}
        }
    });
}
