//! CamSpeak PC — Encrypted Rust Phone Camera & Microphone Bridge for Windows 11.
//!
//! Uses `windows_subsystem = "windows"` in release builds so launching from Start Menu or Desktop
//! never flashes a black console window, while attaching to the parent terminal automatically when
//! invoked from PowerShell/CMD with CLI flags (`--headless`, `--status`, `--setup`, `--check-updates`).

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod adb;
mod audio_aec;
mod audio_out;
mod autostart;
mod decoder;
mod driver_setup;
mod qr;
mod server;
mod state;
mod tray;
mod ui_server;
mod updater;
mod vcam_host;
mod window;

use camspeak_core::config::AppConfig;
use camspeak_core::error::CamSpeakError;
use clap::Parser;
use std::path::PathBuf;
use tracing_subscriber::EnvFilter;

#[derive(Debug, Parser)]
#[command(
    name = "camspeak",
    version,
    about = "Turn your Android phone into a low-latency encrypted webcam and microphone for Windows 11."
)]
struct Cli {
    /// Run without opening the desktop window (CLI daemon mode with live console logs).
    #[arg(long)]
    headless: bool,

    /// Start silently minimized in the Windows System Tray (used by Start with Windows).
    #[arg(long)]
    minimized: bool,

    /// Install/register CamSpeak Virtual Camera COM DLL, bundled VB-CABLE virtual mic, and firewall rules.
    #[arg(long)]
    setup: bool,

    /// Assume this process is already running as Administrator (used by installer / agy-sudo).
    #[arg(long)]
    elevated: bool,

    /// Unregister CamSpeak Virtual Camera and remove Windows Firewall rules.
    #[arg(long)]
    uninstall_drivers: bool,

    /// Print current driver, ADB USB device, and LAN status as JSON and exit.
    #[arg(long)]
    status: bool,

    /// Query Cloudflare release manifest for available updates and print JSON.
    #[arg(long)]
    check_updates: bool,

    /// Override the encrypted TCP stream port (default from config.json, 47820).
    #[arg(long)]
    port: Option<u16>,

    /// Path to config.json (defaults to %APPDATA%\CamSpeak\config.json when installed).
    #[arg(long)]
    config: Option<PathBuf>,
}

/// Attaches to an existing parent console when run from PowerShell/CMD so CLI flags print normally.
fn attach_parent_console_if_present() {
    #[cfg(not(debug_assertions))]
    unsafe {
        use windows::Win32::System::Console::{ATTACH_PARENT_PROCESS, AttachConsole};
        let _ = AttachConsole(ATTACH_PARENT_PROCESS);
    }
}

/// Resolves a guaranteed-writable `config.json` path.
/// Uses `%APPDATA%\CamSpeak\config.json` when installed in read-only locations like `Program Files`.
fn resolve_config_path(override_path: Option<PathBuf>) -> PathBuf {
    if let Some(p) = override_path {
        return p;
    }
    if let Ok(appdata) = std::env::var("APPDATA") {
        let dir = PathBuf::from(appdata).join("CamSpeak");
        if std::fs::create_dir_all(&dir).is_ok() {
            return dir.join("config.json");
        }
    }
    PathBuf::from("config.json")
}

fn main() {
    attach_parent_console_if_present();

    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .with_target(false)
        .compact()
        .init();

    let cli = Cli::parse();
    let cfg_path = resolve_config_path(cli.config);
    let (mut cfg, cfg_err) = AppConfig::load_or_create(&cfg_path);
    if let Some(port) = cli.port {
        cfg.stream_port = port;
        cfg.sanitize();
        let _ = cfg.save(&cfg_path);
    }

    if cli.setup {
        match driver_setup::run_driver_install(cfg.stream_port, cli.elevated) {
            Ok(msg) => {
                println!("OK: {msg}");
                std::process::exit(0);
            }
            Err(err) => {
                eprintln!("ERROR: {err}");
                std::process::exit(1);
            }
        }
    }

    if cli.uninstall_drivers {
        match driver_setup::run_driver_uninstall(cli.elevated) {
            Ok(msg) => {
                println!("OK: {msg}");
                std::process::exit(0);
            }
            Err(err) => {
                eprintln!("ERROR: {err}");
                std::process::exit(1);
            }
        }
    }

    if cli.check_updates {
        match updater::check_for_updates(&cfg.update_url) {
            Ok(info) => {
                println!("{}", serde_json::to_string_pretty(&info).unwrap());
                std::process::exit(0);
            }
            Err(err) => {
                eprintln!("{err}");
                std::process::exit(1);
            }
        }
    }

    if cli.status {
        let drivers = driver_setup::probe_driver_status();
        let ips = qr::discover_lan_ipv4s();
        let out = serde_json::json!({
            "version": updater::current_version(),
            "windows_build": autostart::windows_build_number(),
            "config_path": cfg_path,
            "stream_port": cfg.stream_port,
            "ui_port": cfg.ui_port,
            "pairing_pin": cfg.pairing_pin,
            "update_url": cfg.update_url,
            "local_ips": ips,
            "adb_path": adb::find_adb_exe(),
            "vcam_dll": driver_setup::locate_vcam_dll(),
            "vbcable_installer": driver_setup::locate_vbcable_installer(),
            "drivers": drivers,
        });
        println!("{}", serde_json::to_string_pretty(&out).unwrap());
        return;
    }

    // Enforce single desktop instance: if already running in tray, wake the existing window and exit!
    let instance_guard = if !cli.headless {
        match autostart::InstanceGuard::acquire_or_wake_existing() {
            Some(g) => Some(g),
            None => {
                tracing::info!("CamSpeak is already running; signaled existing tray window to show.");
                return;
            }
        }
    } else {
        None
    };

    // Delete any leftover CamSpeak-Setup-*.exe files in %TEMP% shortly after launch
    // (short delay ensures an installer that just spawned this app has already exited).
    std::thread::spawn(|| {
        std::thread::sleep(std::time::Duration::from_secs(3));
        updater::cleanup_stale_installers(None);
    });

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("build tokio runtime");

    let state = state::AppState::new(cfg_path, cfg, cfg_err);
    let win_build = autostart::windows_build_number();
    if win_build < 22000 {
        state.push_error(CamSpeakError::unsupported_windows_version(win_build));
    }
    state.set_drivers(driver_setup::probe_driver_status());

    // Start core hardware/driver subsystems.
    let vcam = vcam_host::VcamHost::start(state.clone());
    let audio = audio_out::AudioOutEngine::start(state.clone());

    let ui_port = rt.block_on(async {
        server::spawn_discovery_responder(state.clone(), vcam.clone());
        server::spawn_stream_server(state.clone(), vcam.clone());
        adb::spawn_adb_monitor(state.clone());
        ui_server::start_ui_server(state.clone(), vcam.clone()).await
    });

    let bound_ui_port = match ui_port {
        Ok(p) => p,
        Err(e) => {
            eprintln!("Fatal UI server error: {e}");
            std::process::exit(1);
        }
    };

    if cli.headless {
        let ips = qr::discover_lan_ipv4s();
        let cfg = state.config.lock().clone();
        tracing::info!(
            "CamSpeak v{} running in headless CLI mode | Stream port: {} | PIN: {} | LAN IPs: {:?} | Local UI: http://127.0.0.1:{}",
            updater::current_version(),
            cfg.stream_port,
            cfg.pairing_pin,
            ips,
            bound_ui_port
        );
        rt.block_on(async {
            let _ = tokio::signal::ctrl_c().await;
            tracing::info!("Shutting down CamSpeak cleanly...");
        });
    } else {
        let wake_h = instance_guard
            .as_ref()
            .map(|g| g.wake_event)
            .unwrap_or_default();
        if let Err(err) = window::run_desktop_window(
            bound_ui_port,
            cli.minimized,
            wake_h,
            state.clone(),
            vcam.clone(),
            rt.handle().clone(),
        ) {
            tracing::error!("Desktop window failed ({err}). Continuing headless until Ctrl+C.");
            rt.block_on(async {
                let _ = tokio::signal::ctrl_c().await;
            });
        }
    }

    // Clean teardown: blank virtual camera to standby and release WASAPI + FrameServer handles.
    vcam.shutdown();
    audio.shutdown();
    state.speaker_loopback.shutdown();
    drop(instance_guard);
    drop(rt);
}
