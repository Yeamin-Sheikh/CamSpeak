//! Secure HTTPS Cloudflare update checker and SHA-256 verified Windows installer downloader.
//!
//! Security guardrails:
//! - Only accepts `https://` manifest and download URLs.
//! - Caps downloaded installer size (150 MiB max) so a misconfigured server cannot fill disk.
//! - Computes SHA-256 while streaming to disk and deletes the file immediately if the digest
//!   does not match the manifest's published hash (`CS-UPD-902`).

use camspeak_core::error::{CamSpeakError, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::io::{Read, Write};
use std::path::PathBuf;
use std::time::Duration;
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
use windows_core::{HSTRING, PCWSTR};

const MAX_INSTALLER_BYTES: u64 = 150 * 1024 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReleaseArtifact {
    pub url: String,
    pub sha256: String,
    #[serde(default)]
    pub size_bytes: u64,
    #[serde(default)]
    pub filename: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UpdateManifest {
    pub version: String,
    #[serde(default)]
    pub released_at: String,
    #[serde(default)]
    pub notes: String,
    pub windows: Option<ReleaseArtifact>,
    pub android: Option<ReleaseArtifact>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UpdateCheckResult {
    pub current_version: String,
    pub latest_version: String,
    pub update_available: bool,
    pub notes: String,
    pub download_url: String,
    pub sha256: String,
    pub size_bytes: u64,
    pub checked_url: String,
}

pub fn current_version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

/// Compares dotted semantic versions (e.g. `"1.1.0"` > `"1.0.0"`).
pub fn is_newer_version(remote: &str, current: &str) -> bool {
    let parse = |s: &str| -> Vec<u64> {
        s.trim()
            .trim_start_matches('v')
            .split('.')
            .map(|p| {
                p.chars()
                    .take_while(|c| c.is_ascii_digit())
                    .collect::<String>()
                    .parse::<u64>()
                    .unwrap_or(0)
            })
            .collect()
    };
    let r = parse(remote);
    let c = parse(current);
    let len = r.len().max(c.len());
    for i in 0..len {
        let rv = *r.get(i).unwrap_or(&0);
        let cv = *c.get(i).unwrap_or(&0);
        if rv != cv {
            return rv > cv;
        }
    }
    false
}

fn validate_https_url(url: &str) -> Result<()> {
    if !url.starts_with("https://") {
        return Err(CamSpeakError::update_check_failed(
            "only HTTPS update URLs are allowed for security",
        ));
    }
    Ok(())
}

pub fn check_for_updates(manifest_url: &str) -> Result<UpdateCheckResult> {
    validate_https_url(manifest_url)?;

    let agent = ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(6))
        .timeout_read(Duration::from_secs(10))
        .user_agent(&format!("CamSpeak-PC/{}", current_version()))
        .build();

    let resp = agent
        .get(manifest_url)
        .call()
        .map_err(|e| CamSpeakError::update_check_failed(&format!("{e}")))?;

    let manifest: UpdateManifest = resp
        .into_json()
        .map_err(|e| CamSpeakError::update_check_failed(&format!("invalid manifest JSON: {e}")))?;

    let win = manifest.windows.ok_or_else(|| {
        CamSpeakError::update_check_failed("manifest did not include a Windows release entry")
    })?;
    validate_https_url(&win.url)?;

    let cur = current_version().to_string();
    let update_available = is_newer_version(&manifest.version, &cur);

    Ok(UpdateCheckResult {
        current_version: cur,
        latest_version: manifest.version,
        update_available,
        notes: manifest.notes,
        download_url: win.url,
        sha256: win.sha256,
        size_bytes: win.size_bytes,
        checked_url: manifest_url.to_string(),
    })
}

/// Deletes leftover `CamSpeak-Setup-*.exe` installer files from `%TEMP%` so repeated
/// updates never leave stale installers cluttering disk.
pub fn cleanup_stale_installers(keep_filename: Option<&str>) {
    let dir = std::env::temp_dir();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if name_str.starts_with("CamSpeak-Setup-")
            && name_str.ends_with(".exe")
            && keep_filename != Some(name_str.as_ref())
        {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// Downloads the Windows installer from Cloudflare, verifies its SHA-256 digest, and launches it.
pub fn download_and_launch_update(manifest_url: &str) -> Result<String> {
    let check = check_for_updates(manifest_url)?;
    validate_https_url(&check.download_url)?;

    // Clear any previous installer files in %TEMP% before saving the new one.
    cleanup_stale_installers(None);

    let expected_sha = check.sha256.trim().to_lowercase();
    if expected_sha.len() != 64 || !expected_sha.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(CamSpeakError::update_check_failed(
            "release manifest is missing a valid 64-character SHA-256 checksum",
        ));
    }

    let agent = ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(10))
        .timeout_read(Duration::from_secs(120))
        .user_agent(&format!("CamSpeak-PC/{}", current_version()))
        .build();

    let resp = agent
        .get(&check.download_url)
        .call()
        .map_err(|e| CamSpeakError::update_check_failed(&format!("download failed: {e}")))?;

    let safe_ver: String = check
        .latest_version
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '.' || *c == '-')
        .collect();
    let dest: PathBuf = std::env::temp_dir().join(format!("CamSpeak-Setup-{safe_ver}.exe"));
    let mut file = std::fs::File::create(&dest)
        .map_err(|e| CamSpeakError::update_check_failed(&format!("create temp installer failed: {e}")))?;

    let mut reader = resp.into_reader().take(MAX_INSTALLER_BYTES);
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    let mut written: u64 = 0;

    loop {
        let n = reader
            .read(&mut buf)
            .map_err(|e| CamSpeakError::update_check_failed(&format!("read stream failed: {e}")))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        file.write_all(&buf[..n])
            .map_err(|e| CamSpeakError::update_check_failed(&format!("write temp file failed: {e}")))?;
        written += n as u64;
    }
    drop(file);

    if written == 0 {
        let _ = std::fs::remove_file(&dest);
        return Err(CamSpeakError::update_check_failed("downloaded installer was empty"));
    }

    let actual_sha = hex::encode(hasher.finalize());
    if actual_sha != expected_sha {
        let _ = std::fs::remove_file(&dest);
        return Err(CamSpeakError::update_checksum_mismatch(&expected_sha, &actual_sha));
    }

    // Launch verified Inno Setup installer cleanly.
    let verb = HSTRING::from("open");
    let path_h = HSTRING::from(dest.to_string_lossy().as_ref());
    let hinst = unsafe {
        ShellExecuteW(
            None,
            PCWSTR(verb.as_ptr()),
            PCWSTR(path_h.as_ptr()),
            PCWSTR::null(),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        )
    };
    if (hinst.0 as isize) <= 32 {
        return Err(CamSpeakError::update_check_failed(
            "failed to launch downloaded installer",
        ));
    }

    Ok(format!(
        "Verified SHA-256 and launched CamSpeak v{} installer ({} KB).",
        check.latest_version,
        written / 1024
    ))
}

/// Opens the CamSpeak Cloudflare download portal in the user's default Windows browser so
/// desktop users can quickly grab the Android APK or installer directly from their PC.
pub fn open_download_page(manifest_url: &str) -> Result<String> {
    let page_url = if let Some(base) = manifest_url.trim().strip_suffix("/latest.json") {
        format!("{base}/")
    } else if manifest_url.trim().starts_with("https://") {
        manifest_url.trim().to_string()
    } else {
        "https://camspeak.sheikhtech.workers.dev/".to_string()
    };
    validate_https_url(&page_url)?;

    let verb = HSTRING::from("open");
    let url_h = HSTRING::from(page_url.as_str());
    let hinst = unsafe {
        ShellExecuteW(
            None,
            PCWSTR(verb.as_ptr()),
            PCWSTR(url_h.as_ptr()),
            PCWSTR::null(),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        )
    };
    if (hinst.0 as isize) <= 32 {
        return Err(CamSpeakError::update_check_failed(
            "failed to open download page in default browser",
        ));
    }

    Ok("Opened CamSpeak download page in browser.".to_string())
}
