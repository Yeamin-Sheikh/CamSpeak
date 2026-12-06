//! Live telemetry snapshot shared between the streaming engine, CLI logger, and PC UI.

use crate::error::CamSpeakError;
use crate::protocol::DeviceCapabilitiesPayload;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConnectionState {
    Listening,
    Pairing,
    Streaming,
    Reconnecting,
    Error,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DriverStatus {
    pub vcam_registered: bool,
    pub vcam_active: bool,
    pub vcam_name: String,
    pub vcam_detail: String,
    pub vmic_installed: bool,
    pub vmic_active: bool,
    pub vmic_playback_name: String,
    pub vmic_recording_name: String,
    pub vmic_detail: String,
}

impl Default for DriverStatus {
    fn default() -> Self {
        Self {
            vcam_registered: false,
            vcam_active: false,
            vcam_name: "CamSpeak Camera".to_string(),
            vcam_detail: "Checking registration...".to_string(),
            vmic_installed: false,
            vmic_active: false,
            vmic_playback_name: String::new(),
            vmic_recording_name: String::new(),
            vmic_detail: "Checking virtual audio driver...".to_string(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AdbDeviceInfo {
    pub serial: String,
    pub state: String, // "device", "unauthorized", "offline"
    pub model: String,
    pub tunnel_active: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TelemetrySnapshot {
    pub state: ConnectionState,
    pub transport: String, // "none", "usb", "wifi"
    pub peer_addr: String,
    pub phone_name: String,
    pub phone_model: String,
    pub video_width: u32,
    pub video_height: u32,
    pub video_fps: f32,
    pub bitrate_kbps: u32,
    pub rtt_ms: u32,
    pub frames_decoded: u64,
    pub frames_dropped: u64,
    pub audio_rms: f32,
    pub audio_peak: f32,
    pub audio_underruns: u64,
    pub audio_overruns: u64,
    pub audio_muted: bool,
    pub video_paused: bool,
    pub audio_gain_pct: u32,
    #[serde(default)]
    pub aec_active: bool,
    #[serde(default)]
    pub aec_suppressing: bool,
    #[serde(default)]
    pub aec_device: String,
    pub encrypted: bool,
    pub session_id: String,
    pub host_name: String,
    pub local_ips: Vec<String>,
    pub stream_port: u16,
    pub pairing_pin: String,
    pub drivers: DriverStatus,
    pub adb_devices: Vec<AdbDeviceInfo>,
    pub capabilities: Option<DeviceCapabilitiesPayload>,
    pub recent_errors: Vec<CamSpeakError>,
}

impl Default for TelemetrySnapshot {
    fn default() -> Self {
        Self {
            state: ConnectionState::Listening,
            transport: "none".to_string(),
            peer_addr: String::new(),
            phone_name: String::new(),
            phone_model: String::new(),
            video_width: 0,
            video_height: 0,
            video_fps: 0.0,
            bitrate_kbps: 0,
            rtt_ms: 0,
            frames_decoded: 0,
            frames_dropped: 0,
            audio_rms: 0.0,
            audio_peak: 0.0,
            audio_underruns: 0,
            audio_overruns: 0,
            audio_muted: false,
            video_paused: false,
            audio_gain_pct: 100,
            aec_active: false,
            aec_suppressing: false,
            aec_device: String::new(),
            encrypted: true,
            session_id: String::new(),
            host_name: String::new(),
            local_ips: Vec::new(),
            stream_port: 47820,
            pairing_pin: String::new(),
            drivers: DriverStatus::default(),
            adb_devices: Vec::new(),
            capabilities: None,
            recent_errors: Vec::new(),
        }
    }
}
