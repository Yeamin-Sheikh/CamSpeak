//! Shared Rust core for CamSpeak (Windows PC + Android JNI).

pub mod audio;
pub mod config;
pub mod crypto;
pub mod error;
pub mod protocol;
pub mod stats;
pub mod vcam_shm;
pub mod video;

pub use config::AppConfig;
pub use error::{CamSpeakError, ErrorSeverity, Result};
pub use stats::{AdbDeviceInfo, ConnectionState, DriverStatus, TelemetrySnapshot};
