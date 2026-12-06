//! Localhost-only (`127.0.0.1`) HTTP + WebSocket bridge serving the embedded minimal PC UI,
//! bundled Google Fonts, CamSpeak SVG logo, live pairing QR SVG, Cloudflare updater, and live controls.

use crate::adb::{launch_phone_app_over_usb, sync_adb_tunnels};
use crate::autostart::set_start_with_windows;
use crate::driver_setup::{probe_driver_status, run_driver_install, run_driver_uninstall};
use crate::qr::{discover_lan_ipv4s, generate_pairing_qr_svg};
use crate::state::AppState;
use crate::updater::{
    check_for_updates, current_version, download_and_launch_update, open_download_page,
};
use crate::vcam_host::VcamHost;
use axum::{
    Json, Router,
    extract::{
        Query, State,
        ws::{Message, WebSocket, WebSocketUpgrade},
    },
    http::{HeaderValue, StatusCode, header},
    response::{Html, IntoResponse, Response},
    routing::{get, post},
};
use camspeak_core::crypto::generate_pairing_pin;
use camspeak_core::error::CamSpeakError;
use camspeak_core::protocol::ControlCommand;
use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use std::sync::Arc;
use std::time::Duration;

const UI_HTML: &str = include_str!("ui/index.html");
const VIEWER_HTML: &str = include_str!("ui/viewer.html");
const UI_CSS: &str = include_str!("ui/style.css");
const UI_JS: &str = include_str!("ui/app.js");
const LOGO_MARK_SVG: &str = include_str!("../../../assets/logo/camspeak-mark.svg");
const FONT_SANS: &[u8] = include_bytes!("../../../assets/fonts/plus_jakarta_sans.ttf");
const FONT_MONO: &[u8] = include_bytes!("../../../assets/fonts/jetbrains_mono.ttf");

#[derive(Clone)]
struct UiCtx {
    state: Arc<AppState>,
    vcam: Arc<VcamHost>,
}

pub async fn start_ui_server(state: Arc<AppState>, vcam: Arc<VcamHost>) -> Result<u16, String> {
    let preferred_port = state.config.lock().ui_port;
    let ctx = UiCtx { state, vcam };

    let app = Router::new()
        .route("/", get(serve_index))
        .route("/viewer", get(serve_viewer))
        .route("/style.css", get(serve_css))
        .route("/app.js", get(serve_js))
        .route("/logo.svg", get(serve_logo))
        .route("/fonts/plus-jakarta-sans.ttf", get(serve_font_sans))
        .route("/fonts/jetbrains-mono.ttf", get(serve_font_mono))
        .route("/api/qr.svg", get(serve_qr))
        .route("/api/state", get(serve_state))
        .route("/api/action", post(handle_action))
        .route("/ws", get(ws_upgrade))
        .with_state(ctx);

    let listener = match tokio::net::TcpListener::bind(("127.0.0.1", preferred_port)).await {
        Ok(l) => l,
        Err(_) => tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .map_err(|e| format!("failed to bind local UI port: {e}"))?,
    };
    let bound_port = listener
        .local_addr()
        .map_err(|e| format!("local_addr failed: {e}"))?
        .port();

    tracing::info!("CamSpeak local UI bridge ready at http://127.0.0.1:{bound_port}");
    tokio::spawn(async move {
        if let Err(e) = axum::serve(listener, app).await {
            tracing::error!("UI HTTP server stopped: {e}");
        }
    });
    Ok(bound_port)
}

async fn serve_index() -> Html<&'static str> {
    Html(UI_HTML)
}

async fn serve_viewer() -> Html<&'static str> {
    Html(VIEWER_HTML)
}

async fn serve_css() -> Response {
    (
        [(header::CONTENT_TYPE, HeaderValue::from_static("text/css; charset=utf-8"))],
        UI_CSS,
    )
        .into_response()
}

async fn serve_js() -> Response {
    (
        [(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/javascript; charset=utf-8"),
        )],
        UI_JS,
    )
        .into_response()
}

async fn serve_logo() -> Response {
    (
        [(
            header::CONTENT_TYPE,
            HeaderValue::from_static("image/svg+xml"),
        )],
        LOGO_MARK_SVG,
    )
        .into_response()
}

async fn serve_font_sans() -> Response {
    (
        [
            (header::CONTENT_TYPE, HeaderValue::from_static("font/ttf")),
            (
                header::CACHE_CONTROL,
                HeaderValue::from_static("public, max-age=86400"),
            ),
        ],
        FONT_SANS,
    )
        .into_response()
}

async fn serve_font_mono() -> Response {
    (
        [
            (header::CONTENT_TYPE, HeaderValue::from_static("font/ttf")),
            (
                header::CACHE_CONTROL,
                HeaderValue::from_static("public, max-age=86400"),
            ),
        ],
        FONT_MONO,
    )
        .into_response()
}

async fn serve_qr(State(ctx): State<UiCtx>) -> Response {
    let (port, pin, host_name) = {
        let cfg = ctx.state.config.lock();
        (cfg.stream_port, cfg.pairing_pin.clone(), cfg.host_name.clone())
    };
    let ips = discover_lan_ipv4s();
    let ip = ips.first().cloned().unwrap_or_else(|| "127.0.0.1".into());
    let svg = generate_pairing_qr_svg(&ip, port, &pin, &host_name);
    (
        [
            (header::CONTENT_TYPE, HeaderValue::from_static("image/svg+xml")),
            (header::CACHE_CONTROL, HeaderValue::from_static("no-store")),
        ],
        svg,
    )
        .into_response()
}

async fn serve_state(State(ctx): State<UiCtx>) -> Json<serde_json::Value> {
    let snap = ctx.state.snapshot();
    let cfg = ctx.state.config.lock().clone();
    let outputs = ctx.state.audio_outputs.lock().clone();
    let vcam_clients = ctx.vcam.active_clients();
    let update = ctx.state.update_status.lock().clone();
    Json(serde_json::json!({
        "app_version": current_version(),
        "telemetry": snap,
        "config": cfg,
        "audio_outputs": outputs,
        "vcam_clients": vcam_clients,
        "update": update,
    }))
}

#[derive(Debug, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
enum UiAction {
    SwitchCamera { camera_id: String },
    SetVideoFormat { width: u32, height: u32, fps: u32, bitrate_kbps: u32 },
    SetRotation { degrees: u16 },
    SetOrientationMode { mode: String },
    SetMirrorOutput { enabled: bool },
    SetTorch { enabled: bool },
    TriggerAutofocus,
    SetVideoPaused { paused: bool },
    SetAudioMuted { muted: bool },
    SetAudioGain { pct: u32 },
    SetNoiseGate { neg_db: f32 },
    SetEchoCancellation { enabled: bool },
    SetMirrorPreview { mirrored: bool },
    SetTheme { theme: String },
    SetAudioOutput { device: String },
    SetStartWithWindows { enabled: bool },
    SetMinimizeToTray { enabled: bool },
    SetAutoWakeOnMeeting { enabled: bool },
    RotatePin,
    UpdateHostName { host_name: String },
    ResetConfig,
    Reconnect,
    CheckUpdates,
    InstallUpdate,
    OpenDownloadPage,
    OpenViewer,
    InstallDrivers,
    UninstallDrivers,
    RefreshDrivers,
    LaunchUsbPhone { serial: String },
    ClearErrors,
}

pub fn trigger_reconnect_flow(state: Arc<AppState>, vcam: Arc<VcamHost>) {
    let _ = state.reconnect_tx.send(());
    state.audio_buf.clear();
    vcam.set_standby();

    let st = state.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(350)).await;
        let (port, pin) = {
            let cfg = st.config.lock();
            (cfg.stream_port, cfg.pairing_pin.clone())
        };
        let st_bg = st.clone();
        let _ = tokio::task::spawn_blocking(move || {
            let devs = sync_adb_tunnels(port, &st_bg);
            if let Some(dev) = devs.iter().find(|d| d.state == "device" && d.tunnel_active) {
                let _ = launch_phone_app_over_usb(&dev.serial, port, &pin);
            }
            st_bg.set_adb_devices(devs);
        })
        .await;
    });
}

async fn handle_action(
    State(ctx): State<UiCtx>,
    Json(req): Json<UiAction>,
) -> (StatusCode, Json<serde_json::Value>) {
    let reply = match req {
        UiAction::SwitchCamera { camera_id } => {
            let ok = ctx
                .state
                .send_control(ControlCommand::SwitchCamera { camera_id });
            (ok, if ok { "Switched phone lens." } else { "No phone connected." }.to_string())
        }
        UiAction::SetVideoFormat {
            width,
            height,
            fps,
            bitrate_kbps,
        } => {
            {
                let mut cfg = ctx.state.config.lock();
                cfg.default_width = width;
                cfg.default_height = height;
                cfg.default_fps = fps;
                cfg.default_bitrate_kbps = bitrate_kbps;
                cfg.sanitize();
            }
            ctx.state.save_config();
            let ok = ctx.state.send_control(ControlCommand::SetVideoFormat {
                width,
                height,
                fps,
                bitrate_kbps,
            });
            (ok, format!("Requested {width}x{height} at {fps} fps."))
        }
        UiAction::SetRotation { degrees } => {
            let deg = (degrees / 90) * 90 % 360;
            let ok = ctx
                .state
                .send_control(ControlCommand::SetRotation { degrees: deg });
            (ok, format!("Rotation set to {deg} degrees."))
        }
        UiAction::SetOrientationMode { mode } => {
            let clean = match mode.as_str() {
                "auto" | "landscape" | "portrait" => mode,
                _ => "auto".to_string(),
            };
            let ok = ctx
                .state
                .send_control(ControlCommand::SetOrientationMode { mode: clean.clone() });
            (ok, format!("Orientation set to {clean}."))
        }
        UiAction::SetMirrorOutput { enabled } => {
            ctx.state.config.lock().mirror_output = enabled;
            ctx.state.save_config();
            let _ = ctx
                .state
                .send_control(ControlCommand::SetMirrorVideo { enabled });
            (
                true,
                if enabled {
                    "Virtual camera output mirrored horizontally."
                } else {
                    "Virtual camera mirror turned off."
                }
                .to_string(),
            )
        }
        UiAction::SetTorch { enabled } => {
            let ok = ctx
                .state
                .send_control(ControlCommand::SetTorch { enabled });
            (ok, if enabled { "Torch enabled." } else { "Torch disabled." }.to_string())
        }
        UiAction::TriggerAutofocus => {
            let ok = ctx.state.send_control(ControlCommand::TriggerAutofocus);
            (ok, "Autofocus triggered.".to_string())
        }
        UiAction::SetVideoPaused { paused } => {
            *ctx.state.local_video_paused.lock() = paused;
            if paused {
                ctx.vcam.set_paused();
            }
            let _ = ctx
                .state
                .send_control(ControlCommand::SetVideoPaused { paused });
            (
                true,
                if paused {
                    "Camera paused. Neutral privacy slate active."
                } else {
                    "Camera resumed."
                }
                .to_string(),
            )
        }
        UiAction::SetAudioMuted { muted } => {
            ctx.state.audio_buf.set_muted(muted);
            ctx.state.config.lock().audio_muted = muted;
            ctx.state.save_config();
            let _ = ctx
                .state
                .send_control(ControlCommand::SetAudioMuted { muted });
            (true, if muted { "Microphone muted." } else { "Microphone active." }.to_string())
        }
        UiAction::SetAudioGain { pct } => {
            let clamped = pct.min(250);
            ctx.state.audio_buf.set_gain_pct(clamped);
            ctx.state.config.lock().audio_gain_pct = clamped;
            ctx.state.save_config();
            (true, format!("Mic gain set to {clamped}%."))
        }
        UiAction::SetNoiseGate { neg_db } => {
            let clamped = neg_db.clamp(10.0, 100.0);
            ctx.state.audio_buf.set_noise_gate_db(clamped);
            ctx.state.config.lock().noise_gate_db = clamped;
            ctx.state.save_config();
            (true, "Noise gate updated.".to_string())
        }
        UiAction::SetEchoCancellation { enabled } => {
            ctx.state.config.lock().echo_cancellation = enabled;
            ctx.state.speaker_loopback.set_enabled(enabled);
            ctx.state.save_config();
            (
                true,
                if enabled {
                    "Speaker echo cancellation enabled (WebRTC AEC3)."
                } else {
                    "Speaker echo cancellation disabled."
                }
                .to_string(),
            )
        }
        UiAction::SetMirrorPreview { mirrored } => {
            ctx.state.config.lock().mirror_preview = mirrored;
            ctx.state.save_config();
            (true, "Preview mirror updated.".to_string())
        }
        UiAction::SetTheme { theme } => {
            let valid = match theme.as_str() {
                "light" | "dark" | "system" => theme,
                _ => "system".to_string(),
            };
            ctx.state.config.lock().theme = valid;
            ctx.state.save_config();
            (true, "Theme updated.".to_string())
        }
        UiAction::SetAudioOutput { device } => {
            ctx.state.config.lock().preferred_audio_output = if device.trim().is_empty() {
                None
            } else {
                Some(device)
            };
            ctx.state.save_config();
            let _ = ctx.state.audio_reload_tx.send(());
            (true, "Audio output updated.".to_string())
        }
        UiAction::SetStartWithWindows { enabled } => match set_start_with_windows(enabled) {
            Ok(()) => {
                ctx.state.config.lock().start_with_windows = enabled;
                ctx.state.save_config();
                (
                    true,
                    if enabled {
                        "CamSpeak will start quietly in the tray with Windows."
                    } else {
                        "Removed CamSpeak from Windows startup."
                    }
                    .to_string(),
                )
            }
            Err(e) => (false, format!("Could not update startup setting: {e}")),
        },
        UiAction::SetMinimizeToTray { enabled } => {
            ctx.state.config.lock().minimize_to_tray = enabled;
            ctx.state.save_config();
            (true, "Tray close behavior saved.".to_string())
        }
        UiAction::SetAutoWakeOnMeeting { enabled } => {
            ctx.state.config.lock().auto_wake_on_meeting = enabled;
            ctx.state.save_config();
            (true, "Meeting auto-wake preference saved.".to_string())
        }
        UiAction::RotatePin => {
            let pin = generate_pairing_pin();
            ctx.state.config.lock().pairing_pin = pin.clone();
            ctx.state.telemetry.lock().pairing_pin = pin.clone();
            ctx.state.save_config();
            (true, format!("Generated new pairing PIN {pin}."))
        }
        UiAction::UpdateHostName { host_name } => {
            let clean = host_name.trim().chars().take(32).collect::<String>();
            if !clean.is_empty() {
                ctx.state.config.lock().host_name = clean.clone();
                ctx.state.telemetry.lock().host_name = clean;
                ctx.state.save_config();
            }
            (true, "PC display name saved.".to_string())
        }
        UiAction::Reconnect => {
            trigger_reconnect_flow(ctx.state.clone(), ctx.vcam.clone());
            (true, "Refreshing phone connection and tunnels...".to_string())
        }
        UiAction::CheckUpdates => {
            let url = ctx.state.config.lock().update_url.clone();
            let res = tokio::task::spawn_blocking(move || check_for_updates(&url))
                .await
                .unwrap_or_else(|e| Err(CamSpeakError::update_check_failed(&e.to_string())));
            match res {
                Ok(info) => {
                    let msg = if info.update_available {
                        format!(
                            "Update v{} is available (current v{}).",
                            info.latest_version, info.current_version
                        )
                    } else {
                        format!("You are up to date (v{}).", info.current_version)
                    };
                    *ctx.state.update_status.lock() = Some(info);
                    (true, msg)
                }
                Err(err) => {
                    let msg = err.reason.clone();
                    ctx.state.push_error(err);
                    (false, msg)
                }
            }
        }
        UiAction::InstallUpdate => {
            let url = ctx.state.config.lock().update_url.clone();
            let res = tokio::task::spawn_blocking(move || download_and_launch_update(&url))
                .await
                .unwrap_or_else(|e| Err(CamSpeakError::update_check_failed(&e.to_string())));
            match res {
                Ok(msg) => (true, msg),
                Err(err) => {
                    let msg = err.reason.clone();
                    ctx.state.push_error(err);
                    (false, msg)
                }
            }
        }
        UiAction::OpenDownloadPage => {
            let url = ctx.state.config.lock().update_url.clone();
            match open_download_page(&url) {
                Ok(msg) => (true, msg),
                Err(err) => {
                    let msg = err.reason.clone();
                    ctx.state.push_error(err);
                    (false, msg)
                }
            }
        }
        UiAction::OpenViewer => {
            let _ = ctx.state.open_viewer_tx.send(());
            (true, "Opened full-quality CamSpeak Screen window.".to_string())
        }
        UiAction::InstallDrivers => {
            let port = ctx.state.config.lock().stream_port;
            match run_driver_install(port, false) {
                Ok(msg) => {
                    let st = ctx.state.clone();
                    tokio::spawn(async move {
                        for _ in 0..8 {
                            tokio::time::sleep(Duration::from_secs(2)).await;
                            let _ = st.vcam_reload_tx.send(());
                            let _ = st.audio_reload_tx.send(());
                        }
                    });
                    (true, msg)
                }
                Err(err) => {
                    ctx.state.push_error(CamSpeakError::vcam_registration_missing(&err));
                    (false, err)
                }
            }
        }
        UiAction::UninstallDrivers => match run_driver_uninstall(false) {
            Ok(msg) => {
                let _ = ctx.state.vcam_reload_tx.send(());
                (true, msg)
            }
            Err(err) => (false, err),
        },
        UiAction::RefreshDrivers => {
            let probed = probe_driver_status();
            let mut cur = ctx.state.telemetry.lock().drivers.clone();
            cur.vcam_registered = probed.vcam_registered;
            cur.vmic_installed = probed.vmic_installed;
            if !cur.vcam_active {
                cur.vcam_detail = probed.vcam_detail;
            }
            ctx.state.set_drivers(cur);
            let _ = ctx.state.vcam_reload_tx.send(());
            let _ = ctx.state.audio_reload_tx.send(());
            (true, "Refreshed virtual driver status.".to_string())
        }
        UiAction::LaunchUsbPhone { serial } => {
            let (port, pin) = {
                let cfg = ctx.state.config.lock();
                (cfg.stream_port, cfg.pairing_pin.clone())
            };
            match tokio::task::spawn_blocking(move || launch_phone_app_over_usb(&serial, port, &pin))
                .await
                .unwrap_or_else(|e| Err(e.to_string()))
            {
                Ok(_) => (true, "Launched CamSpeak on connected USB phone.".to_string()),
                Err(e) => (false, format!("Could not launch phone app: {e}")),
            }
        }
        UiAction::ClearErrors => {
            ctx.state.clear_errors();
            (true, "Diagnostics cleared.".to_string())
        }
        UiAction::ResetConfig => {
            let defaults = camspeak_core::config::AppConfig::default();
            {
                let mut cfg = ctx.state.config.lock();
                let keep_pin = cfg.pairing_pin.clone();
                let keep_port = cfg.stream_port;
                let keep_ui_port = cfg.ui_port;
                let keep_name = cfg.host_name.clone();
                *cfg = defaults;
                cfg.pairing_pin = keep_pin;
                cfg.stream_port = keep_port;
                cfg.ui_port = keep_ui_port;
                cfg.host_name = keep_name;
                cfg.sanitize();
            }
            ctx.state.save_config();
            *ctx.state.local_video_paused.lock() = false;
            ctx.state.audio_buf.set_muted(false);
            ctx.state.audio_buf.set_gain_pct(100);
            ctx.state.audio_buf.set_noise_gate_db(100.0);
            ctx.state.speaker_loopback.set_enabled(true);
            let _ = set_start_with_windows(true);
            let _ = ctx.state.audio_reload_tx.send(());

            // Also reset connected phone framing, orientation, mirror, pause, mute, and torch cleanly.
            let _ = ctx.state.send_control(ControlCommand::SetOrientationMode {
                mode: "auto".to_string(),
            });
            let _ = ctx
                .state
                .send_control(ControlCommand::SetMirrorVideo { enabled: true });
            let _ = ctx.state.send_control(ControlCommand::SetVideoFormat {
                width: 1280,
                height: 720,
                fps: 30,
                bitrate_kbps: 4500,
            });
            let _ = ctx
                .state
                .send_control(ControlCommand::SetTorch { enabled: false });
            let _ = ctx
                .state
                .send_control(ControlCommand::SetVideoPaused { paused: false });
            let _ = ctx
                .state
                .send_control(ControlCommand::SetAudioMuted { muted: false });

            (
                true,
                "Settings reset to defaults (Auto orientation, Mirror on, 720p 30 fps).".to_string(),
            )
        }
    };

    let code = if reply.0 {
        StatusCode::OK
    } else {
        StatusCode::BAD_REQUEST
    };
    (code, Json(serde_json::json!({ "ok": reply.0, "message": reply.1 })))
}

#[derive(Debug, Deserialize, Default)]
struct WsQuery {
    video: Option<String>,
}

async fn ws_upgrade(
    ws: WebSocketUpgrade,
    Query(q): Query<WsQuery>,
    State(ctx): State<UiCtx>,
) -> Response {
    let want_h264 = q.video.as_deref() == Some("h264");
    ws.on_upgrade(move |socket| handle_ws(socket, ctx, want_h264))
}

async fn handle_ws(socket: WebSocket, ctx: UiCtx, want_h264: bool) {
    let (mut tx, mut rx) = socket.split();
    let mut tick = tokio::time::interval(Duration::from_millis(120));

    if want_h264 {
        let mut h264_rx = ctx.state.h264_preview_tx.subscribe();
        // Immediately seed newly connected WebCodecs viewer with the latest cached IDR keyframe
        // and request a fresh sync frame from Android for instant <50ms startup.
        let cached_key = ctx.state.latest_h264_keyframe.lock().clone();
        if let Some(pkt) = cached_key {
            if tx.send(Message::Binary((*pkt).clone())).await.is_err() {
                return;
            }
        }
        let _ = ctx.state.send_control(ControlCommand::RequestKeyframe);

        loop {
            tokio::select! {
                _ = tick.tick() => {
                    let payload = build_telemetry_json(&ctx);
                    if tx.send(Message::Text(payload)).await.is_err() {
                        break;
                    }
                }
                res = h264_rx.recv() => {
                    match res {
                        Ok(frame) => {
                            if tx.send(Message::Binary((*frame.packet).clone())).await.is_err() {
                                break;
                            }
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                            let _ = ctx.state.send_control(ControlCommand::RequestKeyframe);
                        }
                        Err(_) => break,
                    }
                }
                incoming = rx.next() => {
                    match incoming {
                        Some(Ok(Message::Close(_))) | None => break,
                        Some(Ok(_)) => {}
                        Some(Err(_)) => break,
                    }
                }
            }
        }
        return;
    }

    let mut preview_rx = ctx.state.preview_tx.subscribe();
    loop {
        tokio::select! {
            _ = tick.tick() => {
                let payload = build_telemetry_json(&ctx);
                if tx.send(Message::Text(payload)).await.is_err() {
                    break;
                }
            }
            res = preview_rx.recv() => {
                match res {
                    Ok(frame) => {
                        if tx.send(Message::Binary((*frame.jpeg_bytes).clone())).await.is_err() {
                            break;
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                    Err(_) => break,
                }
            }
            incoming = rx.next() => {
                match incoming {
                    Some(Ok(Message::Close(_))) | None => break,
                    Some(Ok(_)) => {}
                    Some(Err(_)) => break,
                }
            }
        }
    }
}

fn build_telemetry_json(ctx: &UiCtx) -> String {
    let snap = ctx.state.snapshot();
    let vcam_clients = ctx.vcam.active_clients();
    let outputs = ctx.state.audio_outputs.lock().clone();
    let cfg = ctx.state.config.lock().clone();
    let update = ctx.state.update_status.lock().clone();
    serde_json::json!({
        "type": "telemetry",
        "app_version": current_version(),
        "telemetry": snap,
        "config": cfg,
        "audio_outputs": outputs,
        "vcam_clients": vcam_clients,
        "update": update,
    })
    .to_string()
}
