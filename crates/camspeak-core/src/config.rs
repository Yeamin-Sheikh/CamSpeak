//! Persistent JSON configuration (`config.json`) with safe validation guardrails.

use crate::crypto::generate_pairing_pin;
use crate::error::{CamSpeakError, Result};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

pub const DEFAULT_STREAM_PORT: u16 = 47820;
pub const DEFAULT_UI_PORT: u16 = 47821;
pub const DEFAULT_UPDATE_MANIFEST_URL: &str = "https://camspeak.sheikhtech.workers.dev/latest.json";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppConfig {
    pub host_name: String,
    pub stream_port: u16,
    pub ui_port: u16,
    pub pairing_pin: String,
    pub auto_adb_tunnel: bool,
    pub enable_mdns_discovery: bool,
    #[serde(default = "default_true")]
    pub start_with_windows: bool,
    #[serde(default = "default_true")]
    pub minimize_to_tray: bool,
    #[serde(default = "default_true")]
    pub auto_wake_on_meeting: bool,
    #[serde(default = "default_true")]
    pub mirror_output: bool,
    #[serde(default = "default_true")]
    pub echo_cancellation: bool,
    #[serde(default = "default_update_url")]
    pub update_url: String,
    pub preferred_audio_output: Option<String>,
    pub audio_gain_pct: u32,
    pub audio_muted: bool,
    pub noise_gate_db: f32,
    pub mirror_preview: bool,
    pub theme: String, // "system" | "light" | "dark"
    pub default_width: u32,
    pub default_height: u32,
    pub default_fps: u32,
    pub default_bitrate_kbps: u32,
}

fn default_true() -> bool {
    true
}

fn default_update_url() -> String {
    DEFAULT_UPDATE_MANIFEST_URL.to_string()
}

impl Default for AppConfig {
    fn default() -> Self {
        let host_name = std::env::var("COMPUTERNAME")
            .or_else(|_| std::env::var("HOSTNAME"))
            .unwrap_or_else(|_| "CamSpeak-PC".to_string());
        Self {
            host_name,
            stream_port: DEFAULT_STREAM_PORT,
            ui_port: DEFAULT_UI_PORT,
            pairing_pin: generate_pairing_pin(),
            auto_adb_tunnel: true,
            enable_mdns_discovery: true,
            start_with_windows: true,
            minimize_to_tray: true,
            auto_wake_on_meeting: true,
            mirror_output: true,
            echo_cancellation: true,
            update_url: DEFAULT_UPDATE_MANIFEST_URL.to_string(),
            preferred_audio_output: None,
            audio_gain_pct: 100,
            audio_muted: false,
            noise_gate_db: 100.0, // disabled by default
            mirror_preview: false,
            theme: "system".to_string(),
            default_width: 1280,
            default_height: 720,
            default_fps: 30,
            default_bitrate_kbps: 4500,
        }
    }
}

impl AppConfig {
    /// Enforces sensible bounds after loading user-edited JSON so malformed values never crash.
    pub fn sanitize(&mut self) {
        if self.stream_port < 1024 {
            self.stream_port = DEFAULT_STREAM_PORT;
        }
        if self.ui_port < 1024 || self.ui_port == self.stream_port {
            self.ui_port = self.stream_port.saturating_add(1).max(DEFAULT_UI_PORT);
        }
        if self.pairing_pin.len() != 6 || !self.pairing_pin.chars().all(|c| c.is_ascii_digit()) {
            self.pairing_pin = generate_pairing_pin();
        }
        self.audio_gain_pct = self.audio_gain_pct.min(250);
        self.noise_gate_db = self.noise_gate_db.clamp(10.0, 100.0);
        if self.default_width < 320 || self.default_width > 3840 {
            self.default_width = 1280;
        }
        if self.default_height < 240 || self.default_height > 2160 {
            self.default_height = 720;
        }
        if ![15, 24, 30, 60].contains(&self.default_fps) {
            self.default_fps = 30;
        }
        self.default_bitrate_kbps = self.default_bitrate_kbps.clamp(500, 20_000);
        if !matches!(self.theme.as_str(), "system" | "light" | "dark") {
            self.theme = "system".to_string();
        }
    }

    pub fn load_or_create(path: &Path) -> (Self, Option<CamSpeakError>) {
        if path.exists() {
            match fs::read_to_string(path) {
                Ok(raw) => match serde_json::from_str::<Self>(&raw) {
                    Ok(mut cfg) => {
                        cfg.sanitize();
                        return (cfg, None);
                    }
                    Err(e) => {
                        let cfg = Self::default();
                        let _ = cfg.save(path);
                        return (
                            cfg,
                            Some(CamSpeakError::config_error(&format!(
                                "JSON parse error in {}: {e}",
                                path.display()
                            ))),
                        );
                    }
                },
                Err(e) => {
                    return (
                        Self::default(),
                        Some(CamSpeakError::config_error(&format!(
                            "Could not read {}: {e}",
                            path.display()
                        ))),
                    );
                }
            }
        }

        let cfg = Self::default();
        let err = cfg.save(path).err();
        (cfg, err)
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|e| {
                CamSpeakError::config_error(&format!("create_dir_all failed: {e}"))
            })?;
        }
        let body = serde_json::to_string_pretty(self)
            .map_err(|e| CamSpeakError::config_error(&format!("serialize failed: {e}")))?;
        // Atomic write via temp file + rename prevents corrupted config.json on sudden power loss.
        let tmp: PathBuf = path.with_extension("json.tmp");
        fs::write(&tmp, body)
            .map_err(|e| CamSpeakError::config_error(&format!("write temp config failed: {e}")))?;
        fs::rename(&tmp, path)
            .or_else(|_| {
                let _ = fs::remove_file(path);
                fs::rename(&tmp, path)
            })
            .map_err(|e| CamSpeakError::config_error(&format!("rename config failed: {e}")))?;
        Ok(())
    }
}
