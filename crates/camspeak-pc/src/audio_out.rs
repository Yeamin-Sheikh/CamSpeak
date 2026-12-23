//! Low-latency Windows WASAPI audio render engine driving the virtual microphone cable.
//!
//! How Windows virtual microphone routing works cleanly with Secure Boot enabled:
//! - Our self-contained setup installs the WHQL-signed VB-Audio Virtual Cable driver.
//! - Windows exposes `CABLE Input (VB-Audio Virtual Cable)` as a playback endpoint and
//!   `CABLE Output (VB-Audio Virtual Cable)` as a standard recording (microphone) endpoint.
//! - This engine streams 48 kHz audio from `AudioJitterBuffer` directly into `CABLE Input`
//!   using event-driven WASAPI shared mode, adapting cleanly to any Windows MixFormat
//!   (IEEE float32 or PCM16, any channel layout, any sample rate).
//! - Discord, Zoom, OBS, Chrome, and Teams capture `CABLE Output` as a rock-solid hardware mic.

use crate::audio_aec::AecProcessor;
use crate::state::AppState;
use camspeak_core::audio::DEFAULT_AUDIO_SAMPLE_RATE;
use camspeak_core::error::CamSpeakError;
use camspeak_core::stats::ConnectionState;
use std::ptr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use windows::Win32::Foundation::{CloseHandle, WAIT_OBJECT_0};
use windows::Win32::Media::Audio::{
    AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_EVENTCALLBACK, DEVICE_STATE_ACTIVE,
    IAudioClient, IAudioRenderClient, IMMDevice, IMMDeviceEnumerator, MMDeviceEnumerator,
    WAVE_FORMAT_PCM, WAVEFORMATEX, WAVEFORMATEXTENSIBLE, eCapture, eRender,
};
use windows::Win32::Media::KernelStreaming::KSDATAFORMAT_SUBTYPE_PCM;
use windows::Win32::System::Com::StructuredStorage::PropVariantClear;
use windows::Win32::System::Com::{
    CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
    CoUninitialize, STGM_READ,
};
use windows::Win32::System::Threading::{
    AvRevertMmThreadCharacteristics, AvSetMmThreadCharacteristicsW, CreateEventW,
    WaitForSingleObject,
};
use windows::Win32::UI::Shell::PropertiesSystem::PROPERTYKEY;
use windows_core::{GUID, HSTRING, PCWSTR};

const WAVE_FORMAT_IEEE_FLOAT: u32 = 0x0003;
const WAVE_FORMAT_EXTENSIBLE: u32 = 0xFFFE;
/// `KSDATAFORMAT_SUBTYPE_IEEE_FLOAT`: `{00000003-0000-0010-8000-00AA00389B71}`
const KSDATAFORMAT_SUBTYPE_IEEE_FLOAT: GUID =
    GUID::from_u128(0x00000003_0000_0010_8000_00AA00389B71);

/// `PKEY_Device_FriendlyName`: `{A45C254E-DF1C-4EFD-8020-67D146A850E0}`, pid 14.
const PKEY_DEVICE_FRIENDLY_NAME: PROPERTYKEY = PROPERTYKEY {
    fmtid: GUID::from_u128(0xA45C254E_DF1C_4EFD_8020_67D146A850E0),
    pid: 14,
};

#[derive(Debug, Clone)]
pub struct AudioEndpointInfo {
    pub name: String,
    pub is_virtual_cable: bool,
}

pub fn enumerate_endpoints(capture: bool) -> Vec<AudioEndpointInfo> {
    let mut list = Vec::new();
    unsafe {
        let enumerator: IMMDeviceEnumerator =
            match CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) {
                Ok(e) => e,
                Err(_) => return list,
            };
        let flow = if capture { eCapture } else { eRender };
        let coll = match enumerator.EnumAudioEndpoints(flow, DEVICE_STATE_ACTIVE) {
            Ok(c) => c,
            Err(_) => return list,
        };
        let count = coll.GetCount().unwrap_or(0);
        for i in 0..count {
            if let Ok(dev) = coll.Item(i) {
                let name = read_device_friendly_name(&dev).unwrap_or_else(|| "Audio Device".into());
                let lower = name.to_lowercase();
                let is_virtual_cable = lower.contains("cable input")
                    || lower.contains("cable output")
                    || lower.contains("vb-audio")
                    || lower.contains("camspeak");
                list.push(AudioEndpointInfo {
                    name,
                    is_virtual_cable,
                });
            }
        }
    }
    list
}

unsafe fn read_device_friendly_name(dev: &IMMDevice) -> Option<String> {
    let store = dev.OpenPropertyStore(STGM_READ).ok()?;
    let mut val = store.GetValue(&PKEY_DEVICE_FRIENDLY_NAME).ok()?;
    let s = val.to_string();
    let _ = PropVariantClear(&mut val);
    if s.is_empty() { None } else { Some(s) }
}

/// Checks if a virtual microphone cable (`CABLE Input` + `CABLE Output`) is currently installed.
///
/// Runs COM endpoint enumeration on a short-lived worker thread so it never initializes
/// `COINIT_MULTITHREADED` on the main GUI thread (which requires STA `OleInitialize` for WebView2/tao).
pub fn detect_virtual_mic_driver() -> (bool, String, String, Vec<String>) {
    std::thread::Builder::new()
        .name("camspeak-audio-probe".into())
        .spawn(|| {
            let com_ok = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).is_ok() };
            let renders = enumerate_endpoints(false);
            let captures = enumerate_endpoints(true);
            if com_ok {
                unsafe {
                    CoUninitialize();
                }
            }

            let playback_names: Vec<String> = renders.iter().map(|e| e.name.clone()).collect();
            let cable_in = renders
                .iter()
                .find(|e| e.is_virtual_cable)
                .map(|e| e.name.clone())
                .unwrap_or_default();
            let cable_out = captures
                .iter()
                .find(|e| e.is_virtual_cable)
                .map(|e| e.name.clone())
                .unwrap_or_default();

            let installed = !cable_in.is_empty() && !cable_out.is_empty();
            (installed, cable_in, cable_out, playback_names)
        })
        .ok()
        .and_then(|h| h.join().ok())
        .unwrap_or_else(|| (false, String::new(), String::new(), Vec::new()))
}

pub struct AudioOutEngine {
    stop: Arc<AtomicBool>,
}

impl AudioOutEngine {
    pub fn start(state: Arc<AppState>) -> Arc<Self> {
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = stop.clone();
        let mut reload_rx = state.audio_reload_tx.subscribe();

        std::thread::Builder::new()
            .name("camspeak-wasapi-out".into())
            .spawn(move || {
                unsafe {
                    let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
                }

                // Elevate thread scheduling priority via MMCSS ("Pro Audio") for glitch-free audio.
                let mut task_idx = 0u32;
                let mmcss_handle = unsafe {
                    let name = HSTRING::from("Pro Audio");
                    AvSetMmThreadCharacteristicsW(PCWSTR(name.as_ptr()), &mut task_idx).ok()
                };

                while !stop_bg.load(Ordering::Relaxed) {
                    let (installed, cable_in, cable_out, all_renders) = detect_virtual_mic_driver();
                    *state.audio_outputs.lock() = all_renders;

                    let preferred = state.config.lock().preferred_audio_output.clone();
                    let target_name = if let Some(pref) = preferred.filter(|p| !p.is_empty()) {
                        Some(pref)
                    } else if !cable_in.is_empty() {
                        Some(cable_in.clone())
                    } else {
                        None
                    };

                    {
                        let mut drv = state.telemetry.lock().drivers.clone();
                        drv.vmic_installed = installed;
                        drv.vmic_playback_name = target_name.clone().unwrap_or_default();
                        drv.vmic_recording_name = cable_out.clone();
                        if installed {
                            drv.vmic_detail = format!(
                                "Ready. Select '{}' as your microphone in Discord, Zoom, OBS, or Chrome.",
                                cable_out
                            );
                        } else if let Some(ref custom) = target_name {
                            drv.vmic_detail = format!(
                                "Virtual cable not installed; monitoring on '{}'. Install Virtual Drivers for a system mic.",
                                custom
                            );
                        } else {
                            drv.vmic_detail =
                                "Virtual microphone cable not installed yet. Click 'Install Virtual Drivers' in Setup."
                                    .to_string();
                        }
                        state.set_drivers(drv);
                    }

                    let Some(target) = target_name else {
                        // Wait cleanly until user installs virtual driver or picks a device.
                        for _ in 0..15 {
                            if stop_bg.load(Ordering::Relaxed) || reload_rx.try_recv().is_ok() {
                                break;
                            }
                            std::thread::sleep(Duration::from_millis(200));
                        }
                        continue;
                    };

                    match run_wasapi_render_loop(&state, &target, &stop_bg, &mut reload_rx) {
                        Ok(()) => {}
                        Err(msg) => {
                            {
                                let mut drv = state.telemetry.lock().drivers.clone();
                                drv.vmic_active = false;
                                state.set_drivers(drv);
                            }
                            state.push_error(CamSpeakError::audio_stream_error(&msg));
                            for _ in 0..10 {
                                if stop_bg.load(Ordering::Relaxed) || reload_rx.try_recv().is_ok() {
                                    break;
                                }
                                std::thread::sleep(Duration::from_millis(200));
                            }
                        }
                    }
                }

                if let Some(h) = mmcss_handle {
                    unsafe {
                        let _ = AvRevertMmThreadCharacteristics(h);
                    }
                }
                unsafe {
                    CoUninitialize();
                }
            })
            .expect("spawn wasapi audio thread");

        Arc::new(Self { stop })
    }

    pub fn shutdown(&self) {
        self.stop.store(true, Ordering::Release);
    }
}

fn find_render_device_by_name(target_name: &str) -> Result<IMMDevice, String> {
    unsafe {
        let enumerator: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
                .map_err(|e| format!("CoCreateInstance(MMDeviceEnumerator) failed: {e}"))?;
        let coll = enumerator
            .EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE)
            .map_err(|e| format!("EnumAudioEndpoints failed: {e}"))?;
        let count = coll.GetCount().unwrap_or(0);
        let needle = target_name.to_lowercase();
        for i in 0..count {
            if let Ok(dev) = coll.Item(i) {
                if let Some(name) = read_device_friendly_name(&dev) {
                    if name == target_name || name.to_lowercase().contains(&needle) {
                        return Ok(dev);
                    }
                }
            }
        }
        Err(format!("Audio playback endpoint '{target_name}' was not found"))
    }
}

fn run_wasapi_render_loop(
    state: &Arc<AppState>,
    target_name: &str,
    stop: &AtomicBool,
    reload_rx: &mut tokio::sync::broadcast::Receiver<()>,
) -> Result<(), String> {
    unsafe {
        let dev = find_render_device_by_name(target_name)?;
        let client: IAudioClient = dev
            .Activate(CLSCTX_ALL, None)
            .map_err(|e| format!("IMMDevice::Activate(IAudioClient) failed: {e}"))?;

        let mix_ptr = client
            .GetMixFormat()
            .map_err(|e| format!("GetMixFormat failed: {e}"))?;
        if mix_ptr.is_null() {
            return Err("GetMixFormat returned null".to_string());
        }

        let mix: WAVEFORMATEX = ptr::read_unaligned(mix_ptr);
        let channels = mix.nChannels.max(1) as usize;
        let sample_rate = mix.nSamplesPerSec.max(8000);
        let bits_per_sample = mix.wBitsPerSample;

        let is_float = if mix.wFormatTag as u32 == WAVE_FORMAT_IEEE_FLOAT {
            true
        } else if mix.wFormatTag as u32 == WAVE_FORMAT_EXTENSIBLE {
            let ext: WAVEFORMATEXTENSIBLE = ptr::read_unaligned(mix_ptr as *const WAVEFORMATEXTENSIBLE);
            let sub = ptr::read_unaligned(ptr::addr_of!(ext.SubFormat));
            sub == KSDATAFORMAT_SUBTYPE_IEEE_FLOAT
        } else if mix.wFormatTag as u32 == WAVE_FORMAT_PCM {
            false
        } else {
            let ext: WAVEFORMATEXTENSIBLE = ptr::read_unaligned(mix_ptr as *const WAVEFORMATEXTENSIBLE);
            let sub = ptr::read_unaligned(ptr::addr_of!(ext.SubFormat));
            sub != KSDATAFORMAT_SUBTYPE_PCM && bits_per_sample == 32
        };

        // 10 ms shared-mode buffer (100_000 in 100ns units) matching WebRTC AEC3's 10 ms frame quantum.
        let init_res = client.Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
            100_000,
            0,
            mix_ptr,
            None,
        );
        CoTaskMemFree(Some(mix_ptr as *const _));
        init_res.map_err(|e| format!("IAudioClient::Initialize failed: {e}"))?;

        let event = CreateEventW(None, false, false, PCWSTR::null())
            .map_err(|e| format!("CreateEventW failed: {e}"))?;
        if let Err(e) = client.SetEventHandle(event) {
            let _ = CloseHandle(event);
            return Err(format!("SetEventHandle failed: {e}"));
        }

        let buf_frames = client
            .GetBufferSize()
            .map_err(|e| format!("GetBufferSize failed: {e}"))?;
        let render: IAudioRenderClient = client
            .GetService()
            .map_err(|e| format!("GetService(IAudioRenderClient) failed: {e}"))?;

        client
            .Start()
            .map_err(|e| format!("IAudioClient::Start failed: {e}"))?;

        tracing::info!(
            "WASAPI audio engine active on '{}' ({} Hz, {} ch, {} {})",
            target_name,
            sample_rate,
            channels,
            bits_per_sample,
            if is_float { "float" } else { "pcm" }
        );
        {
            let mut drv = state.telemetry.lock().drivers.clone();
            drv.vmic_active = true;
            state.set_drivers(drv);
        }

        let mut mono_48k = Vec::with_capacity(2048);
        let mut aec = AecProcessor::new();
        let mut aec_was_active = false;
        let mut loop_err: Option<String> = None;

        while !stop.load(Ordering::Relaxed) {
            if reload_rx.try_recv().is_ok() {
                break;
            }

            let wait = WaitForSingleObject(event, 100);
            if wait != WAIT_OBJECT_0 {
                continue;
            }

            let padding = match client.GetCurrentPadding() {
                Ok(p) => p,
                Err(e) => {
                    loop_err = Some(format!("GetCurrentPadding failed: {e}"));
                    break;
                }
            };
            let frames_avail = buf_frames.saturating_sub(padding) as usize;
            if frames_avail == 0 {
                continue;
            }

            // Pull proportional 48 kHz mono frames from jitter buffer and resample if mix rate != 48 kHz.
            let src_needed = if sample_rate == DEFAULT_AUDIO_SAMPLE_RATE {
                frames_avail
            } else {
                (((frames_avail as u64) * (DEFAULT_AUDIO_SAMPLE_RATE as u64))
                    / (sample_rate as u64))
                    .max(1) as usize
            };
            mono_48k.resize(src_needed, 0.0);
            state.audio_buf.pull_mono_f32(&mut mono_48k);

            // Run WebRTC AEC3 + Noise Suppression only while streaming, unmuted, and AEC is enabled
            // so idle CPU overhead stays at 0.0%.
            let is_streaming = state.telemetry.lock().state == ConnectionState::Streaming;
            let run_aec = is_streaming
                && !state.audio_buf.is_muted()
                && state.speaker_loopback.is_enabled();
            if run_aec {
                aec.process_in_place(&mut mono_48k, &state.speaker_loopback);
                aec_was_active = true;
            } else if aec_was_active {
                aec.reset_fifos();
                aec_was_active = false;
            }
            // Apply user gain, soft limiter, noise gate, and VU meter AFTER AEC3 so nonlinear
            // distortion or gating never interferes with speaker echo cancellation.
            state.audio_buf.apply_post_processing(&mut mono_48k);

            let dst_ptr = match render.GetBuffer(frames_avail as u32) {
                Ok(p) => p,
                Err(e) => {
                    loop_err = Some(format!("IAudioRenderClient::GetBuffer failed: {e}"));
                    break;
                }
            };

            if is_float && bits_per_sample == 32 {
                let out_slice =
                    std::slice::from_raw_parts_mut(dst_ptr as *mut f32, frames_avail * channels);
                for f in 0..frames_avail {
                    let s = sample_at_rate(&mono_48k, f, frames_avail);
                    let base = f * channels;
                    for c in 0..channels {
                        out_slice[base + c] = s;
                    }
                }
            } else if bits_per_sample == 16 {
                let out_slice =
                    std::slice::from_raw_parts_mut(dst_ptr as *mut i16, frames_avail * channels);
                for f in 0..frames_avail {
                    let s = (sample_at_rate(&mono_48k, f, frames_avail) * 32767.0)
                        .clamp(-32768.0, 32767.0) as i16;
                    let base = f * channels;
                    for c in 0..channels {
                        out_slice[base + c] = s;
                    }
                }
            } else {
                // Zero-fill unknown exotic formats cleanly rather than writing garbage noise.
                let bytes_per_frame = (bits_per_sample as usize / 8) * channels;
                ptr::write_bytes(dst_ptr, 0, frames_avail * bytes_per_frame);
            }

            if let Err(e) = render.ReleaseBuffer(frames_avail as u32, 0) {
                loop_err = Some(format!("ReleaseBuffer failed: {e}"));
                break;
            }
        }

        let _ = client.Stop();
        let _ = CloseHandle(event);

        if let Some(err) = loop_err {
            Err(err)
        } else {
            Ok(())
        }
    }
}

#[inline]
fn sample_at_rate(src: &[f32], dst_idx: usize, dst_len: usize) -> f32 {
    if src.is_empty() {
        return 0.0;
    }
    if src.len() == dst_len {
        return src[dst_idx];
    }
    let pos = (dst_idx as f64) * ((src.len() - 1) as f64) / (dst_len.max(1) as f64);
    let idx = (pos as usize).min(src.len() - 1);
    let next = (idx + 1).min(src.len() - 1);
    let frac = (pos - idx as f64) as f32;
    src[idx] * (1.0 - frac) + src[next] * frac
}
