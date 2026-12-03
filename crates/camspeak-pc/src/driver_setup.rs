//! Self-contained driver verification and one-click elevated installer for CamSpeak PC.
//!
//! Installs everything the PC needs in a single UAC elevation so end users never hunt for drivers:
//! 1. Registers our pure-Rust `camspeak_vcam.dll` COM server in HKLM (Windows 11 FrameServer).
//! 2. Installs the bundled WHQL-signed VB-Audio Virtual Cable (`VBCABLE_Setup_x64.exe -i -h`)
//!    if not already installed.
//! 3. Adds a Windows Firewall Private-profile inbound rule for CamSpeak's TCP + UDP discovery ports.

use crate::audio_out::detect_virtual_mic_driver;
use camspeak_core::stats::DriverStatus;
use camspeak_core::vcam_shm::{VCAM_CLSID_STR, VCAM_FRIENDLY_NAME};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use windows::Win32::System::Registry::{
    HKEY, HKEY_LOCAL_MACHINE, KEY_READ, REG_VALUE_TYPE, RegCloseKey, RegOpenKeyExW, RegQueryValueExW,
};
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::SW_HIDE;
use windows_core::{HSTRING, PCWSTR};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Locates `camspeak_vcam.dll` alongside `camspeak.exe` or in Cargo's workspace `target/` output.
pub fn locate_vcam_dll() -> Option<PathBuf> {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let candidates = [
                dir.join("camspeak_vcam.dll"),
                dir.join("..").join("release").join("camspeak_vcam.dll"),
                dir.join("..").join("debug").join("camspeak_vcam.dll"),
            ];
            for c in candidates {
                if c.exists() {
                    return Some(c.canonicalize().unwrap_or(c));
                }
            }
        }
    }
    let cwd_candidates = [
        PathBuf::from("camspeak_vcam.dll"),
        PathBuf::from(r"target\release\camspeak_vcam.dll"),
        PathBuf::from(r"target\debug\camspeak_vcam.dll"),
    ];
    for c in cwd_candidates {
        if c.exists() {
            return Some(c.canonicalize().unwrap_or(c));
        }
    }
    None
}

/// Locates the bundled `VBCABLE_Setup_x64.exe` inside the `drivers/vbcable` folder.
pub fn locate_vbcable_installer() -> Option<PathBuf> {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let candidates = [
                dir.join("drivers").join("vbcable").join("VBCABLE_Setup_x64.exe"),
                dir.join("..").join("..").join("drivers").join("vbcable").join("VBCABLE_Setup_x64.exe"),
            ];
            for c in candidates {
                if c.exists() {
                    return Some(c.canonicalize().unwrap_or(c));
                }
            }
        }
    }
    let p = PathBuf::from(r"drivers\vbcable\VBCABLE_Setup_x64.exe");
    if p.exists() {
        return Some(p.canonicalize().unwrap_or(p));
    }
    None
}

/// Strips Windows `\\?\` extended-path prefix produced by `canonicalize()`, because `regsvr32`
/// and Windows FrameServer expect normal `C:\...` Win32 paths in `InprocServer32`.
fn clean_win32_path(p: &Path) -> String {
    let s = p.to_string_lossy();
    s.strip_prefix(r"\\?\").unwrap_or(&s).to_string()
}

/// Checks HKLM COM registration for `camspeak_vcam.dll` and verifies the DLL file exists on disk.
pub fn is_vcam_registered() -> (bool, String) {
    unsafe {
        let subkey = format!(r"Software\Classes\CLSID\{VCAM_CLSID_STR}\InprocServer32");
        let subkey_w = HSTRING::from(&subkey);
        let mut hkey = HKEY::default();
        let rc = RegOpenKeyExW(
            HKEY_LOCAL_MACHINE,
            PCWSTR(subkey_w.as_ptr()),
            0,
            KEY_READ,
            &mut hkey,
        );
        if rc.0 != 0 {
            return (
                false,
                "COM class not registered in HKLM. Click 'Install Virtual Drivers' in Setup."
                    .to_string(),
            );
        }

        let mut buf = vec![0u16; 1024];
        let mut byte_len = (buf.len() * 2) as u32;
        let mut val_type = REG_VALUE_TYPE(0);
        let q = RegQueryValueExW(
            hkey,
            PCWSTR::null(),
            None,
            Some(&mut val_type),
            Some(buf.as_mut_ptr() as *mut u8),
            Some(&mut byte_len),
        );
        let _ = RegCloseKey(hkey);

        if q.0 != 0 {
            return (false, "COM registry value is empty.".to_string());
        }

        let char_len = (byte_len as usize / 2).saturating_sub(1);
        let dll_path = String::from_utf16_lossy(&buf[..char_len.min(buf.len())]);
        let clean = dll_path.trim_end_matches('\0').to_string();
        if Path::new(&clean).exists() {
            (true, format!("Registered ({clean})"))
        } else {
            (
                false,
                format!("Registered path missing on disk ({clean}). Re-run driver setup."),
            )
        }
    }
}

pub fn probe_driver_status() -> DriverStatus {
    let (vcam_reg, vcam_detail) = is_vcam_registered();
    let (vmic_inst, cable_in, cable_out, _) = detect_virtual_mic_driver();
    DriverStatus {
        vcam_registered: vcam_reg,
        vcam_active: false,
        vcam_name: VCAM_FRIENDLY_NAME.to_string(),
        vcam_detail,
        vmic_installed: vmic_inst,
        vmic_active: false,
        vmic_playback_name: cable_in,
        vmic_recording_name: cable_out.clone(),
        vmic_detail: if vmic_inst {
            format!("Installed. Recording endpoint: '{cable_out}'")
        } else {
            "Not installed. Click 'Install Virtual Drivers' to install bundled VB-CABLE."
                .to_string()
        },
    }
}

/// Runs setup directly when already elevated (e.g. `camspeak --setup` under `agy-sudo`),
/// or launches a single UAC-elevated PowerShell setup helper when triggered from the non-elevated UI.
pub fn run_driver_install(stream_port: u16, direct_elevated: bool) -> Result<String, String> {
    let dll = locate_vcam_dll().ok_or_else(|| {
        "Could not locate camspeak_vcam.dll next to camspeak.exe. Build the workspace first."
            .to_string()
    })?;
    let dll_clean = clean_win32_path(&dll);
    let vbcable = locate_vbcable_installer().map(|p| clean_win32_path(&p));
    let (vmic_already, _, _, _) = detect_virtual_mic_driver();

    let mut script_lines = vec![
        "$ErrorActionPreference = 'Stop'".to_string(),
        format!(
            "$p = Start-Process -FilePath 'regsvr32.exe' -ArgumentList @('/s', '\"{dll_clean}\"') -Wait -PassThru; if ($p.ExitCode -ne 0) {{ throw \"regsvr32 failed with exit code $($p.ExitCode)\" }}"
        ),
        "Remove-NetFirewallRule -DisplayName 'CamSpeak Stream' -ErrorAction SilentlyContinue".to_string(),
        format!(
            "New-NetFirewallRule -DisplayName 'CamSpeak Stream' -Direction Inbound -Action Allow -Protocol TCP -LocalPort {stream_port} -Profile Private,Domain | Out-Null"
        ),
        "Remove-NetFirewallRule -DisplayName 'CamSpeak Discovery' -ErrorAction SilentlyContinue".to_string(),
        "New-NetFirewallRule -DisplayName 'CamSpeak Discovery' -Direction Inbound -Action Allow -Protocol UDP -LocalPort 47822 -Profile Private,Domain | Out-Null".to_string(),
    ];

    if !vmic_already {
        if let Some(ref installer) = vbcable {
            let parent = Path::new(installer)
                .parent()
                .map(|p| p.to_string_lossy().to_string())
                .unwrap_or_default();
            script_lines.push(format!(
                "$vb = Start-Process -FilePath \"{installer}\" -WorkingDirectory \"{parent}\" -ArgumentList '-i', '-h' -Wait -PassThru; if ($vb.ExitCode -ne 0 -and $vb.ExitCode -ne 3010) {{ throw \"VB-CABLE installer exited with code $($vb.ExitCode)\" }}"
            ));
        }
    }

    let script_path = std::env::temp_dir().join("camspeak_driver_setup.ps1");
    std::fs::write(&script_path, script_lines.join("\r\n"))
        .map_err(|e| format!("failed to write temporary setup script: {e}"))?;

    if direct_elevated {
        let out = Command::new("powershell.exe")
            .args([
                "-NoProfile",
                "-ExecutionPolicy",
                "Bypass",
                "-File",
                &script_path.to_string_lossy(),
            ])
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .map_err(|e| format!("failed to execute setup script: {e}"))?;
        let _ = std::fs::remove_file(&script_path);
        if out.status.success() {
            Ok("CamSpeak virtual camera, virtual microphone cable, and firewall rules are installed."
                .to_string())
        } else {
            Err(format!(
                "Setup script failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            ))
        }
    } else {
        // Trigger a single clean UAC prompt via ShellExecuteW("runas").
        let verb = HSTRING::from("runas");
        let file = HSTRING::from("powershell.exe");
        let params = HSTRING::from(format!(
            "-NoProfile -ExecutionPolicy Bypass -WindowStyle Hidden -File \"{}\"",
            script_path.display()
        ));
        let hinst = unsafe {
            ShellExecuteW(
                None,
                PCWSTR(verb.as_ptr()),
                PCWSTR(file.as_ptr()),
                PCWSTR(params.as_ptr()),
                PCWSTR::null(),
                SW_HIDE,
            )
        };
        if (hinst.0 as isize) <= 32 {
            return Err(
                "Administrator elevation was cancelled or blocked by UAC. Accept the prompt to register CamSpeak drivers."
                    .to_string(),
            );
        }
        Ok("Driver installation launched with Administrator permission. CamSpeak will auto-detect devices within a few seconds."
            .to_string())
    }
}

pub fn run_driver_uninstall(direct_elevated: bool) -> Result<String, String> {
    let dll = locate_vcam_dll();
    let mut lines = vec![
        "Remove-NetFirewallRule -DisplayName 'CamSpeak Stream' -ErrorAction SilentlyContinue".to_string(),
        "Remove-NetFirewallRule -DisplayName 'CamSpeak Discovery' -ErrorAction SilentlyContinue".to_string(),
    ];
    if let Some(d) = dll {
        let clean = clean_win32_path(&d);
        lines.insert(
            0,
            format!("Start-Process -FilePath 'regsvr32.exe' -ArgumentList @('/u', '/s', '\"{clean}\"') -Wait"),
        );
    }

    let script_path = std::env::temp_dir().join("camspeak_driver_uninstall.ps1");
    std::fs::write(&script_path, lines.join("\r\n"))
        .map_err(|e| format!("failed to write uninstall script: {e}"))?;

    if direct_elevated {
        let out = Command::new("powershell.exe")
            .args([
                "-NoProfile",
                "-ExecutionPolicy",
                "Bypass",
                "-File",
                &script_path.to_string_lossy(),
            ])
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .map_err(|e| format!("failed to run uninstall script: {e}"))?;
        let _ = std::fs::remove_file(&script_path);
        if out.status.success() {
            Ok("CamSpeak virtual camera unregistered and firewall rules removed.".to_string())
        } else {
            Err(String::from_utf8_lossy(&out.stderr).trim().to_string())
        }
    } else {
        let verb = HSTRING::from("runas");
        let file = HSTRING::from("powershell.exe");
        let params = HSTRING::from(format!(
            "-NoProfile -ExecutionPolicy Bypass -WindowStyle Hidden -File \"{}\"",
            script_path.display()
        ));
        let hinst = unsafe {
            ShellExecuteW(
                None,
                PCWSTR(verb.as_ptr()),
                PCWSTR(file.as_ptr()),
                PCWSTR(params.as_ptr()),
                PCWSTR::null(),
                SW_HIDE,
            )
        };
        if (hinst.0 as isize) <= 32 {
            return Err("UAC prompt was cancelled.".to_string());
        }
        Ok("Driver uninstallation triggered.".to_string())
    }
}
