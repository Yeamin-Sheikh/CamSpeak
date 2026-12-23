//! Real-time audio ring buffer with jitter absorption, gain/soft-limiter, noise gate, and VU metering.
//!
//! Why this matters:
//! Wi-Fi packets arrive in small bursts whereas Windows WASAPI pulls audio at strict hardware
//! intervals (every ~10 ms). Without a bounded jitter buffer and clickless fade-out on underrun,
//! virtual microphones sound stuttery or produce loud popping artifacts in Discord/Zoom.

use parking_lot::Mutex;
use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

pub const DEFAULT_AUDIO_SAMPLE_RATE: u32 = 48_000;

/// Thread-safe audio jitter buffer storing normalized `f32` samples (`-1.0..=1.0`) at 48 kHz mono.
#[derive(Clone)]
pub struct AudioJitterBuffer {
    inner: Arc<AudioJitterInner>,
}

struct AudioJitterInner {
    samples: Mutex<VecDeque<f32>>,
    /// Max buffered samples before oldest samples are trimmed (keeps latency bounded ~120ms).
    max_samples: usize,
    /// Target pre-roll before resuming playback after an underrun (~30ms).
    preroll_samples: usize,
    primed: AtomicBool,
    muted: AtomicBool,
    /// Gain stored as fixed-point percentage (100 = 1.0x, range 0..=250).
    gain_pct: AtomicU32,
    /// Noise gate threshold in negative dBFS * 10 (e.g., 600 = -60.0 dBFS; 1000 = disabled).
    noise_gate_neg_db10: AtomicU32,
    /// Latest smoothed RMS level encoded as f32 bits (`0.0..=1.0`) for UI VU meters.
    rms_bits: AtomicU32,
    /// Latest peak level encoded as f32 bits (`0.0..=1.0`).
    peak_bits: AtomicU32,
    underruns: AtomicU64,
    overruns: AtomicU64,
    last_sample: Mutex<f32>,
}

impl AudioJitterBuffer {
    pub fn new(sample_rate: u32) -> Self {
        let max_samples = (sample_rate as usize * 80) / 1000; // 80 ms hard cap keeps latency tight for AEC3
        let preroll_samples = (sample_rate as usize * 20) / 1000; // 20 ms cushion
        Self {
            inner: Arc::new(AudioJitterInner {
                samples: Mutex::new(VecDeque::with_capacity(max_samples)),
                max_samples,
                preroll_samples,
                primed: AtomicBool::new(false),
                muted: AtomicBool::new(false),
                gain_pct: AtomicU32::new(100),
                noise_gate_neg_db10: AtomicU32::new(1000), // disabled by default
                rms_bits: AtomicU32::new(0.0f32.to_bits()),
                peak_bits: AtomicU32::new(0.0f32.to_bits()),
                underruns: AtomicU64::new(0),
                overruns: AtomicU64::new(0),
                last_sample: Mutex::new(0.0),
            }),
        }
    }

    pub fn set_muted(&self, muted: bool) {
        self.inner.muted.store(muted, Ordering::Relaxed);
        if muted {
            self.inner.rms_bits.store(0.0f32.to_bits(), Ordering::Relaxed);
            self.inner.peak_bits.store(0.0f32.to_bits(), Ordering::Relaxed);
        }
    }

    pub fn is_muted(&self) -> bool {
        self.inner.muted.load(Ordering::Relaxed)
    }

    /// Sets software gain percentage (`0..=250`, where `100` is unity gain).
    pub fn set_gain_pct(&self, pct: u32) {
        self.inner.gain_pct.store(pct.min(250), Ordering::Relaxed);
    }

    pub fn gain_pct(&self) -> u32 {
        self.inner.gain_pct.load(Ordering::Relaxed)
    }

    /// Sets noise gate threshold in negative dBFS (e.g. `50.0` means `-50 dBFS`). Values >= 95 disable it.
    pub fn set_noise_gate_db(&self, neg_db: f32) {
        let clamped = neg_db.clamp(10.0, 100.0);
        self.inner
            .noise_gate_neg_db10
            .store((clamped * 10.0) as u32, Ordering::Relaxed);
    }

    pub fn rms_level(&self) -> f32 {
        f32::from_bits(self.inner.rms_bits.load(Ordering::Relaxed))
    }

    pub fn peak_level(&self) -> f32 {
        f32::from_bits(self.inner.peak_bits.load(Ordering::Relaxed))
    }

    /// Updates displayed VU meter RMS and peak levels after downstream DSP (such as PC-side AEC3)
    /// so the meter reflects the clean echo-cancelled voice output rather than raw room speaker bleed.
    pub fn set_meter_levels(&self, rms: f32, peak: f32) {
        self.inner
            .rms_bits
            .store(rms.clamp(0.0, 1.0).to_bits(), Ordering::Relaxed);
        self.inner
            .peak_bits
            .store(peak.clamp(0.0, 1.0).to_bits(), Ordering::Relaxed);
    }

    pub fn underruns(&self) -> u64 {
        self.inner.underruns.load(Ordering::Relaxed)
    }

    pub fn overruns(&self) -> u64 {
        self.inner.overruns.load(Ordering::Relaxed)
    }

    pub fn buffered_samples(&self) -> usize {
        self.inner.samples.lock().len()
    }

    pub fn clear(&self) {
        let mut q = self.inner.samples.lock();
        q.clear();
        self.inner.primed.store(false, Ordering::Relaxed);
        self.inner.rms_bits.store(0.0f32.to_bits(), Ordering::Relaxed);
        self.inner.peak_bits.store(0.0f32.to_bits(), Ordering::Relaxed);
    }

    /// Pushes interleaved PCM16 little-endian audio bytes as clean linear unity-gain `f32` samples
    /// without pre-clipping or noise-gating so downstream WebRTC AEC3 sees an undistorted linear
    /// acoustic path from the speakers to the phone microphone.
    pub fn push_pcm16_le_raw(&self, pcm_bytes: &[u8], src_rate: u32, channels: u8) {
        let resampled = decode_and_resample_pcm16_le(pcm_bytes, src_rate, channels);
        if resampled.is_empty() {
            return;
        }
        let muted = self.inner.muted.load(Ordering::Relaxed);
        let processed: Vec<f32> = if muted {
            self.inner.rms_bits.store(0.0f32.to_bits(), Ordering::Relaxed);
            self.inner.peak_bits.store(0.0f32.to_bits(), Ordering::Relaxed);
            vec![0.0; resampled.len()]
        } else {
            resampled
        };
        self.enqueue_samples(processed);
    }

    /// Applies user gain, soft `tanh` limiter, noise gate, and updates VU meter levels AFTER
    /// PC-side AEC3 and Noise Suppression so nonlinear gain/gating never degrades echo modeling.
    pub fn apply_post_processing(&self, samples: &mut [f32]) {
        if samples.is_empty() {
            return;
        }
        let muted = self.inner.muted.load(Ordering::Relaxed);
        if muted {
            samples.fill(0.0);
            self.inner.rms_bits.store(0.0f32.to_bits(), Ordering::Relaxed);
            self.inner.peak_bits.store(0.0f32.to_bits(), Ordering::Relaxed);
            return;
        }

        let gain = (self.inner.gain_pct.load(Ordering::Relaxed) as f32) / 100.0;
        let gate_neg_db = (self.inner.noise_gate_neg_db10.load(Ordering::Relaxed) as f32) / 10.0;
        let gate_thresh = if gate_neg_db >= 95.0 {
            0.0
        } else {
            10.0f32.powf(-gate_neg_db / 20.0)
        };

        let mut sum_sq = 0.0f32;
        let mut peak = 0.0f32;
        for slot in samples.iter_mut() {
            let boosted = *slot * gain;
            let s = if boosted.abs() > 0.85 {
                boosted.tanh()
            } else {
                boosted
            };
            *slot = s;
            sum_sq += s * s;
            let a = s.abs();
            if a > peak {
                peak = a;
            }
        }

        let rms = (sum_sq / samples.len() as f32).sqrt();
        if gate_thresh > 0.0 && rms < gate_thresh {
            samples.fill(0.0);
            self.inner.rms_bits.store(0.0f32.to_bits(), Ordering::Relaxed);
            self.inner.peak_bits.store(0.0f32.to_bits(), Ordering::Relaxed);
        } else {
            self.inner.rms_bits.store(rms.min(1.0).to_bits(), Ordering::Relaxed);
            self.inner.peak_bits.store(peak.min(1.0).to_bits(), Ordering::Relaxed);
        }
    }

    fn enqueue_samples(&self, processed: Vec<f32>) {
        let mut q = self.inner.samples.lock();
        if q.len() + processed.len() > self.inner.max_samples {
            // Trim oldest samples down to preroll cushion so latency never drifts upward.
            let target_keep = self.inner.preroll_samples.min(self.inner.max_samples);
            let excess = (q.len() + processed.len()).saturating_sub(target_keep);
            let drain_existing = excess.min(q.len());
            q.drain(0..drain_existing);
            self.inner.overruns.fetch_add(1, Ordering::Relaxed);
        }
        q.extend(processed);
        if q.len() >= self.inner.preroll_samples {
            self.inner.primed.store(true, Ordering::Relaxed);
        }
    }

    /// Pushes interleaved PCM16 little-endian audio bytes (mono or stereo) into the 48 kHz mono buffer
    /// and applies gain, limiter, and noise gate inline.
    pub fn push_pcm16_le(&self, pcm_bytes: &[u8], src_rate: u32, channels: u8) {
        let mut processed = decode_and_resample_pcm16_le(pcm_bytes, src_rate, channels);
        if processed.is_empty() {
            return;
        }
        self.apply_post_processing(&mut processed);
        self.enqueue_samples(processed);
    }

    /// Pulls `out.len()` mono `f32` samples for the Windows WASAPI render callback.
    /// On underrun, smoothly ramps the final sample toward 0.0 to prevent audible clicks.
    pub fn pull_mono_f32(&self, out: &mut [f32]) {
        let mut q = self.inner.samples.lock();
        let mut last = self.inner.last_sample.lock();

        if !self.inner.primed.load(Ordering::Relaxed) {
            for sample in out.iter_mut() {
                *last *= 0.92;
                *sample = *last;
            }
            return;
        }

        if q.len() < out.len() {
            let available = q.len();
            for slot in out.iter_mut().take(available) {
                let s = q.pop_front().unwrap_or(0.0);
                *last = s;
                *slot = s;
            }
            for slot in out.iter_mut().skip(available) {
                *last *= 0.90;
                *slot = *last;
            }
            self.inner.primed.store(false, Ordering::Relaxed);
            self.inner.underruns.fetch_add(1, Ordering::Relaxed);
            return;
        }

        for slot in out.iter_mut() {
            let s = q.pop_front().unwrap_or(0.0);
            *last = s;
            *slot = s;
        }
    }
}

fn decode_and_resample_pcm16_le(pcm_bytes: &[u8], src_rate: u32, channels: u8) -> Vec<f32> {
    let ch = channels.max(1) as usize;
    let frame_bytes = ch * 2;
    if pcm_bytes.len() < frame_bytes {
        return Vec::new();
    }
    let frame_count = pcm_bytes.len() / frame_bytes;
    let mut mono = Vec::with_capacity(frame_count);

    for i in 0..frame_count {
        let base = i * frame_bytes;
        let mut sum = 0.0f32;
        for c in 0..ch {
            let off = base + c * 2;
            let s = i16::from_le_bytes([pcm_bytes[off], pcm_bytes[off + 1]]);
            sum += (s as f32) / 32768.0;
        }
        mono.push(sum / (ch as f32));
    }

    if src_rate != DEFAULT_AUDIO_SAMPLE_RATE && src_rate > 0 && mono.len() > 1 {
        let ratio = (src_rate as f64) / (DEFAULT_AUDIO_SAMPLE_RATE as f64);
        let out_len = ((mono.len() as f64) / ratio).round().max(1.0) as usize;
        let mut out = Vec::with_capacity(out_len);
        for i in 0..out_len {
            let pos = (i as f64) * ratio;
            let idx = (pos as usize).min(mono.len() - 1);
            let next = (idx + 1).min(mono.len() - 1);
            let frac = (pos - idx as f64) as f32;
            out.push(mono[idx] * (1.0 - frac) + mono[next] * frac);
        }
        out
    } else {
        mono
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jitter_buffer_preroll_and_limiter() {
        let buf = AudioJitterBuffer::new(48_000);
        // Push 40ms of 48 kHz mono loud sine-ish signal (1920 samples = 3840 bytes)
        let mut pcm = Vec::with_capacity(1920 * 2);
        for i in 0..1920 {
            let v = if (i / 10) % 2 == 0 { 24000i16 } else { -24000i16 };
            pcm.extend_from_slice(&v.to_le_bytes());
        }
        buf.set_gain_pct(200); // boost 2x -> soft limiter should keep <= 1.0
        buf.push_pcm16_le(&pcm, 48_000, 1);

        assert!(buf.rms_level() > 0.5);
        assert!(buf.peak_level() <= 1.0);

        let mut out = vec![0.0f32; 480];
        buf.pull_mono_f32(&mut out);
        assert!(out.iter().all(|s| s.abs() <= 1.0));
        assert!(out.iter().any(|s| s.abs() > 0.5));
    }
}
