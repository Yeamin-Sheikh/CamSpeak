//! Binary framing protocol v1 for CamSpeak (used identically over USB ADB tunnel and Wi-Fi TCP).
//!
//! Wire Header Layout (24 bytes, little-endian):
//!   [0..4]   magic       : b"CSPK"
//!   [4]      version     : u8  (1)
//!   [5]      msg_type    : u8  (MessageType)
//!   [6..8]   flags       : u16 (bit 0 = ENCRYPTED, bit 1 = KEYFRAME, bit 2 = CONFIG/SPS_PPS)
//!   [8..12]  seq         : u32 (monotonic sequence number per direction)
//!   [12..20] pts_us      : u64 (microseconds presentation timestamp / ping timestamp)
//!   [20..24] payload_len : u32 (byte length of payload immediately following header)
//!
//! Why fixed-header binary framing:
//! - Zero parsing ambiguity and minimal overhead (~24 bytes per frame)
//! - Exact 24-byte header is passed verbatim as AEAD Associated Data (AAD) to ChaCha20-Poly1305,
//!   preventing any tampering with timestamps, flags, sequence numbers, or frame types.

use crate::error::{CamSpeakError, Result};
use serde::{Deserialize, Serialize};

pub const PROTOCOL_MAGIC: [u8; 4] = *b"CSPK";
pub const PROTOCOL_VERSION: u8 = 1;
pub const HEADER_SIZE: usize = 24;

/// Hard upper limit on any single packet payload (8 MiB).
/// Guardrail prevents a buggy peer or network attacker from triggering unbounded memory allocation.
pub const MAX_PAYLOAD_BYTES: usize = 8 * 1024 * 1024;

pub const FLAG_ENCRYPTED: u16 = 0x0001;
pub const FLAG_KEYFRAME: u16 = 0x0002;
pub const FLAG_VIDEO_CONFIG: u16 = 0x0004;

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MessageType {
    ClientHello = 0x01,
    ServerHello = 0x02,
    AuthVerify = 0x03,
    AuthResult = 0x04,

    VideoConfig = 0x10,
    VideoFrame = 0x11,
    AudioFrame = 0x12,

    ControlCommand = 0x20,
    ControlAck = 0x21,
    DeviceCapabilities = 0x22,

    Ping = 0x30,
    Pong = 0x31,
    Goodbye = 0x3F,
}

impl MessageType {
    pub fn from_u8(v: u8) -> Result<Self> {
        match v {
            0x01 => Ok(Self::ClientHello),
            0x02 => Ok(Self::ServerHello),
            0x03 => Ok(Self::AuthVerify),
            0x04 => Ok(Self::AuthResult),
            0x10 => Ok(Self::VideoConfig),
            0x11 => Ok(Self::VideoFrame),
            0x12 => Ok(Self::AudioFrame),
            0x20 => Ok(Self::ControlCommand),
            0x21 => Ok(Self::ControlAck),
            0x22 => Ok(Self::DeviceCapabilities),
            0x30 => Ok(Self::Ping),
            0x31 => Ok(Self::Pong),
            0x3F => Ok(Self::Goodbye),
            other => Err(CamSpeakError::protocol_invalid(&format!(
                "unknown message type 0x{other:02X}"
            ))),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PacketHeader {
    pub version: u8,
    pub msg_type: MessageType,
    pub flags: u16,
    pub seq: u32,
    pub pts_us: u64,
    pub payload_len: u32,
}

impl PacketHeader {
    pub fn encode(&self) -> [u8; HEADER_SIZE] {
        let mut buf = [0u8; HEADER_SIZE];
        buf[0..4].copy_from_slice(&PROTOCOL_MAGIC);
        buf[4] = self.version;
        buf[5] = self.msg_type as u8;
        buf[6..8].copy_from_slice(&self.flags.to_le_bytes());
        buf[8..12].copy_from_slice(&self.seq.to_le_bytes());
        buf[12..20].copy_from_slice(&self.pts_us.to_le_bytes());
        buf[20..24].copy_from_slice(&self.payload_len.to_le_bytes());
        buf
    }

    pub fn decode(buf: &[u8; HEADER_SIZE]) -> Result<Self> {
        if buf[0..4] != PROTOCOL_MAGIC {
            return Err(CamSpeakError::protocol_invalid(
                "invalid magic bytes (expected CSPK)",
            ));
        }
        let version = buf[4];
        if version != PROTOCOL_VERSION {
            return Err(CamSpeakError::protocol_invalid(&format!(
                "unsupported protocol version {version} (expected {PROTOCOL_VERSION})"
            )));
        }
        let msg_type = MessageType::from_u8(buf[5])?;
        let flags = u16::from_le_bytes([buf[6], buf[7]]);
        let seq = u32::from_le_bytes([buf[8], buf[9], buf[10], buf[11]]);
        let pts_us = u64::from_le_bytes([
            buf[12], buf[13], buf[14], buf[15], buf[16], buf[17], buf[18], buf[19],
        ]);
        let payload_len = u32::from_le_bytes([buf[20], buf[21], buf[22], buf[23]]);

        if (payload_len as usize) > MAX_PAYLOAD_BYTES {
            return Err(CamSpeakError::payload_too_large(
                payload_len as usize,
                MAX_PAYLOAD_BYTES,
            ));
        }

        Ok(Self {
            version,
            msg_type,
            flags,
            seq,
            pts_us,
            payload_len,
        })
    }

    pub fn is_encrypted(&self) -> bool {
        (self.flags & FLAG_ENCRYPTED) != 0
    }

    pub fn is_keyframe(&self) -> bool {
        (self.flags & FLAG_KEYFRAME) != 0
    }
}

// --- Handshake Payloads ---

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CameraOption {
    pub id: String,
    pub label: String,
    pub facing: String, // "back", "front", "external"
    pub has_flash: bool,
    pub resolutions: Vec<ResolutionOption>,
    pub fps_options: Vec<u32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolutionOption {
    pub width: u32,
    pub height: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeviceCapabilitiesPayload {
    pub device_name: String,
    pub model: String,
    pub android_version: String,
    pub api_level: u32,
    pub cameras: Vec<CameraOption>,
    pub active_camera_id: String,
    pub active_width: u32,
    pub active_height: u32,
    pub active_fps: u32,
    pub active_bitrate_kbps: u32,
    pub rotation_deg: u16,
    #[serde(default = "default_orientation_mode")]
    pub orientation_mode: String, // "auto", "landscape", "portrait", "manual"
    #[serde(default)]
    pub mirror_video: bool,
    pub torch_on: bool,
    pub video_paused: bool,
    pub audio_muted: bool,
    pub audio_sample_rate: u32,
    pub audio_channels: u8,
}

fn default_orientation_mode() -> String {
    "auto".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClientHelloPayload {
    pub device_id: String,
    pub device_name: String,
    pub model: String,
    pub app_version: String,
    pub transport: String, // "usb" or "wifi"
    pub client_pubkey_hex: String,
    pub client_nonce_hex: String,
    pub capabilities: Option<DeviceCapabilitiesPayload>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServerHelloPayload {
    pub host_name: String,
    pub app_version: String,
    pub server_pubkey_hex: String,
    pub server_nonce_hex: String,
    /// Server proves knowledge of the pairing PIN before the client ever reveals its proof.
    pub server_auth_mac_hex: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuthVerifyPayload {
    pub client_auth_mac_hex: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuthResultPayload {
    pub accepted: bool,
    pub session_id: String,
    pub error: Option<CamSpeakError>,
}

// --- Media Metadata & Control ---

/// Compact 16-byte header prepended inside encrypted VideoConfig payload (before Annex-B SPS/PPS bytes).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VideoConfigMeta {
    pub width: u32,
    pub height: u32,
    pub fps: u16,
    pub rotation_deg: u16,
    pub codec: u8, // 0 = H.264 Annex-B
}

impl VideoConfigMeta {
    pub const SIZE: usize = 16;

    pub fn encode(&self) -> [u8; Self::SIZE] {
        let mut out = [0u8; Self::SIZE];
        out[0..4].copy_from_slice(&self.width.to_le_bytes());
        out[4..8].copy_from_slice(&self.height.to_le_bytes());
        out[8..10].copy_from_slice(&self.fps.to_le_bytes());
        out[10..12].copy_from_slice(&self.rotation_deg.to_le_bytes());
        out[12] = self.codec;
        out
    }

    pub fn decode(bytes: &[u8]) -> Result<Self> {
        if bytes.len() < Self::SIZE {
            return Err(CamSpeakError::protocol_invalid(
                "VideoConfig payload shorter than 16-byte metadata header",
            ));
        }
        let width = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
        let height = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
        let fps = u16::from_le_bytes([bytes[8], bytes[9]]);
        let rotation_deg = u16::from_le_bytes([bytes[10], bytes[11]]);
        let codec = bytes[12];
        if width == 0 || height == 0 || width > 4096 || height > 4096 {
            return Err(CamSpeakError::protocol_invalid(&format!(
                "invalid video dimensions {width}x{height}"
            )));
        }
        Ok(Self {
            width,
            height,
            fps: fps.max(1),
            rotation_deg: rotation_deg % 360,
            codec,
        })
    }
}

/// Compact 8-byte header prepended inside encrypted AudioFrame payload (before PCM16 LE samples).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioFrameMeta {
    pub sample_rate: u32,
    pub channels: u8,
    pub codec: u8, // 0 = PCM16 LE, 1 = Opus (reserved)
    pub sample_frames: u16,
}

impl AudioFrameMeta {
    pub const SIZE: usize = 8;

    pub fn encode(&self) -> [u8; Self::SIZE] {
        let mut out = [0u8; Self::SIZE];
        out[0..4].copy_from_slice(&self.sample_rate.to_le_bytes());
        out[4] = self.channels;
        out[5] = self.codec;
        out[6..8].copy_from_slice(&self.sample_frames.to_le_bytes());
        out
    }

    pub fn decode(bytes: &[u8]) -> Result<Self> {
        if bytes.len() < Self::SIZE {
            return Err(CamSpeakError::protocol_invalid(
                "AudioFrame payload shorter than 8-byte metadata header",
            ));
        }
        let sample_rate = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
        let channels = bytes[4];
        let codec = bytes[5];
        let sample_frames = u16::from_le_bytes([bytes[6], bytes[7]]);
        if !(8000..=192000).contains(&sample_rate) || !(1..=2).contains(&channels) {
            return Err(CamSpeakError::protocol_invalid(&format!(
                "unsupported audio parameters {sample_rate} Hz, {channels} ch"
            )));
        }
        Ok(Self {
            sample_rate,
            channels,
            codec,
            sample_frames,
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum ControlCommand {
    SwitchCamera { camera_id: String },
    SetVideoFormat { width: u32, height: u32, fps: u32, bitrate_kbps: u32 },
    SetRotation { degrees: u16 },
    SetOrientationMode { mode: String },
    SetMirrorVideo { enabled: bool },
    SetTorch { enabled: bool },
    TriggerAutofocus,
    SetVideoPaused { paused: bool },
    SetAudioMuted { muted: bool },
    RequestKeyframe,
    QueryCapabilities,
    Reconnect,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ControlAckPayload {
    pub ok: bool,
    pub message: String,
    pub error: Option<CamSpeakError>,
    pub capabilities: Option<DeviceCapabilitiesPayload>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GoodbyePayload {
    pub reason: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn header_roundtrip_and_bounds() {
        let hdr = PacketHeader {
            version: PROTOCOL_VERSION,
            msg_type: MessageType::VideoFrame,
            flags: FLAG_ENCRYPTED | FLAG_KEYFRAME,
            seq: 42,
            pts_us: 123_456_789,
            payload_len: 1024,
        };
        let raw = hdr.encode();
        let parsed = PacketHeader::decode(&raw).expect("valid header");
        assert_eq!(parsed, hdr);
        assert!(parsed.is_encrypted());
        assert!(parsed.is_keyframe());

        // Oversized payload must fail guardrail
        let mut bad = raw;
        bad[20..24].copy_from_slice(&((MAX_PAYLOAD_BYTES as u32) + 1).to_le_bytes());
        let err = PacketHeader::decode(&bad).unwrap_err();
        assert_eq!(err.code, "CS-PROTO-302");
    }
}
