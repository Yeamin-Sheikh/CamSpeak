//! Structured, actionable error taxonomy shared by the PC app, CLI, and Android JNI core.
//!
//! Why this module exists:
//! Instead of letting raw OS error codes (`HRESULT 0x80070005`, `ECONNREFUSED`, JNI exceptions)
//! bubble up as cryptic failures, every layer translates faults into a `CamSpeakError` carrying:
//! - a stable diagnostic code (`CS-<AREA>-<NUM>`)
//! - a plain-English title
//! - the concrete root cause (what failed and why)
//! - a direct recovery step the user or UI can act on.

use serde::{Deserialize, Serialize};
use std::fmt;
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ErrorSeverity {
    Info,
    Warning,
    Error,
    Fatal,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CamSpeakError {
    pub code: String,
    pub severity: ErrorSeverity,
    pub title: String,
    pub reason: String,
    pub suggestion: String,
    pub recoverable: bool,
    pub timestamp_ms: u64,
}

impl CamSpeakError {
    pub fn new(
        code: impl Into<String>,
        severity: ErrorSeverity,
        title: impl Into<String>,
        reason: impl Into<String>,
        suggestion: impl Into<String>,
        recoverable: bool,
    ) -> Self {
        let timestamp_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        Self {
            code: code.into(),
            severity,
            title: title.into(),
            reason: reason.into(),
            suggestion: suggestion.into(),
            recoverable,
            timestamp_ms,
        }
    }

    // --- Network & Transport (CS-NET-1xx) ---

    pub fn bind_failed(port: u16, os_err: &str) -> Self {
        Self::new(
            "CS-NET-101",
            ErrorSeverity::Fatal,
            format!("Cannot listen on port {port}"),
            format!("The operating system rejected binding TCP port {port}: {os_err}"),
            "Close any other CamSpeak instance or choose another port in Settings.",
            true,
        )
    }

    pub fn connect_failed(target: &str, os_err: &str) -> Self {
        Self::new(
            "CS-NET-102",
            ErrorSeverity::Error,
            format!("Could not reach {target}"),
            format!("TCP connection to {target} failed: {os_err}"),
            "Check that CamSpeak is running on the PC, both devices share the same Wi-Fi (or USB tunnel is active), and Windows Firewall allows CamSpeak.",
            true,
        )
    }

    pub fn connection_lost(reason: &str) -> Self {
        Self::new(
            "CS-NET-103",
            ErrorSeverity::Warning,
            "Phone connection dropped",
            format!("The active stream closed unexpectedly: {reason}"),
            "Keep the USB cable firmly connected or stay within Wi-Fi range. Reconnecting automatically.",
            true,
        )
    }

    pub fn heartbeat_timeout(timeout_ms: u64) -> Self {
        Self::new(
            "CS-NET-104",
            ErrorSeverity::Warning,
            "Stream timed out",
            format!("No packets or keepalive replies arrived for {timeout_ms} ms."),
            "Check if the phone screen locked with battery optimization active, or switch to USB mode for rock-solid stability.",
            true,
        )
    }

    // --- Security & Authentication (CS-SEC-2xx) ---

    pub fn auth_rejected(detail: &str) -> Self {
        Self::new(
            "CS-SEC-201",
            ErrorSeverity::Error,
            "Pairing PIN rejected",
            format!("Mutual cryptographic authentication failed: {detail}"),
            "Verify the 6-digit PIN shown on your PC or re-scan the pairing QR code.",
            true,
        )
    }

    pub fn decrypt_failed(seq: u32, detail: &str) -> Self {
        Self::new(
            "CS-SEC-202",
            ErrorSeverity::Error,
            "Encrypted frame failed integrity check",
            format!("ChaCha20-Poly1305 authentication failed on packet #{seq}: {detail}"),
            "Session was terminated to protect your stream. Reconnect to establish fresh X25519 keys.",
            true,
        )
    }

    pub fn replay_detected(seq: u32) -> Self {
        Self::new(
            "CS-SEC-203",
            ErrorSeverity::Error,
            "Out-of-sequence or replayed packet blocked",
            format!("Packet #{seq} violated monotonic nonce ordering."),
            "Session was closed as a security guardrail. Reconnect from your phone.",
            true,
        )
    }

    pub fn rate_limited(remote: &str) -> Self {
        Self::new(
            "CS-SEC-204",
            ErrorSeverity::Warning,
            "Too many failed pairing attempts",
            format!("Temporary lockout applied to {remote} after repeated invalid PIN attempts."),
            "Wait 15 seconds and verify the 6-digit pairing PIN before trying again.",
            true,
        )
    }

    // --- Protocol & Framing (CS-PROTO-3xx) ---

    pub fn protocol_invalid(detail: &str) -> Self {
        Self::new(
            "CS-PROTO-301",
            ErrorSeverity::Error,
            "Malformed protocol packet",
            format!("Received data did not match CamSpeak v1 framing: {detail}"),
            "Ensure both the PC program and Android app are updated to the same CamSpeak version.",
            true,
        )
    }

    pub fn payload_too_large(len: usize, max: usize) -> Self {
        Self::new(
            "CS-PROTO-302",
            ErrorSeverity::Error,
            "Oversized frame rejected",
            format!("Frame size ({len} bytes) exceeded the safety guardrail ({max} bytes)."),
            "Lower the phone video bitrate or resolution in CamSpeak settings.",
            true,
        )
    }

    // --- Camera & Video Decoder (CS-CAM-4xx) ---

    pub fn video_decoder_error(detail: &str) -> Self {
        Self::new(
            "CS-CAM-401",
            ErrorSeverity::Error,
            "Video decoder error",
            format!("Could not decode incoming H.264 video stream: {detail}"),
            "CamSpeak requested a fresh keyframe automatically. If this persists, switch to 720p 30fps.",
            true,
        )
    }

    pub fn android_camera_error(detail: &str) -> Self {
        Self::new(
            "CS-CAM-402",
            ErrorSeverity::Error,
            "Phone camera unavailable",
            format!("Android Camera2 reported an error: {detail}"),
            "Grant Camera permission and close any other app currently using the phone camera.",
            true,
        )
    }

    // --- Audio & Virtual Microphone (CS-AUD-5xx) ---

    pub fn audio_device_missing(detail: &str) -> Self {
        Self::new(
            "CS-AUD-501",
            ErrorSeverity::Warning,
            "Virtual microphone driver not ready",
            format!("No virtual audio cable playback endpoint was found: {detail}"),
            "Click 'Install Virtual Drivers' in CamSpeak Setup (takes 10 seconds, one UAC prompt) so Discord, Zoom, and OBS can see the phone microphone.",
            true,
        )
    }

    pub fn audio_stream_error(detail: &str) -> Self {
        Self::new(
            "CS-AUD-502",
            ErrorSeverity::Error,
            "Windows audio output interrupted",
            format!("WASAPI audio render stream failed: {detail}"),
            "Verify the virtual audio device is enabled in Windows Sound settings (48 kHz). CamSpeak will retry automatically.",
            true,
        )
    }

    // --- Drivers & Virtual Camera (CS-DRV-6xx) ---

    pub fn vcam_registration_missing(detail: &str) -> Self {
        Self::new(
            "CS-DRV-601",
            ErrorSeverity::Warning,
            "Virtual camera not registered",
            format!("Windows Media Foundation could not start CamSpeak Camera: {detail}"),
            "Click 'Install Virtual Drivers' in CamSpeak Setup to register camspeak_vcam.dll with Windows FrameServer.",
            true,
        )
    }

    pub fn vcam_runtime_error(detail: &str) -> Self {
        Self::new(
            "CS-DRV-602",
            ErrorSeverity::Error,
            "Virtual camera bridge error",
            format!("Failed to update shared frame buffer for Windows FrameServer: {detail}"),
            "Check Windows Camera privacy settings (Settings > Privacy & security > Camera) and restart CamSpeak.",
            true,
        )
    }

    // --- USB / ADB Tunnel (CS-ADB-7xx) ---

    pub fn adb_not_found() -> Self {
        Self::new(
            "CS-ADB-701",
            ErrorSeverity::Info,
            "ADB tool not detected for USB mode",
            "Could not locate adb.exe in PATH or the bundled drivers folder.",
            "Wi-Fi mode still works normally. For USB mode, keep adb.exe alongside CamSpeak or install Android Platform Tools.",
            true,
        )
    }

    pub fn adb_unauthorized(serial: &str) -> Self {
        Self::new(
            "CS-ADB-702",
            ErrorSeverity::Warning,
            "Phone USB debugging not authorized",
            format!("Android device {serial} is connected via USB, but RSA debugging authorization is still pending."),
            "Unlock your phone and tap 'Allow USB debugging' (check 'Always allow from this computer').",
            true,
        )
    }

    pub fn adb_tunnel_failed(serial: &str, detail: &str) -> Self {
        Self::new(
            "CS-ADB-703",
            ErrorSeverity::Warning,
            "USB tunnel setup failed",
            format!("adb reverse failed for device {serial}: {detail}"),
            "Unplug and reconnect the USB cable, or switch USB mode to File Transfer (MTP).",
            true,
        )
    }

    pub fn config_error(detail: &str) -> Self {
        Self::new(
            "CS-CFG-801",
            ErrorSeverity::Warning,
            "Configuration warning",
            format!("Could not read or save config.json cleanly: {detail}"),
            "Using safe default settings. Check folder write permissions.",
            true,
        )
    }

    // --- Updates & Platform Guardrails (CS-UPD-9xx) ---

    pub fn update_check_failed(detail: &str) -> Self {
        Self::new(
            "CS-UPD-901",
            ErrorSeverity::Warning,
            "Could not check for updates",
            format!("Update check against Cloudflare failed: {detail}"),
            "Check your internet connection and try Check for updates again.",
            true,
        )
    }

    pub fn update_checksum_mismatch(expected: &str, actual: &str) -> Self {
        Self::new(
            "CS-UPD-902",
            ErrorSeverity::Error,
            "Update blocked by SHA-256 verification",
            format!("Downloaded file hash ({actual}) did not match signed manifest ({expected})."),
            "The unverified download was deleted for security. Retry later or download from GitHub.",
            true,
        )
    }

    pub fn unsupported_windows_version(build: u32) -> Self {
        Self::new(
            "CS-DRV-603",
            ErrorSeverity::Fatal,
            "Windows 11 required for native virtual camera",
            format!("Detected Windows build {build}; Media Foundation virtual cameras require Windows 11 build 22000 or newer."),
            "Upgrade to Windows 11 to use CamSpeak Camera natively without kernel drivers.",
            false,
        )
    }
}

impl fmt::Display for CamSpeakError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "[{}] {}: {} | Fix: {}",
            self.code, self.title, self.reason, self.suggestion
        )
    }
}

impl std::error::Error for CamSpeakError {}

pub type Result<T> = std::result::Result<T, CamSpeakError>;
