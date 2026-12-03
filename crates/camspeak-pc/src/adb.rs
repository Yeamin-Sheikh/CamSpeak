//! Automatic USB Android device detector and `adb reverse` tunnel manager.
//!
//! Why `adb reverse`:
//! Creating a reverse tunnel (`adb -s <serial> reverse tcp:<port> tcp:<port>`) maps the PC's
//! encrypted CamSpeak listener directly onto the phone's `127.0.0.1:<port>`. That means USB
//! streaming works over a standard charge/data cable with ~2 ms latency, zero Wi-Fi packet loss,
//! and zero firewall interference.

use crate::state::AppState;
use camspeak_core::error::CamSpeakError;
use camspeak_core::stats::AdbDeviceInfo;
use std::collections::HashSet;
use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Locates `adb.exe` across bundled drivers, sibling directory, `ANDROID_HOME`, and `PATH`.
pub fn find_adb_exe() -> Option<PathBuf> {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let candidates = [
                dir.join("adb.exe"),
                dir.join("drivers").join("adb").join("adb.exe"),
                dir.join("..").join("..").join("drivers").join("adb").join("adb.exe"),
            ];
            for c in candidates {
                if c.exists() {
                    return Some(c);
                }
            }
        }
    }

    for env_key in ["ANDROID_HOME", "ANDROID_SDK_ROOT"] {
        if let Ok(sdk) = std::env::var(env_key) {
            let p = PathBuf::from(sdk).join("platform-tools").join("adb.exe");
            if p.exists() {
                return Some(p);
            }
        }
    }

    if let Ok(local_app) = std::env::var("LOCALAPPDATA") {
        let p = PathBuf::from(local_app)
            .join("Android")
            .join("Sdk")
            .join("platform-tools")
            .join("adb.exe");
        if p.exists() {
            return Some(p);
        }
    }

    // Fallback to `PATH`
    if let Ok(out) = Command::new("where")
        .arg("adb.exe")
        .creation_flags(CREATE_NO_WINDOW)
        .output()
    {
        if out.status.success() {
            let text = String::from_utf8_lossy(&out.stdout);
            if let Some(first) = text.lines().next() {
                let p = PathBuf::from(first.trim());
                if p.exists() {
                    return Some(p);
                }
            }
        }
    }

    None
}

fn run_adb(adb: &PathBuf, args: &[&str]) -> Result<String, String> {
    let out = Command::new(adb)
        .args(args)
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map_err(|e| format!("failed to launch adb: {e}"))?;
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    let stderr = String::from_utf8_lossy(&out.stderr).to_string();
    if out.status.success() {
        Ok(stdout)
    } else {
        Err(if stderr.trim().is_empty() {
            stdout.trim().to_string()
        } else {
            stderr.trim().to_string()
        })
    }
}

/// Lists attached Android devices and sets up `adb reverse` tunnels for all authorized devices.
pub fn sync_adb_tunnels(port: u16, state: &AppState) -> Vec<AdbDeviceInfo> {
    let Some(adb) = find_adb_exe() else {
        return Vec::new();
    };

    let raw = match run_adb(&adb, &["devices", "-l"]) {
        Ok(s) => s,
        Err(_) => return Vec::new(),
    };

    let mut devices = Vec::new();
    let spec = format!("tcp:{port}");

    for line in raw.lines().skip(1) {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('*') {
            continue;
        }
        let mut parts = trimmed.split_whitespace();
        let Some(serial) = parts.next() else {
            continue;
        };
        let Some(dev_state) = parts.next() else {
            continue;
        };

        let mut model = serial.to_string();
        for kv in parts {
            if let Some(m) = kv.strip_prefix("model:") {
                model = m.replace('_', " ");
            }
        }

        let mut tunnel_active = false;
        if dev_state == "unauthorized" {
            state.push_error(CamSpeakError::adb_unauthorized(serial));
        } else if dev_state == "device" {
            match run_adb(&adb, &["-s", serial, "reverse", &spec, &spec]) {
                Ok(_) => {
                    tunnel_active = true;
                }
                Err(detail) => {
                    state.push_error(CamSpeakError::adb_tunnel_failed(serial, &detail));
                }
            }
        }

        devices.push(AdbDeviceInfo {
            serial: serial.to_string(),
            state: dev_state.to_string(),
            model,
            tunnel_active,
        });
    }

    devices
}

/// Launches the CamSpeak Android app directly on a USB-connected phone with the active pairing PIN
/// pre-filled over the trusted ADB channel so USB connection takes one click.
pub fn launch_phone_app_over_usb(serial: &str, port: u16, pin: &str) -> Result<String, String> {
    let adb = find_adb_exe().ok_or_else(|| "adb.exe not found".to_string())?;
    let spec = format!("tcp:{port}");
    let _ = run_adb(&adb, &["-s", serial, "reverse", &spec, &spec]);

    let port_str = port.to_string();
    run_adb(
        &adb,
        &[
            "-s",
            serial,
            "shell",
            "am",
            "start",
            "-n",
            "com.camspeak.app/.MainActivity",
            "--es",
            "usb_host",
            "127.0.0.1",
            "--ei",
            "usb_port",
            &port_str,
            "--es",
            "usb_pin",
            pin,
            "--ez",
            "auto_connect",
            "true",
        ],
    )
}

/// Spawns the background USB device watcher task.
pub fn spawn_adb_monitor(state: Arc<AppState>) {
    tokio::spawn(async move {
        let mut logged_missing = false;
        let mut active_serials: HashSet<String> = HashSet::new();
        loop {
            let (enabled, port) = {
                let cfg = state.config.lock();
                (cfg.auto_adb_tunnel, cfg.stream_port)
            };

            if enabled {
                let st = state.clone();
                let devices = tokio::task::spawn_blocking(move || {
                    if find_adb_exe().is_none() {
                        return Err(());
                    }
                    Ok(sync_adb_tunnels(port, &st))
                })
                .await
                .unwrap_or(Err(()));

                match devices {
                    Ok(list) => {
                        let new_serials: HashSet<String> = list
                            .iter()
                            .filter(|d| d.tunnel_active)
                            .map(|d| d.serial.clone())
                            .collect();
                        for s in new_serials.difference(&active_serials) {
                            tracing::info!("ADB USB reverse tunnel ready for device {s} on port {port}");
                        }
                        active_serials = new_serials;
                        state.set_adb_devices(list);
                    }
                    Err(()) => {
                        if !logged_missing {
                            logged_missing = true;
                            tracing::info!("adb.exe not detected; Wi-Fi pairing remains active");
                        }
                        state.set_adb_devices(Vec::new());
                    }
                }
            }

            tokio::time::sleep(Duration::from_millis(2500)).await;
        }
    });
}
