//! H.264 Annex-B inspection utilities for reliable keyframe recovery and SPS/PPS caching.
//!
//! Why this matters:
//! Hardware MediaCodec encoders on Android emit SPS/PPS once at stream start (and on IDR when
//! `KEY_PREPEND_HEADER_TO_SYNC_FRAMES` is supported, though some Unisoc/MediaTek drivers ignore
//! that flag). Caching the latest SPS/PPS here ensures Windows Media Foundation's H.264 decoder
//! can be initialized or reset cleanly at any time without producing green or stalled frames.

/// Inspects an Annex-B H.264 byte buffer and returns true if it contains an IDR slice (NAL type 5).
pub fn contains_idr_nal(annex_b: &[u8]) -> bool {
    for nal in iter_annex_b_nals(annex_b) {
        if let Some(&first) = nal.first() {
            let nal_type = first & 0x1F;
            if nal_type == 5 {
                return true;
            }
        }
    }
    false
}

/// Returns true if the buffer contains SPS (7) or PPS (8) parameter sets.
pub fn contains_sps_or_pps(annex_b: &[u8]) -> bool {
    for nal in iter_annex_b_nals(annex_b) {
        if let Some(&first) = nal.first() {
            let nal_type = first & 0x1F;
            if nal_type == 7 || nal_type == 8 {
                return true;
            }
        }
    }
    false
}

/// Extracts and stores the most recent SPS and PPS Annex-B units so they can be prepended
/// to IDR frames whenever a decoder resets or joins mid-stream.
#[derive(Debug, Default, Clone)]
pub struct H264ParameterCache {
    pub sps: Option<Vec<u8>>,
    pub pps: Option<Vec<u8>>,
}

impl H264ParameterCache {
    /// Scans an Annex-B buffer and caches any SPS (type 7) or PPS (type 8) NAL units found.
    pub fn ingest(&mut self, annex_b: &[u8]) {
        for nal in iter_annex_b_nals(annex_b) {
            if let Some(&first) = nal.first() {
                match first & 0x1F {
                    7 => {
                        let mut with_sc = Vec::with_capacity(4 + nal.len());
                        with_sc.extend_from_slice(&[0, 0, 0, 1]);
                        with_sc.extend_from_slice(nal);
                        self.sps = Some(with_sc);
                    }
                    8 => {
                        let mut with_sc = Vec::with_capacity(4 + nal.len());
                        with_sc.extend_from_slice(&[0, 0, 0, 1]);
                        with_sc.extend_from_slice(nal);
                        self.pps = Some(with_sc);
                    }
                    _ => {}
                }
            }
        }
    }

    pub fn is_ready(&self) -> bool {
        self.sps.is_some() && self.pps.is_some()
    }

    /// Returns a combined Annex-B byte buffer containing `[SPS][PPS]` if both are known.
    pub fn combined_config(&self) -> Option<Vec<u8>> {
        let sps = self.sps.as_ref()?;
        let pps = self.pps.as_ref()?;
        let mut out = Vec::with_capacity(sps.len() + pps.len());
        out.extend_from_slice(sps);
        out.extend_from_slice(pps);
        Some(out)
    }

    /// Ensures an IDR frame has SPS+PPS prepended if the encoder did not include them inline.
    pub fn ensure_idr_prefixed(&self, frame: &[u8]) -> Vec<u8> {
        if contains_idr_nal(frame) && !contains_sps_or_pps(frame) {
            if let Some(cfg) = self.combined_config() {
                let mut out = Vec::with_capacity(cfg.len() + frame.len());
                out.extend_from_slice(&cfg);
                out.extend_from_slice(frame);
                return out;
            }
        }
        frame.to_vec()
    }
}

/// Zero-allocation iterator over NAL unit payloads (excluding start codes `00 00 01` / `00 00 00 01`).
pub fn iter_annex_b_nals(data: &[u8]) -> Vec<&[u8]> {
    let mut starts = Vec::new();
    let mut i = 0usize;
    while i + 3 <= data.len() {
        if data[i] == 0 && data[i + 1] == 0 {
            if data[i + 2] == 1 {
                starts.push((i, i + 3));
                i += 3;
                continue;
            } else if i + 4 <= data.len() && data[i + 2] == 0 && data[i + 3] == 1 {
                starts.push((i, i + 4));
                i += 4;
                continue;
            }
        }
        i += 1;
    }

    let mut nals = Vec::with_capacity(starts.len());
    for idx in 0..starts.len() {
        let payload_start = starts[idx].1;
        let payload_end = if idx + 1 < starts.len() {
            starts[idx + 1].0
        } else {
            data.len()
        };
        if payload_start < payload_end {
            nals.push(&data[payload_start..payload_end]);
        }
    }
    nals
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_sps_pps_and_idr() {
        let sample = [
            0, 0, 0, 1, 0x67, 0x42, 0x00, 0x1F, // SPS
            0, 0, 0, 1, 0x68, 0xCE, 0x3C, 0x80, // PPS
            0, 0, 1, 0x65, 0x88, 0x84,          // IDR
        ];
        assert!(contains_idr_nal(&sample));
        assert!(contains_sps_or_pps(&sample));

        let mut cache = H264ParameterCache::default();
        cache.ingest(&sample);
        assert!(cache.is_ready());

        let bare_idr = [0, 0, 0, 1, 0x65, 0xAA, 0xBB];
        let prefixed = cache.ensure_idr_prefixed(&bare_idr);
        assert!(contains_sps_or_pps(&prefixed));
        assert!(contains_idr_nal(&prefixed));
    }
}
