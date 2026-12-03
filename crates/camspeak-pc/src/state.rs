//! Shared thread-safe application state coordinating the streaming server, virtual camera host,
//! WASAPI virtual microphone output, ADB USB tunnel monitor, CLI output, and WebView2 UI.

use camspeak_core::audio::{AudioJitterBuffer, DEFAULT_AUDIO_SAMPLE_RATE};
use camspeak_core::config::AppConfig;
use camspeak_core::error::CamSpeakError;
use camspeak_core::protocol::{ControlCommand, DeviceCapabilitiesPayload};
use camspeak_core::stats::{AdbDeviceInfo, ConnectionState, DriverStatus, TelemetrySnapshot};
use parking_lot::Mutex;
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::{broadcast, mpsc};

const MAX_RECENT_ERRORS: usize = 20;

/// Latest compressed JPEG preview frame broadcast to any connected local UI WebSocket.
#[derive(Clone)]
pub struct PreviewFrame {
    pub jpeg_bytes: Arc<Vec<u8>>,
}

pub struct AppState {
    pub config_path: PathBuf,
    pub config: Mutex<AppConfig>,
    pub telemetry: Mutex<TelemetrySnapshot>,
    pub audio_buf: AudioJitterBuffer,
    pub errors: Mutex<VecDeque<CamSpeakError>>,
    /// Channel sending encrypted `ControlCommand`s to the currently connected Android phone session.
    pub control_tx: Mutex<Option<mpsc::UnboundedSender<ControlCommand>>>,
    /// Broadcast channel delivering preview JPEG frames (only populated when subscribers > 0).
    pub preview_tx: broadcast::Sender<PreviewFrame>,
    /// Notify channel woken whenever config/audio device selection changes.
    pub audio_reload_tx: broadcast::Sender<()>,
    /// Notify channel woken whenever virtual camera registration completes.
    pub vcam_reload_tx: broadcast::Sender<()>,
    /// Notify channel woken when user clicks Reconnect (terminates active session cleanly to refresh).
    pub reconnect_tx: broadcast::Sender<()>,
    /// Available Windows audio playback endpoints for Settings device override.
    pub audio_outputs: Mutex<Vec<String>>,
    /// Flag indicating whether the PC user toggled Privacy/Pause Camera locally.
    pub local_video_paused: Mutex<bool>,
    /// Cached result from the latest Cloudflare update check.
    pub update_status: Mutex<Option<crate::updater::UpdateCheckResult>>,
}

impl AppState {
    pub fn new(config_path: PathBuf, config: AppConfig, init_err: Option<CamSpeakError>) -> Arc<Self> {
        let audio_buf = AudioJitterBuffer::new(DEFAULT_AUDIO_SAMPLE_RATE);
        audio_buf.set_gain_pct(config.audio_gain_pct);
        audio_buf.set_muted(config.audio_muted);
        audio_buf.set_noise_gate_db(config.noise_gate_db);

        let mut tel = TelemetrySnapshot::default();
        tel.host_name = config.host_name.clone();
        tel.stream_port = config.stream_port;
        tel.pairing_pin = config.pairing_pin.clone();
        tel.audio_gain_pct = config.audio_gain_pct;
        tel.audio_muted = config.audio_muted;

        let (preview_tx, _) = broadcast::channel(4);
        let (audio_reload_tx, _) = broadcast::channel(4);
        let (vcam_reload_tx, _) = broadcast::channel(4);
        let (reconnect_tx, _) = broadcast::channel(4);

        let state = Arc::new(Self {
            config_path,
            config: Mutex::new(config),
            telemetry: Mutex::new(tel),
            audio_buf,
            errors: Mutex::new(VecDeque::with_capacity(MAX_RECENT_ERRORS)),
            control_tx: Mutex::new(None),
            preview_tx,
            audio_reload_tx,
            vcam_reload_tx,
            reconnect_tx,
            audio_outputs: Mutex::new(Vec::new()),
            local_video_paused: Mutex::new(false),
            update_status: Mutex::new(None),
        });

        if let Some(err) = init_err {
            state.push_error(err);
        }
        state
    }

    pub fn push_error(&self, err: CamSpeakError) {
        tracing::warn!("{}", err);
        let mut q = self.errors.lock();
        // Deduplicate identical consecutive error codes within a short window so logs stay clean.
        if let Some(front) = q.front_mut() {
            if front.code == err.code && front.reason == err.reason {
                front.timestamp_ms = err.timestamp_ms;
                return;
            }
        }
        if q.len() >= MAX_RECENT_ERRORS {
            q.pop_back();
        }
        q.push_front(err);
    }

    pub fn clear_errors(&self) {
        self.errors.lock().clear();
    }

    pub fn snapshot(&self) -> TelemetrySnapshot {
        let mut snap = self.telemetry.lock().clone();
        snap.audio_rms = self.audio_buf.rms_level();
        snap.audio_peak = self.audio_buf.peak_level();
        snap.audio_underruns = self.audio_buf.underruns();
        snap.audio_overruns = self.audio_buf.overruns();
        snap.audio_muted = self.audio_buf.is_muted();
        snap.audio_gain_pct = self.audio_buf.gain_pct();
        snap.video_paused = *self.local_video_paused.lock() || snap.video_paused;
        snap.recent_errors = self.errors.lock().iter().cloned().collect();
        snap
    }

    pub fn set_drivers(&self, status: DriverStatus) {
        self.telemetry.lock().drivers = status;
    }

    pub fn set_adb_devices(&self, devices: Vec<AdbDeviceInfo>) {
        self.telemetry.lock().adb_devices = devices;
    }

    pub fn set_capabilities(&self, caps: DeviceCapabilitiesPayload) {
        let mut tel = self.telemetry.lock();
        tel.phone_name = caps.device_name.clone();
        tel.phone_model = caps.model.clone();
        tel.video_paused = caps.video_paused;
        tel.capabilities = Some(caps);
    }

    pub fn set_disconnected(&self) {
        *self.control_tx.lock() = None;
        self.audio_buf.clear();
        let mut tel = self.telemetry.lock();
        tel.state = ConnectionState::Listening;
        tel.transport = "none".to_string();
        tel.peer_addr.clear();
        tel.video_fps = 0.0;
        tel.bitrate_kbps = 0;
        tel.rtt_ms = 0;
        tel.session_id.clear();
    }

    pub fn send_control(&self, cmd: ControlCommand) -> bool {
        if let Some(tx) = self.control_tx.lock().as_ref() {
            tx.send(cmd).is_ok()
        } else {
            false
        }
    }

    pub fn save_config(&self) {
        let cfg = self.config.lock().clone();
        if let Err(err) = cfg.save(&self.config_path) {
            self.push_error(err);
        }
    }
}
