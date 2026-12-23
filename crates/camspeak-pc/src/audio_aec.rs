//! PC-side Acoustic Echo Cancellation (AEC3) and Noise Suppression driven by Windows WASAPI Loopback.
//!
//! Why this implementation reliably eliminates speaker feedback loops with an external phone mic:
//! 1. Silent WASAPI render keepalive: Windows shared-mode `AUDCLNT_STREAMFLAGS_LOOPBACK` pauses
//!    packet delivery during silent gaps, which chops the AEC reference timeline and prevents
//!    adaptive filter convergence. Keeping a zero-amplitude silent `IAudioRenderClient` running
//!    on the same speaker endpoint (Microsoft's official loopback pattern) guarantees an unbroken,
//!    hardware-clocked 10 ms reference stream.
//! 2. Automatic active-speaker tracking (`IAudioMeterInformation`): Meetings often play on
//!    `eCommunications` or a secondary desktop/monitor speaker rather than `eConsole`. We prefer
//!    any actively-playing physical speaker, then `eCommunications`, then `eConsole`, and rebind
//!    automatically if the user switches speakers or headphones mid-call.
//! 3. External phone-mic AEC3 tuning (`EchoCanceller3Config`): Enables `has_clock_drift = true`
//!    for independent phone/PC oscillators, extends delay search (`num_filters = 8`, ~900 ms) for
//!    Wi-Fi + Bluetooth speaker latency, lengthens the adaptive echo tail to 96 ms for desk/room
//!    reverb, and activates anti-howling suppression to kill repeating echo loops immediately.

use camspeak_core::audio::DEFAULT_AUDIO_SAMPLE_RATE;
use parking_lot::Mutex;
use sonora::config::{
    EchoCanceller, EchoCanceller3Config, HighPassFilter, NoiseSuppression, NoiseSuppressionLevel,
    TransparentModeType,
};
use sonora::{AudioProcessing, Config, StreamConfig};
use std::collections::VecDeque;
use std::ptr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use windows::Win32::Media::Audio::Endpoints::IAudioMeterInformation;
use windows::Win32::Media::Audio::{
    AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_LOOPBACK,
    DEVICE_STATE_ACTIVE, IAudioCaptureClient, IAudioClient, IAudioRenderClient, IMMDevice,
    IMMDeviceEnumerator, MMDeviceEnumerator, WAVE_FORMAT_PCM, WAVEFORMATEX, WAVEFORMATEXTENSIBLE,
    eCommunications, eConsole, eRender,
};
use windows::Win32::Media::KernelStreaming::KSDATAFORMAT_SUBTYPE_PCM;
use windows::Win32::System::Com::StructuredStorage::PropVariantClear;
use windows::Win32::System::Com::{
    CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
    CoUninitialize, STGM_READ,
};
use windows::Win32::UI::Shell::PropertiesSystem::PROPERTYKEY;
use windows_core::GUID;

const WAVE_FORMAT_IEEE_FLOAT: u32 = 0x0003;
const WAVE_FORMAT_EXTENSIBLE: u32 = 0xFFFE;
const KSDATAFORMAT_SUBTYPE_IEEE_FLOAT: GUID =
    GUID::from_u128(0x00000003_0000_0010_8000_00AA00389B71);
const PKEY_DEVICE_FRIENDLY_NAME: PROPERTYKEY = PROPERTYKEY {
    fmtid: GUID::from_u128(0xA45C254E_DF1C_4EFD_8020_67D146A850E0),
    pid: 14,
};

/// 10 ms frame at 48 kHz mono (exact frame quantum required by WebRTC AEC3 / sonora).
pub const AEC_FRAME_SAMPLES: usize = 480;
/// Pre-fill 20 ms of continuous loopback audio before popping so WASAPI render ticks never
/// inject mid-word zero-padding gaps into AEC3's render delay buffer.
const TARGET_RENDER_PREFILL_SAMPLES: usize = AEC_FRAME_SAMPLES * 2;
/// High-water cap (80 ms) before trimming smoothly back to 30 ms to absorb long-run clock drift.
const MAX_RENDER_RING_SAMPLES: usize = AEC_FRAME_SAMPLES * 8;
const TRIM_TARGET_SAMPLES: usize = AEC_FRAME_SAMPLES * 3;

fn is_virtual_cable_name(name: &str) -> bool {
    let lower = name.to_lowercase();
    lower.contains("cable input")
        || lower.contains("cable output")
        || lower.contains("vb-audio")
        || lower.contains("camspeak")
}

unsafe fn read_device_friendly_name(dev: &IMMDevice) -> Option<String> {
    let store = dev.OpenPropertyStore(STGM_READ).ok()?;
    let mut val = store.GetValue(&PKEY_DEVICE_FRIENDLY_NAME).ok()?;
    let s = val.to_string();
    let _ = PropVariantClear(&mut val);
    if s.is_empty() { None } else { Some(s) }
}

unsafe fn read_device_id(dev: &IMMDevice) -> Option<String> {
    let pw = dev.GetId().ok()?;
    let s = pw.to_string().ok();
    CoTaskMemFree(Some(pw.0 as *const _));
    s
}

unsafe fn read_endpoint_peak(dev: &IMMDevice) -> f32 {
    let meter: Result<IAudioMeterInformation, _> = dev.Activate(CLSCTX_ALL, None);
    match meter {
        Ok(m) => m.GetPeakValue().unwrap_or(0.0),
        Err(_) => 0.0,
    }
}

/// Scans all active physical Windows playback endpoints (skipping VB-CABLE) and returns the
/// loudest currently audible speaker if any exceeds `min_peak` (e.g. meeting playing on an HDMI
/// monitor or secondary speaker instead of `eConsole`).
unsafe fn find_loudest_active_speaker(min_peak: f32) -> Option<(IMMDevice, String, String, f32)> {
    let enumerator: IMMDeviceEnumerator =
        CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).ok()?;
    let coll = enumerator
        .EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE)
        .ok()?;
    let count = coll.GetCount().unwrap_or(0);
    let mut best: Option<(IMMDevice, String, String, f32)> = None;
    for i in 0..count {
        if let Ok(dev) = coll.Item(i) {
            let name = read_device_friendly_name(&dev).unwrap_or_default();
            if name.is_empty() || is_virtual_cable_name(&name) {
                continue;
            }
            let peak = read_endpoint_peak(&dev);
            if peak >= min_peak {
                let replace = best.as_ref().map(|b| peak > b.3).unwrap_or(true);
                if replace {
                    let id = read_device_id(&dev).unwrap_or_else(|| name.clone());
                    best = Some((dev, id, name, peak));
                }
            }
        }
    }
    best
}

/// Resolves the best physical Windows speaker/headset playback endpoint for AEC loopback reference:
/// 1. Any non-virtual playback endpoint currently playing audible audio (`peak >= 0.004`).
/// 2. Default Communications playback endpoint (`eCommunications`, used by Meet/Zoom/Teams/Discord).
/// 3. Default Console playback endpoint (`eConsole`).
/// 4. First active non-virtual playback endpoint.
unsafe fn pick_speaker_reference_device() -> Result<(IMMDevice, String, String), String> {
    if let Some((dev, id, name, _)) = find_loudest_active_speaker(0.004) {
        return Ok((dev, id, name));
    }

    let enumerator: IMMDeviceEnumerator =
        CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
            .map_err(|e| format!("CoCreateInstance(MMDeviceEnumerator) failed: {e}"))?;

    for role in [eCommunications, eConsole] {
        if let Ok(dev) = enumerator.GetDefaultAudioEndpoint(eRender, role) {
            let name = read_device_friendly_name(&dev).unwrap_or_else(|| "Default Speakers".into());
            if !is_virtual_cable_name(&name) {
                let id = read_device_id(&dev).unwrap_or_else(|| name.clone());
                return Ok((dev, id, name));
            }
        }
    }

    let coll = enumerator
        .EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE)
        .map_err(|e| format!("EnumAudioEndpoints failed: {e}"))?;
    let count = coll.GetCount().unwrap_or(0);
    for i in 0..count {
        if let Ok(dev) = coll.Item(i) {
            let name = read_device_friendly_name(&dev).unwrap_or_default();
            if !name.is_empty() && !is_virtual_cable_name(&name) {
                let id = read_device_id(&dev).unwrap_or_else(|| name.clone());
                return Ok((dev, id, name));
            }
        }
    }

    Err("No physical speaker or headset playback endpoint found for AEC reference".to_string())
}

/// Starts a silent shared-mode `IAudioRenderClient` keepalive on `dev` so Windows WASAPI loopback
/// continues emitting steady 10 ms packets even during pauses between words.
unsafe fn start_silent_keepalive_render(dev: &IMMDevice) -> Option<IAudioClient> {
    let client: IAudioClient = dev.Activate(CLSCTX_ALL, None).ok()?;
    let mix_ptr = client.GetMixFormat().ok()?;
    if mix_ptr.is_null() {
        return None;
    }
    let init = client.Initialize(AUDCLNT_SHAREMODE_SHARED, 0, 200_000, 0, mix_ptr, None);
    CoTaskMemFree(Some(mix_ptr as *const _));
    if init.is_err() {
        return None;
    }
    let buf_frames = client.GetBufferSize().ok()?;
    let render: IAudioRenderClient = client.GetService().ok()?;
    if let Ok(_ptr) = render.GetBuffer(buf_frames) {
        let _ = render.ReleaseBuffer(buf_frames, AUDCLNT_BUFFERFLAGS_SILENT.0 as u32);
    }
    if client.Start().is_err() {
        return None;
    }
    Some(client)
}

/// Lightweight background WASAPI Loopback capturer supplying unbroken 48 kHz mono far-end speaker
/// audio to the real-time AEC3 processor.
pub struct SpeakerLoopback {
    stop: Arc<AtomicBool>,
    enabled: Arc<AtomicBool>,
    streaming: Arc<AtomicBool>,
    loopback_ready: Arc<AtomicBool>,
    speaker_audible: Arc<AtomicBool>,
    render_primed: Arc<AtomicBool>,
    device_name: Arc<Mutex<String>>,
    render_ring: Arc<Mutex<VecDeque<f32>>>,
}

impl SpeakerLoopback {
    pub fn start(initial_enabled: bool) -> Arc<Self> {
        let stop = Arc::new(AtomicBool::new(false));
        let enabled = Arc::new(AtomicBool::new(initial_enabled));
        let streaming = Arc::new(AtomicBool::new(false));
        let loopback_ready = Arc::new(AtomicBool::new(false));
        let speaker_audible = Arc::new(AtomicBool::new(false));
        let render_primed = Arc::new(AtomicBool::new(false));
        let device_name = Arc::new(Mutex::new(String::new()));
        let render_ring = Arc::new(Mutex::new(VecDeque::with_capacity(
            MAX_RENDER_RING_SAMPLES * 2,
        )));

        let me = Arc::new(Self {
            stop: stop.clone(),
            enabled: enabled.clone(),
            streaming: streaming.clone(),
            loopback_ready: loopback_ready.clone(),
            speaker_audible: speaker_audible.clone(),
            render_primed: render_primed.clone(),
            device_name: device_name.clone(),
            render_ring: render_ring.clone(),
        });

        std::thread::Builder::new()
            .name("camspeak-wasapi-loopback".into())
            .spawn(move || {
                unsafe {
                    let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
                }

                while !stop.load(Ordering::Acquire) {
                    // Stay completely idle (0% CPU, zero WASAPI handles) when AEC is disabled
                    // or no phone stream is connected.
                    if !enabled.load(Ordering::Acquire) || !streaming.load(Ordering::Acquire) {
                        loopback_ready.store(false, Ordering::Release);
                        speaker_audible.store(false, Ordering::Release);
                        render_primed.store(false, Ordering::Release);
                        render_ring.lock().clear();
                        std::thread::sleep(Duration::from_millis(100));
                        continue;
                    }

                    let res = unsafe {
                        run_loopback_session(
                            &stop,
                            &enabled,
                            &streaming,
                            &loopback_ready,
                            &speaker_audible,
                            &render_primed,
                            &device_name,
                            &render_ring,
                        )
                    };
                    loopback_ready.store(false, Ordering::Release);
                    speaker_audible.store(false, Ordering::Release);
                    render_primed.store(false, Ordering::Release);
                    if let Err(msg) = res {
                        tracing::debug!("WASAPI speaker loopback standby: {msg}");
                        for _ in 0..8 {
                            if stop.load(Ordering::Acquire)
                                || !enabled.load(Ordering::Acquire)
                                || !streaming.load(Ordering::Acquire)
                            {
                                break;
                            }
                            std::thread::sleep(Duration::from_millis(120));
                        }
                    }
                }

                unsafe {
                    CoUninitialize();
                }
            })
            .expect("spawn wasapi loopback thread");

        me
    }

    pub fn set_enabled(&self, on: bool) {
        self.enabled.store(on, Ordering::Release);
        if !on {
            self.render_ring.lock().clear();
            self.speaker_audible.store(false, Ordering::Release);
            self.render_primed.store(false, Ordering::Release);
        }
    }

    pub fn set_streaming(&self, active: bool) {
        self.streaming.store(active, Ordering::Release);
        if !active {
            self.render_ring.lock().clear();
            self.speaker_audible.store(false, Ordering::Release);
            self.render_primed.store(false, Ordering::Release);
        }
    }

    pub fn is_enabled(&self) -> bool {
        self.enabled.load(Ordering::Acquire)
    }

    pub fn is_ready(&self) -> bool {
        self.enabled.load(Ordering::Acquire) && self.loopback_ready.load(Ordering::Acquire)
    }

    pub fn is_speaker_audible(&self) -> bool {
        self.is_ready() && self.speaker_audible.load(Ordering::Acquire)
    }

    pub fn device_name(&self) -> String {
        self.device_name.lock().clone()
    }

    /// Pulls one unbroken 10 ms (480-sample) 48 kHz mono far-end reference block for AEC3.
    /// Waits for `TARGET_RENDER_PREFILL_SAMPLES` after startup/rebind so we never feed chopped
    /// mid-speech zero-padding gaps into the adaptive filter.
    pub fn pull_render_frame(&self, out: &mut [f32; AEC_FRAME_SAMPLES]) {
        let mut q = self.render_ring.lock();
        if !self.render_primed.load(Ordering::Acquire) {
            if q.len() >= TARGET_RENDER_PREFILL_SAMPLES {
                self.render_primed.store(true, Ordering::Release);
            } else {
                out.fill(0.0);
                return;
            }
        }
        if q.len() < AEC_FRAME_SAMPLES {
            // Brief underrun (e.g. during device rebind): hold silence and re-prime cleanly.
            self.render_primed.store(false, Ordering::Release);
            out.fill(0.0);
            return;
        }
        for slot in out.iter_mut() {
            *slot = q.pop_front().unwrap_or(0.0);
        }
    }

    pub fn shutdown(&self) {
        self.stop.store(true, Ordering::Release);
    }
}

#[allow(clippy::too_many_arguments)]
unsafe fn run_loopback_session(
    stop: &AtomicBool,
    enabled: &AtomicBool,
    streaming: &AtomicBool,
    loopback_ready: &AtomicBool,
    speaker_audible: &AtomicBool,
    render_primed: &AtomicBool,
    device_name_out: &Mutex<String>,
    render_ring: &Mutex<VecDeque<f32>>,
) -> Result<(), String> {
    let (dev, active_id, active_name) = pick_speaker_reference_device()?;
    let client: IAudioClient = dev
        .Activate(CLSCTX_ALL, None)
        .map_err(|e| format!("Activate loopback IAudioClient failed: {e}"))?;

    let mix_ptr = client
        .GetMixFormat()
        .map_err(|e| format!("Loopback GetMixFormat failed: {e}"))?;
    if mix_ptr.is_null() {
        return Err("Loopback GetMixFormat returned null".to_string());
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

    // Start silent keepalive render on the same speaker endpoint BEFORE loopback capture starts
    // so Windows delivers continuous hardware-clocked 10 ms packets with zero silence gaps.
    let keepalive = start_silent_keepalive_render(&dev);

    // 100 ms shared-mode loopback buffer; polled every 5 ms so packets never bunch up.
    let init_res = client.Initialize(
        AUDCLNT_SHAREMODE_SHARED,
        AUDCLNT_STREAMFLAGS_LOOPBACK,
        1_000_000,
        0,
        mix_ptr,
        None,
    );
    CoTaskMemFree(Some(mix_ptr as *const _));
    if let Err(e) = init_res {
        if let Some(ref ka) = keepalive {
            let _ = ka.Stop();
        }
        return Err(format!("Loopback IAudioClient::Initialize failed: {e}"));
    }

    let capture: IAudioCaptureClient = match client.GetService() {
        Ok(c) => c,
        Err(e) => {
            if let Some(ref ka) = keepalive {
                let _ = ka.Stop();
            }
            return Err(format!("GetService(IAudioCaptureClient) failed: {e}"));
        }
    };
    if let Err(e) = client.Start() {
        if let Some(ref ka) = keepalive {
            let _ = ka.Stop();
        }
        return Err(format!("Loopback IAudioClient::Start failed: {e}"));
    }

    render_ring.lock().clear();
    render_primed.store(false, Ordering::Release);
    *device_name_out.lock() = active_name.clone();
    loopback_ready.store(true, Ordering::Release);
    tracing::info!(
        "AEC3 speaker loopback active on '{}' ({} Hz, {} ch, {} {}, keepalive={})",
        active_name,
        sample_rate,
        channels,
        bits_per_sample,
        if is_float { "float" } else { "pcm" },
        keepalive.is_some()
    );

    let mut mono_raw = Vec::with_capacity(2048);
    let mut mono_48k = Vec::with_capacity(2048);
    let mut last_audible = Instant::now() - Duration::from_secs(5);
    let mut last_device_check = Instant::now();
    let mut loop_err: Option<String> = None;

    while !stop.load(Ordering::Acquire)
        && enabled.load(Ordering::Acquire)
        && streaming.load(Ordering::Acquire)
    {
        // Every 600 ms, check whether another physical speaker/headset is actively playing audio
        // while our current endpoint is silent (e.g. Meet playing on HDMI monitor or Bluetooth
        // headset instead of default console speakers), or if default communications changed.
        if last_device_check.elapsed() >= Duration::from_millis(600) {
            last_device_check = Instant::now();
            let currently_quiet = last_audible.elapsed() >= Duration::from_millis(450);
            if currently_quiet {
                if let Some((_, loud_id, loud_name, _)) = find_loudest_active_speaker(0.006) {
                    if loud_id != active_id {
                        tracing::info!(
                            "Active audio detected on '{}'; switching AEC3 speaker reference.",
                            loud_name
                        );
                        break;
                    }
                } else if let Ok((_, default_id, _)) = pick_speaker_reference_device() {
                    if default_id != active_id {
                        tracing::info!(
                            "Default Windows playback device changed; rebinding AEC3 loopback."
                        );
                        break;
                    }
                }
            }
        }

        loop {
            let next_frames = match capture.GetNextPacketSize() {
                Ok(n) => n,
                Err(e) => {
                    loop_err = Some(format!("Loopback GetNextPacketSize failed: {e}"));
                    break;
                }
            };
            if next_frames == 0 {
                break;
            }

            let mut data_ptr: *mut u8 = ptr::null_mut();
            let mut frames_read: u32 = 0;
            let mut flags: u32 = 0;
            if let Err(e) = capture.GetBuffer(&mut data_ptr, &mut frames_read, &mut flags, None, None)
            {
                loop_err = Some(format!("Loopback GetBuffer failed: {e}"));
                break;
            }

            let n = frames_read as usize;
            if n > 0 {
                let silent =
                    (flags & (AUDCLNT_BUFFERFLAGS_SILENT.0 as u32)) != 0 || data_ptr.is_null();
                mono_raw.clear();
                let mut sum_sq = 0.0f32;

                if silent {
                    mono_raw.resize(n, 0.0);
                } else if is_float && bits_per_sample == 32 {
                    let slice = std::slice::from_raw_parts(data_ptr as *const f32, n * channels);
                    let inv_ch = 1.0 / (channels as f32);
                    for f in 0..n {
                        let base = f * channels;
                        let mut acc = 0.0f32;
                        for c in 0..channels {
                            acc += slice[base + c];
                        }
                        let s = (acc * inv_ch).clamp(-1.0, 1.0);
                        sum_sq += s * s;
                        mono_raw.push(s);
                    }
                } else if bits_per_sample == 16 {
                    let slice = std::slice::from_raw_parts(data_ptr as *const i16, n * channels);
                    let inv_ch = 1.0 / (channels as f32 * 32768.0);
                    for f in 0..n {
                        let base = f * channels;
                        let mut acc = 0.0f32;
                        for c in 0..channels {
                            acc += slice[base + c] as f32;
                        }
                        let s = (acc * inv_ch).clamp(-1.0, 1.0);
                        sum_sq += s * s;
                        mono_raw.push(s);
                    }
                } else {
                    mono_raw.resize(n, 0.0);
                }

                let rms = (sum_sq / n as f32).sqrt();
                if rms > 0.0005 {
                    last_audible = Instant::now();
                }

                // Linear resample to 48 kHz if the playback device runs at 44.1 kHz / 96 kHz.
                mono_48k.clear();
                if sample_rate == DEFAULT_AUDIO_SAMPLE_RATE || mono_raw.len() <= 1 {
                    mono_48k.extend_from_slice(&mono_raw);
                } else {
                    let ratio = (sample_rate as f64) / (DEFAULT_AUDIO_SAMPLE_RATE as f64);
                    let out_len = ((mono_raw.len() as f64) / ratio).round().max(1.0) as usize;
                    for i in 0..out_len {
                        let pos = (i as f64) * ratio;
                        let idx = (pos as usize).min(mono_raw.len() - 1);
                        let next = (idx + 1).min(mono_raw.len() - 1);
                        let frac = (pos - idx as f64) as f32;
                        mono_48k.push(mono_raw[idx] * (1.0 - frac) + mono_raw[next] * frac);
                    }
                }

                let mut q = render_ring.lock();
                if q.len() + mono_48k.len() > MAX_RENDER_RING_SAMPLES {
                    let excess = (q.len() + mono_48k.len()).saturating_sub(TRIM_TARGET_SAMPLES);
                    let drain = excess.min(q.len());
                    q.drain(0..drain);
                }
                q.extend(mono_48k.iter().copied());
            }

            if let Err(e) = capture.ReleaseBuffer(frames_read) {
                loop_err = Some(format!("Loopback ReleaseBuffer failed: {e}"));
                break;
            }
        }

        if loop_err.is_some() {
            break;
        }
        speaker_audible.store(
            last_audible.elapsed() < Duration::from_millis(650),
            Ordering::Release,
        );
        std::thread::sleep(Duration::from_millis(5));
    }

    let _ = client.Stop();
    if let Some(ref ka) = keepalive {
        let _ = ka.Stop();
    }
    if let Some(err) = loop_err {
        Err(err)
    } else {
        Ok(())
    }
}

/// Builds a WebRTC AEC3 configuration tuned specifically for an external Android phone microphone
/// sitting near Windows desktop/laptop speakers over USB or Wi-Fi.
fn build_external_phone_aec3_config() -> EchoCanceller3Config {
    let mut cfg = EchoCanceller3Config::default();

    // 1. Wide automatic delay estimation (~900 ms) covering wired, HDMI, USB, and Bluetooth
    //    speakers plus Android capture + Wi-Fi/USB jitter buffer latency.
    cfg.delay.num_filters = 8;
    cfg.delay.default_delay = 25; // 100 ms initial guess (25 * 4 ms blocks)
    cfg.delay.delay_headroom_samples = 64;
    cfg.delay.hysteresis_limit_blocks = 1;

    // 2. Extended adaptive echo tail (96 ms refined, 80 ms coarse) to model desk reflections
    //    and room reverberation cleanly.
    cfg.filter.refined.length_blocks = 24;
    cfg.filter.refined_initial.length_blocks = 16;
    cfg.filter.coarse.length_blocks = 20;
    cfg.filter.coarse_initial.length_blocks = 14;
    cfg.filter.high_pass_filter_echo_reference = true;

    // 3. Independent phone and PC crystal clocks always have slight ppm clock drift.
    cfg.echo_removal_control.has_clock_drift = true;
    cfg.echo_removal_control.transparent_mode = TransparentModeType::Legacy;

    // 4. Phone mics sitting beside loud laptop/desktop speakers can saturate and create
    //    nonlinear harmonics; strengthen single-talk echo suppression and anti-howling
    //    while keeping double-talk speech natural.
    cfg.ep_strength.echo_can_saturate = true;
    cfg.suppressor.normal_tuning.mask_lf.enr_transparent = 0.22;
    cfg.suppressor.normal_tuning.mask_lf.enr_suppress = 0.32;
    cfg.suppressor.normal_tuning.mask_hf.enr_transparent = 0.06;
    cfg.suppressor.normal_tuning.mask_hf.enr_suppress = 0.10;
    cfg.suppressor.high_bands_suppression.max_gain_during_echo = 0.15;
    cfg.suppressor.high_bands_suppression.anti_howling_gain = 0.05;
    cfg.suppressor.conservative_hf_suppression = true;

    cfg.validate();
    cfg
}

/// Real-time 48 kHz mono WebRTC AEC3 + High-Pass Filter + Noise Suppression processor
/// invoked on the WASAPI virtual-mic render thread BEFORE post-gain, noise gate, and soft limiter.
pub struct AecProcessor {
    apm: AudioProcessing,
    in_fifo: VecDeque<f32>,
    out_fifo: VecDeque<f32>,
    cap_in: [f32; AEC_FRAME_SAMPLES],
    cap_out: [f32; AEC_FRAME_SAMPLES],
    ren_in: [f32; AEC_FRAME_SAMPLES],
    ren_out: [f32; AEC_FRAME_SAMPLES],
}

impl AecProcessor {
    pub fn new() -> Self {
        let stream_cfg = StreamConfig::new(DEFAULT_AUDIO_SAMPLE_RATE, 1);
        let cfg = Config {
            high_pass_filter: Some(HighPassFilter {
                apply_in_full_band: true,
            }),
            echo_canceller: Some(EchoCanceller {
                enforce_high_pass_filtering: true,
                // Legacy transparent mode avoids prematurely disabling suppression during the
                // initial 1-2s lock-on window on higher-delay Wi-Fi/speaker paths.
                transparent_mode: TransparentModeType::Legacy,
            }),
            noise_suppression: Some(NoiseSuppression {
                level: NoiseSuppressionLevel::Moderate,
                analyze_linear_aec_output_when_available: true,
            }),
            ..Default::default()
        };

        let aec3_cfg = build_external_phone_aec3_config();
        let mut apm = AudioProcessing::builder()
            .config(cfg)
            .echo_canceller3_config(aec3_cfg)
            .capture_config(stream_cfg)
            .render_config(stream_cfg)
            .build();
        // Hint ~90 ms nominal speaker-to-phone round-trip delay (AEC3 adapts dynamically up to ~900 ms).
        let _ = apm.set_stream_delay_ms(90);

        Self {
            apm,
            in_fifo: VecDeque::with_capacity(AEC_FRAME_SAMPLES * 4),
            out_fifo: VecDeque::with_capacity(AEC_FRAME_SAMPLES * 4),
            cap_in: [0.0; AEC_FRAME_SAMPLES],
            cap_out: [0.0; AEC_FRAME_SAMPLES],
            ren_in: [0.0; AEC_FRAME_SAMPLES],
            ren_out: [0.0; AEC_FRAME_SAMPLES],
        }
    }

    /// Resets FIFOs cleanly when disconnecting or toggling AEC off so stale audio never replays.
    pub fn reset_fifos(&mut self) {
        self.in_fifo.clear();
        self.out_fifo.clear();
    }

    /// Processes an arbitrary-length 48 kHz mono linear mic buffer in-place using strict 10 ms
    /// AEC3 blocks aligned against the live speaker loopback reference.
    pub fn process_in_place(&mut self, samples: &mut [f32], loopback: &SpeakerLoopback) {
        if samples.is_empty() {
            return;
        }

        self.in_fifo.extend(samples.iter().copied());
        while self.in_fifo.len() >= AEC_FRAME_SAMPLES {
            for slot in &mut self.cap_in {
                *slot = self.in_fifo.pop_front().unwrap_or(0.0);
            }
            loopback.pull_render_frame(&mut self.ren_in);

            let _ = self
                .apm
                .process_render_f32(&[&self.ren_in[..]], &mut [&mut self.ren_out[..]]);
            let _ = self
                .apm
                .process_capture_f32(&[&self.cap_in[..]], &mut [&mut self.cap_out[..]]);

            self.out_fifo.extend(self.cap_out.iter().copied());
        }

        if self.out_fifo.len() >= samples.len() {
            for slot in samples.iter_mut() {
                *slot = self.out_fifo.pop_front().unwrap_or(0.0).clamp(-1.0, 1.0);
            }
        } else {
            // Initial priming frame: output silence cleanly while AEC3 builds its first 10 ms block.
            let avail = self.out_fifo.len();
            for slot in samples.iter_mut().take(avail) {
                *slot = self.out_fifo.pop_front().unwrap_or(0.0).clamp(-1.0, 1.0);
            }
            for slot in samples.iter_mut().skip(avail) {
                *slot = 0.0;
            }
        }
    }

    /// Processes one synthetic render + capture 10 ms frame directly (used by unit tests).
    #[cfg(test)]
    fn process_test_block(
        &mut self,
        render: &[f32; AEC_FRAME_SAMPLES],
        capture: &[f32; AEC_FRAME_SAMPLES],
    ) -> [f32; AEC_FRAME_SAMPLES] {
        let mut r_out = [0.0f32; AEC_FRAME_SAMPLES];
        let mut c_out = [0.0f32; AEC_FRAME_SAMPLES];
        self.apm
            .process_render_f32(&[&render[..]], &mut [&mut r_out[..]])
            .unwrap();
        self.apm
            .process_capture_f32(&[&capture[..]], &mut [&mut c_out[..]])
            .unwrap();
        c_out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn synth_speech_block(
        block_idx: usize,
        seed: &mut u32,
        lp_state: &mut f32,
        freq_hz: f32,
    ) -> [f32; AEC_FRAME_SAMPLES] {
        let mut buf = [0.0f32; AEC_FRAME_SAMPLES];
        for (i, slot) in buf.iter_mut().enumerate() {
            *seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            let noise = ((*seed >> 16) as i16 as f32) / 32768.0;
            // Concentrate broadband random energy in the 200-3400 Hz speech band
            // so 4 kHz decimation preserves realistic speech correlation.
            *lp_state += 0.22 * (noise - *lp_state);
            let t = (block_idx * AEC_FRAME_SAMPLES + i) as f32 / 48000.0;
            let env = 0.55 + 0.45 * (t * 2.0 * std::f32::consts::PI * 3.7).sin();
            let pitch = freq_hz + 35.0 * (t * 2.0 * std::f32::consts::PI * 1.1).sin();
            *slot = (*lp_state * 0.70 + (t * 2.0 * std::f32::consts::PI * pitch).sin() * 0.06)
                * env;
        }
        buf
    }

    fn run_echo_scenario(delay_ms: usize, reverb: bool) -> f64 {
        let mut aec = AecProcessor::new();
        let delay_blocks = delay_ms / 10;
        let mut delay_line: VecDeque<[f32; AEC_FRAME_SAMPLES]> = VecDeque::new();
        for _ in 0..(delay_blocks + 2) {
            delay_line.push_back([0.0; AEC_FRAME_SAMPLES]);
        }

        let mut seed: u32 = 0x1234_5678;
        let mut lp_state: f32 = 0.0;
        let mut steady_in_energy = 0.0f64;
        let mut steady_out_energy = 0.0f64;

        // Measure across 3.0s so long 320 ms Bluetooth/HDMI echo paths exit the 2.5s initial
        // adaptation window before checking steady-state residual attenuation on the same window.
        for block_idx in 0..300 {
            let render = synth_speech_block(block_idx, &mut seed, &mut lp_state, 340.0);
            delay_line.push_back(render);
            let tap2 = delay_line.pop_front().unwrap(); // +20 ms room reflection
            let tap1 = delay_line[0]; // +10 ms desk reflection
            let tap0 = delay_line[1]; // exact `delay_blocks` ago

            let mut capture = [0.0f32; AEC_FRAME_SAMPLES];
            for i in 0..AEC_FRAME_SAMPLES {
                let mut e = tap0[i] * 0.55;
                if reverb {
                    e += tap1[i] * 0.22 + tap2[i] * 0.10;
                }
                capture[i] = e.clamp(-1.0, 1.0);
            }

            let out = aec.process_test_block(&render, &capture);
            let e_in: f64 = capture.iter().map(|&s| (s as f64) * (s as f64)).sum();
            let e_out: f64 = out.iter().map(|&s| (s as f64) * (s as f64)).sum();
            if block_idx >= 240 {
                steady_in_energy += e_in;
                steady_out_energy += e_out;
            }
        }

        assert!(steady_in_energy > 1.0, "test echo energy should be significant");
        let att_db = 10.0 * (steady_in_energy / steady_out_energy.max(1e-12)).log10();
        let stats = aec.apm.statistics();
        println!(
            "AEC3 scenario delay={delay_ms}ms reverb={reverb}: att={att_db:.2} dB, stats.delay_ms={:?}, stats.erle={:?}",
            stats.delay_ms, stats.echo_return_loss_enhancement
        );
        if let Some(d) = stats.delay_ms {
            assert!(
                (d - delay_ms as i32).abs() <= 36,
                "expected stats.delay_ms within +-36 ms of {delay_ms} ms, got {d} ms"
            );
        }
        att_db
    }

    #[test]
    fn aec3_suppresses_180ms_wifi_desktop_speaker_echo_with_reverb() {
        let att_db = run_echo_scenario(180, true);
        assert!(
            att_db > 18.0,
            "expected >18 dB echo attenuation at 180 ms delay + reverb, got {att_db:.1} dB"
        );
    }

    #[test]
    fn aec3_suppresses_320ms_bluetooth_or_hdmi_speaker_echo() {
        let att_db = run_echo_scenario(320, true);
        assert!(
            att_db > 15.0,
            "expected >15 dB echo attenuation at 320 ms delay + reverb, got {att_db:.1} dB"
        );
    }

    #[test]
    fn aec3_preserves_nearend_voice_during_double_talk() {
        let mut aec = AecProcessor::new();
        let mut aec_baseline = AecProcessor::new();
        let delay_blocks = 15usize; // 150 ms
        let mut delay_line: VecDeque<[f32; AEC_FRAME_SAMPLES]> = VecDeque::new();
        for _ in 0..delay_blocks {
            delay_line.push_back([0.0; AEC_FRAME_SAMPLES]);
        }
        let mut far_seed: u32 = 0xAAAA_1111;
        let mut near_seed: u32 = 0x5555_9999;
        let mut far_lp: f32 = 0.0;
        let mut near_lp: f32 = 0.0;
        let silent_render = [0.0f32; AEC_FRAME_SAMPLES];

        let mut single_talk_out = 0.0f64;
        let mut double_talk_out = 0.0f64;
        let mut baseline_near_out = 0.0f64;

        // Run 3.2 s so double-talk starts at 2.6 s after AEC3 exits the 2.5 s initial state.
        for block_idx in 0..320 {
            let render = synth_speech_block(block_idx, &mut far_seed, &mut far_lp, 310.0);
            delay_line.push_back(render);
            let delayed = delay_line.pop_front().unwrap();
            let near = if block_idx >= 260 {
                synth_speech_block(block_idx, &mut near_seed, &mut near_lp, 620.0)
            } else {
                [0.0; AEC_FRAME_SAMPLES]
            };

            let mut near_scaled = [0.0f32; AEC_FRAME_SAMPLES];
            let mut capture = [0.0f32; AEC_FRAME_SAMPLES];
            for i in 0..AEC_FRAME_SAMPLES {
                let ns = (near[i] * 0.70).clamp(-1.0, 1.0);
                near_scaled[i] = ns;
                capture[i] = (delayed[i] * 0.45 + ns).clamp(-1.0, 1.0);
            }

            let out = aec.process_test_block(&render, &capture);
            let base_out = aec_baseline.process_test_block(&silent_render, &near_scaled);
            let e_out: f64 = out.iter().map(|&s| (s as f64) * (s as f64)).sum();
            let e_base: f64 = base_out.iter().map(|&s| (s as f64) * (s as f64)).sum();
            if (210..250).contains(&block_idx) {
                single_talk_out += e_out;
            }
            if (275..315).contains(&block_idx) {
                double_talk_out += e_out;
                baseline_near_out += e_base;
            }
        }

        let ratio = double_talk_out / baseline_near_out.max(1e-12);
        println!(
            "AEC3 double-talk: double_out={double_talk_out:.2}, baseline_out={baseline_near_out:.2} ({:.1}% preserved), single_echo={single_talk_out:.4}",
            ratio * 100.0
        );

        // Near-end speech during double-talk must pass through far louder than suppressed single-talk echo
        // and preserve a healthy fraction of the zero-echo HPF+NS baseline.
        assert!(
            baseline_near_out > 1.0 && double_talk_out > single_talk_out * 20.0 && ratio > 0.35,
            "expected clear nearend voice during double-talk (double={double_talk_out:.2}, baseline={baseline_near_out:.2}, single_echo={single_talk_out:.4})"
        );
    }
}
