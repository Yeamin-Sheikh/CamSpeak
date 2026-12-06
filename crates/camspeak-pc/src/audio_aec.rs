//! PC-side Acoustic Echo Cancellation (AEC3) and Noise Suppression driven by Windows WASAPI Loopback.
//!
//! Why echo cancellation MUST run on the Windows PC rather than only on Android:
//! - Android's built-in `AcousticEchoCanceler` only receives audio playing out of the phone's own
//!   speaker; it has zero visibility into meeting audio coming from the PC's desktop/laptop speakers.
//! - By capturing the Windows default playback endpoint via zero-driver WASAPI Loopback
//!   (`AUDCLNT_STREAMFLAGS_LOOPBACK`) and feeding that far-end reference into pure-Rust WebRTC
//!   AEC3 (`sonora`), CamSpeak estimates the exact acoustic + USB/Wi-Fi delay, models the room
//!   impulse response, removes far-end voices even during double-talk, and stays transparent
//!   when headphones are used.

use camspeak_core::audio::DEFAULT_AUDIO_SAMPLE_RATE;
use parking_lot::Mutex;
use sonora::config::{
    EchoCanceller, HighPassFilter, NoiseSuppression, NoiseSuppressionLevel, TransparentModeType,
};
use sonora::{AudioProcessing, Config, StreamConfig};
use std::collections::VecDeque;
use std::ptr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use windows::Win32::Media::Audio::{
    AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_LOOPBACK,
    DEVICE_STATE_ACTIVE, IAudioCaptureClient, IAudioClient, IMMDevice, IMMDeviceEnumerator,
    MMDeviceEnumerator, WAVE_FORMAT_PCM, WAVEFORMATEX, WAVEFORMATEXTENSIBLE, eCommunications,
    eConsole, eRender,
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
/// Cap speaker loopback FIFO at 60 ms (6 blocks) so reference audio never lags behind real time.
const MAX_RENDER_RING_SAMPLES: usize = AEC_FRAME_SAMPLES * 6;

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

/// Resolves the physical Windows speaker/headset playback endpoint for loopback reference,
/// intentionally skipping VB-Audio Virtual Cable so we never feed our own virtual mic back into AEC.
unsafe fn pick_speaker_reference_device() -> Result<(IMMDevice, String, String), String> {
    let enumerator: IMMDeviceEnumerator =
        CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
            .map_err(|e| format!("CoCreateInstance(MMDeviceEnumerator) failed: {e}"))?;

    // Prefer Windows default console or communications output if it is a real physical speaker/headset.
    for role in [eConsole, eCommunications] {
        if let Ok(dev) = enumerator.GetDefaultAudioEndpoint(eRender, role) {
            let name = read_device_friendly_name(&dev).unwrap_or_else(|| "Default Speakers".into());
            if !is_virtual_cable_name(&name) {
                let id = read_device_id(&dev).unwrap_or_else(|| name.clone());
                return Ok((dev, id, name));
            }
        }
    }

    // Fallback: pick the first active non-virtual playback endpoint.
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

/// Lightweight background WASAPI Loopback capturer supplying 48 kHz mono far-end speaker audio
/// to the real-time AEC3 processor.
pub struct SpeakerLoopback {
    stop: Arc<AtomicBool>,
    enabled: Arc<AtomicBool>,
    streaming: Arc<AtomicBool>,
    loopback_ready: Arc<AtomicBool>,
    speaker_audible: Arc<AtomicBool>,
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
        let device_name = Arc::new(Mutex::new(String::new()));
        let render_ring = Arc::new(Mutex::new(VecDeque::with_capacity(MAX_RENDER_RING_SAMPLES * 2)));

        let me = Arc::new(Self {
            stop: stop.clone(),
            enabled: enabled.clone(),
            streaming: streaming.clone(),
            loopback_ready: loopback_ready.clone(),
            speaker_audible: speaker_audible.clone(),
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
                        render_ring.lock().clear();
                        std::thread::sleep(Duration::from_millis(120));
                        continue;
                    }

                    let res = unsafe {
                        run_loopback_session(
                            &stop,
                            &enabled,
                            &streaming,
                            &loopback_ready,
                            &speaker_audible,
                            &device_name,
                            &render_ring,
                        )
                    };
                    loopback_ready.store(false, Ordering::Release);
                    speaker_audible.store(false, Ordering::Release);
                    if let Err(msg) = res {
                        tracing::debug!("WASAPI speaker loopback standby: {msg}");
                        for _ in 0..10 {
                            if stop.load(Ordering::Acquire)
                                || !enabled.load(Ordering::Acquire)
                                || !streaming.load(Ordering::Acquire)
                            {
                                break;
                            }
                            std::thread::sleep(Duration::from_millis(150));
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
        }
    }

    pub fn set_streaming(&self, active: bool) {
        self.streaming.store(active, Ordering::Release);
        if !active {
            self.render_ring.lock().clear();
            self.speaker_audible.store(false, Ordering::Release);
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

    /// Pulls one 10 ms (480-sample) 48 kHz mono far-end reference block for AEC3.
    /// Pads with silence if no speaker audio was rendered during this interval.
    pub fn pull_render_frame(&self, out: &mut [f32; AEC_FRAME_SAMPLES]) {
        let mut q = self.render_ring.lock();
        let avail = q.len().min(AEC_FRAME_SAMPLES);
        for slot in out.iter_mut().take(avail) {
            *slot = q.pop_front().unwrap_or(0.0);
        }
        if avail < AEC_FRAME_SAMPLES {
            out[avail..].fill(0.0);
        }
    }

    pub fn shutdown(&self) {
        self.stop.store(true, Ordering::Release);
    }
}

unsafe fn run_loopback_session(
    stop: &AtomicBool,
    enabled: &AtomicBool,
    streaming: &AtomicBool,
    loopback_ready: &AtomicBool,
    speaker_audible: &AtomicBool,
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

    // 100 ms shared-mode loopback buffer; polled every 8 ms so silence never stalls callbacks.
    let init_res = client.Initialize(
        AUDCLNT_SHAREMODE_SHARED,
        AUDCLNT_STREAMFLAGS_LOOPBACK,
        1_000_000,
        0,
        mix_ptr,
        None,
    );
    CoTaskMemFree(Some(mix_ptr as *const _));
    init_res.map_err(|e| format!("Loopback IAudioClient::Initialize failed: {e}"))?;

    let capture: IAudioCaptureClient = client
        .GetService()
        .map_err(|e| format!("GetService(IAudioCaptureClient) failed: {e}"))?;
    client
        .Start()
        .map_err(|e| format!("Loopback IAudioClient::Start failed: {e}"))?;

    *device_name_out.lock() = active_name.clone();
    loopback_ready.store(true, Ordering::Release);
    tracing::info!(
        "AEC3 speaker loopback active on '{}' ({} Hz, {} ch, {} {})",
        active_name,
        sample_rate,
        channels,
        bits_per_sample,
        if is_float { "float" } else { "pcm" }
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
        // Re-check default Windows speaker every 1.5s so plugging in headphones or changing
        // playback output automatically switches the loopback reference with zero clicks.
        if last_device_check.elapsed() >= Duration::from_millis(1500) {
            last_device_check = Instant::now();
            if let Ok((_, latest_id, _)) = pick_speaker_reference_device() {
                if latest_id != active_id {
                    tracing::info!("Default Windows playback device changed; rebinding AEC3 loopback.");
                    break;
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
                let silent = (flags & (AUDCLNT_BUFFERFLAGS_SILENT.0 as u32)) != 0 || data_ptr.is_null();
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
                    let excess = (q.len() + mono_48k.len()).saturating_sub(MAX_RENDER_RING_SAMPLES);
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
        std::thread::sleep(Duration::from_millis(8));
    }

    let _ = client.Stop();
    if let Some(err) = loop_err {
        Err(err)
    } else {
        Ok(())
    }
}

/// Real-time 48 kHz mono WebRTC AEC3 + High-Pass Filter + Noise Suppression processor
/// invoked on the WASAPI virtual-mic render thread before writing into `CABLE Input`.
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
                // Bayesian HMM transparent mode detects headsets automatically and stays
                // transparent with zero speech coloration when no speaker echo is present.
                transparent_mode: TransparentModeType::Hmm,
            }),
            noise_suppression: Some(NoiseSuppression {
                level: NoiseSuppressionLevel::Moderate,
                analyze_linear_aec_output_when_available: true,
            }),
            ..Default::default()
        };

        let mut apm = AudioProcessing::builder()
            .config(cfg)
            .capture_config(stream_cfg)
            .render_config(stream_cfg)
            .build();
        // Hint ~55 ms nominal speaker-to-phone round-trip delay (AEC3 still adapts dynamically up to ~500 ms).
        let _ = apm.set_stream_delay_ms(55);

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

    /// Processes an arbitrary-length 48 kHz mono mic buffer in-place using strict 10 ms AEC3 blocks
    /// aligned against the live speaker loopback reference. Returns `(rms, peak)` of the clean output.
    pub fn process_in_place(&mut self, samples: &mut [f32], loopback: &SpeakerLoopback) -> (f32, f32) {
        if samples.is_empty() {
            return (0.0, 0.0);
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

        let mut sum_sq = 0.0f32;
        let mut peak = 0.0f32;
        if self.out_fifo.len() >= samples.len() {
            for slot in samples.iter_mut() {
                let s = self.out_fifo.pop_front().unwrap_or(0.0).clamp(-1.0, 1.0);
                *slot = s;
                sum_sq += s * s;
                let a = s.abs();
                if a > peak {
                    peak = a;
                }
            }
        } else {
            // Initial 10 ms priming frame: output silence cleanly while AEC3 builds its first block.
            let avail = self.out_fifo.len();
            for slot in samples.iter_mut().take(avail) {
                let s = self.out_fifo.pop_front().unwrap_or(0.0).clamp(-1.0, 1.0);
                *slot = s;
                sum_sq += s * s;
                let a = s.abs();
                if a > peak {
                    peak = a;
                }
            }
            for slot in samples.iter_mut().skip(avail) {
                *slot = 0.0;
            }
        }

        let rms = (sum_sq / samples.len() as f32).sqrt();
        (rms, peak)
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

    #[test]
    fn aec3_converges_and_suppresses_delayed_speaker_echo() {
        let mut aec = AecProcessor::new();
        // Simulate 1.2 seconds of broadband pseudo-speech coming out of PC speakers,
        // leaking into the phone microphone 40 ms (1920 samples) later at 0.45 amplitude.
        let delay_blocks = 4usize; // 40 ms
        let mut delay_line: VecDeque<[f32; AEC_FRAME_SAMPLES]> = VecDeque::new();
        for _ in 0..delay_blocks {
            delay_line.push_back([0.0; AEC_FRAME_SAMPLES]);
        }

        let mut seed: u32 = 0x1234_5678;
        let mut initial_energy = 0.0f64;
        let mut final_energy = 0.0f64;

        for block_idx in 0..120 {
            let mut render = [0.0f32; AEC_FRAME_SAMPLES];
            for i in 0..AEC_FRAME_SAMPLES {
                // Speech-like modulated pseudo-random signal
                seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                let noise = ((seed >> 16) as i16 as f32) / 32768.0;
                let t = (block_idx * AEC_FRAME_SAMPLES + i) as f32 / 48000.0;
                let env = 0.5 + 0.5 * (t * 2.0 * std::f32::consts::PI * 3.5).sin();
                render[i] = (noise * 0.35 + (t * 2.0 * std::f32::consts::PI * 340.0).sin() * 0.25) * env;
            }
            delay_line.push_back(render);
            let delayed = delay_line.pop_front().unwrap();
            let mut capture = [0.0f32; AEC_FRAME_SAMPLES];
            for i in 0..AEC_FRAME_SAMPLES {
                capture[i] = delayed[i] * 0.45;
            }

            let out = aec.process_test_block(&render, &capture);
            let e_in: f64 = capture.iter().map(|&s| (s as f64) * (s as f64)).sum();
            let e_out: f64 = out.iter().map(|&s| (s as f64) * (s as f64)).sum();
            if (10..30).contains(&block_idx) {
                initial_energy += e_in;
            }
            if block_idx >= 90 {
                final_energy += e_out;
            }
        }

        assert!(initial_energy > 1.0, "test echo energy should be significant");
        let attenuation_db = 10.0 * (initial_energy / final_energy.max(1e-12)).log10();
        assert!(
            attenuation_db > 15.0,
            "expected >15 dB echo attenuation after convergence, got {attenuation_db:.1} dB"
        );
    }
}
