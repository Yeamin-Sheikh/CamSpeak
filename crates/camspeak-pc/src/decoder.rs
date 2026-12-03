//! Native Windows Media Foundation H.264 Annex-B -> NV12 low-latency video decoder.
//!
//! Why Media Foundation `CLSID_CMSH264DecoderMFT`:
//! - Built into Windows 11 with zero third-party DLL dependencies.
//! - Supports Baseline, Main, and High Profile H.264 emitted by any Android hardware encoder.
//! - Outputs NV12 directly (same format expected by `camspeak_vcam.dll` and Windows FrameServer).
//! - Explicitly crops coded 16px macroblock height (e.g. 1920x1088) down to display aperture
//!   (1920x1080) so there is never a green bar at the bottom of 1080p video.

use camspeak_core::error::{CamSpeakError, Result};
use camspeak_core::video::H264ParameterCache;
use std::ptr;
use windows::Win32::Media::MediaFoundation::{
    CLSID_MSH264DecoderMFT, IMF2DBuffer, IMFMediaBuffer, IMFMediaType, IMFSample, IMFTransform,
    MF_E_NOTACCEPTING, MF_E_TRANSFORM_NEED_MORE_INPUT, MF_E_TRANSFORM_STREAM_CHANGE,
    MF_MT_DEFAULT_STRIDE, MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE,
    MF_MT_MAJOR_TYPE, MF_MT_MINIMUM_DISPLAY_APERTURE, MF_MT_SUBTYPE, MFCreateMediaType,
    MFCreateMemoryBuffer, MFCreateSample, MFMediaType_Video, MFT_MESSAGE_COMMAND_FLUSH,
    MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, MFT_MESSAGE_NOTIFY_START_OF_STREAM,
    MFT_OUTPUT_DATA_BUFFER, MFVideoArea, MFVideoFormat_H264, MFVideoFormat_NV12,
    MFVideoInterlace_Progressive,
};
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance};
use windows_core::{GUID, Interface};

/// CODECAPI_AVLowLatencyMode (`{9C27891A-ED7A-40E1-88E8-B22727A024EE}`) forces single-frame
/// decoding without B-frame reorder delay.
const CODECAPI_AV_LOW_LATENCY_MODE: GUID =
    GUID::from_u128(0x9C27891A_ED7A_40E1_88E8_B22727A024EE);

#[inline]
fn pack_u32_pair(hi: u32, lo: u32) -> u64 {
    ((hi as u64) << 32) | (lo as u64)
}

#[inline]
fn unpack_u32_pair(packed: u64) -> (u32, u32) {
    ((packed >> 32) as u32, (packed & 0xFFFF_FFFF) as u32)
}

pub struct DecodedFrame {
    pub width: usize,
    pub height: usize,
    /// Tightly packed NV12 (`width * height * 3 / 2` bytes).
    pub nv12: Vec<u8>,
}

pub struct H264Decoder {
    mft: IMFTransform,
    param_cache: H264ParameterCache,
    input_width: u32,
    input_height: u32,
    input_fps: u32,
    out_coded_w: usize,
    out_coded_h: usize,
    out_display_w: usize,
    out_display_h: usize,
    out_stride: usize,
    out_sample_size: usize,
    needs_keyframe: bool,
    last_sps_pps: Vec<u8>,
}

impl H264Decoder {
    pub fn new(width: u32, height: u32, fps: u32) -> Result<Self> {
        unsafe {
            let mft: IMFTransform =
                CoCreateInstance(&CLSID_MSH264DecoderMFT, None, CLSCTX_INPROC_SERVER).map_err(
                    |e| {
                        CamSpeakError::video_decoder_error(&format!(
                            "CoCreateInstance(CMSH264DecoderMFT) failed: {e}"
                        ))
                    },
                )?;

            // Request low-latency decode mode if supported by the MFT attribute store.
            if let Ok(attrs) = mft.GetAttributes() {
                let _ = attrs.SetUINT32(&CODECAPI_AV_LOW_LATENCY_MODE, 1);
            }

            let mut dec = Self {
                mft,
                param_cache: H264ParameterCache::default(),
                input_width: width.max(320),
                input_height: height.max(240),
                input_fps: fps.clamp(15, 60),
                out_coded_w: width.max(320) as usize,
                out_coded_h: height.max(240) as usize,
                out_display_w: width.max(320) as usize,
                out_display_h: height.max(240) as usize,
                out_stride: width.max(320) as usize,
                out_sample_size: (width.max(320) as usize) * (height.max(240) as usize) * 3 / 2,
                needs_keyframe: true,
                last_sps_pps: Vec::new(),
            };
            dec.configure_types()?;
            Ok(dec)
        }
    }

    pub fn update_config(&mut self, width: u32, height: u32, fps: u32, sps_pps: &[u8]) -> Result<()> {
        if !sps_pps.is_empty() {
            self.param_cache.ingest(sps_pps);
        }
        let dims_changed =
            width != self.input_width || height != self.input_height || fps != self.input_fps;
        let codec_changed = !sps_pps.is_empty() && sps_pps != self.last_sps_pps.as_slice();
        if !sps_pps.is_empty() {
            self.last_sps_pps.clear();
            self.last_sps_pps.extend_from_slice(sps_pps);
        }
        if dims_changed {
            self.input_width = width.max(320);
            self.input_height = height.max(240);
            self.input_fps = fps.clamp(15, 60);
            unsafe {
                let _ = self.mft.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
                self.configure_types()?;
            }
            self.needs_keyframe = true;
        } else if codec_changed {
            // Switching between two 1280x720 encoders (e.g. Camera -> Screen Share) changes SPS/PPS;
            // flush MFT reference frames so decoding resumes cleanly on the next IDR frame.
            unsafe {
                let _ = self.mft.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
            }
            self.needs_keyframe = true;
        }
        Ok(())
    }

    unsafe fn configure_types(&mut self) -> Result<()> {
        let in_type = MFCreateMediaType().map_err(|e| {
            CamSpeakError::video_decoder_error(&format!("MFCreateMediaType(input) failed: {e}"))
        })?;
        in_type
            .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
            .and_then(|_| in_type.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264))
            .and_then(|_| {
                in_type.SetUINT64(
                    &MF_MT_FRAME_SIZE,
                    pack_u32_pair(self.input_width, self.input_height),
                )
            })
            .and_then(|_| {
                in_type.SetUINT64(&MF_MT_FRAME_RATE, pack_u32_pair(self.input_fps, 1))
            })
            .and_then(|_| {
                in_type.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)
            })
            .map_err(|e| {
                CamSpeakError::video_decoder_error(&format!("configure H264 input type failed: {e}"))
            })?;

        self.mft.SetInputType(0, &in_type, 0).map_err(|e| {
            CamSpeakError::video_decoder_error(&format!("MFT SetInputType(H264) failed: {e}"))
        })?;

        self.select_nv12_output_type()?;

        let _ = self
            .mft
            .ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0);
        let _ = self
            .mft
            .ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);
        Ok(())
    }

    unsafe fn select_nv12_output_type(&mut self) -> Result<()> {
        let mut idx = 0u32;
        let mut chosen: Option<IMFMediaType> = None;
        while let Ok(mt) = self.mft.GetOutputAvailableType(0, idx) {
            if let Ok(sub) = mt.GetGUID(&MF_MT_SUBTYPE) {
                if sub == MFVideoFormat_NV12 {
                    chosen = Some(mt);
                    break;
                }
            }
            idx += 1;
        }
        let mt = chosen.ok_or_else(|| {
            CamSpeakError::video_decoder_error("H264 MFT does not expose NV12 output subtype")
        })?;
        self.mft.SetOutputType(0, &mt, 0).map_err(|e| {
            CamSpeakError::video_decoder_error(&format!("MFT SetOutputType(NV12) failed: {e}"))
        })?;

        // Refresh active dimensions, stride, and display aperture from negotiated output type.
        let cur = self.mft.GetOutputCurrentType(0).unwrap_or(mt);
        if let Ok(size) = cur.GetUINT64(&MF_MT_FRAME_SIZE) {
            let (w, h) = unpack_u32_pair(size);
            if w > 0 && h > 0 {
                self.out_coded_w = w as usize;
                self.out_coded_h = h as usize;
                self.out_display_w = w as usize;
                self.out_display_h = h as usize;
            }
        }
        // Check display aperture (handles 1920x1088 -> 1920x1080 cleanly!)
        let mut area_bytes = [0u8; std::mem::size_of::<MFVideoArea>()];
        if cur
            .GetBlob(&MF_MT_MINIMUM_DISPLAY_APERTURE, &mut area_bytes, None)
            .is_ok()
        {
            let area: MFVideoArea = ptr::read_unaligned(area_bytes.as_ptr() as *const MFVideoArea);
            if area.Area.cx > 0 && area.Area.cy > 0 {
                self.out_display_w = (area.Area.cx as usize).min(self.out_coded_w);
                self.out_display_h = (area.Area.cy as usize).min(self.out_coded_h);
            }
        }
        self.out_stride = cur
            .GetUINT32(&MF_MT_DEFAULT_STRIDE)
            .map(|s| (s as i32).unsigned_abs() as usize)
            .unwrap_or(self.out_coded_w)
            .max(self.out_display_w);

        let info = self.mft.GetOutputStreamInfo(0).ok();
        let min_buf = self.out_stride * self.out_coded_h * 3 / 2;
        self.out_sample_size = info
            .map(|i| (i.cbSize as usize).max(min_buf))
            .unwrap_or(min_buf);
        Ok(())
    }

    /// Feeds one Annex-B H.264 access unit and returns any decoded NV12 frame(s).
    pub fn decode_annex_b(&mut self, annex_b: &[u8], pts_us: u64) -> Result<Vec<DecodedFrame>> {
        if annex_b.is_empty() {
            return Ok(Vec::new());
        }
        self.param_cache.ingest(annex_b);

        // Wait cleanly for an IDR keyframe after startup or resolution switch so we never emit corrupt frames.
        let is_idr = camspeak_core::video::contains_idr_nal(annex_b);
        if self.needs_keyframe {
            if !is_idr {
                return Ok(Vec::new());
            }
            self.needs_keyframe = false;
        }

        let payload = self.param_cache.ensure_idr_prefixed(annex_b);

        unsafe {
            let sample = MFCreateSample().map_err(|e| {
                CamSpeakError::video_decoder_error(&format!("MFCreateSample failed: {e}"))
            })?;
            let buffer = MFCreateMemoryBuffer(payload.len() as u32).map_err(|e| {
                CamSpeakError::video_decoder_error(&format!("MFCreateMemoryBuffer failed: {e}"))
            })?;
            let mut ptr_dst: *mut u8 = ptr::null_mut();
            buffer.Lock(&mut ptr_dst, None, None).map_err(|e| {
                CamSpeakError::video_decoder_error(&format!("input buffer Lock failed: {e}"))
            })?;
            ptr::copy_nonoverlapping(payload.as_ptr(), ptr_dst, payload.len());
            buffer.Unlock().map_err(|e| {
                CamSpeakError::video_decoder_error(&format!("input buffer Unlock failed: {e}"))
            })?;
            buffer.SetCurrentLength(payload.len() as u32).map_err(|e| {
                CamSpeakError::video_decoder_error(&format!("SetCurrentLength failed: {e}"))
            })?;
            sample.AddBuffer(&buffer).map_err(|e| {
                CamSpeakError::video_decoder_error(&format!("AddBuffer failed: {e}"))
            })?;
            // Media Foundation timestamps are in 100-nanosecond ticks.
            let _ = sample.SetSampleTime((pts_us as i64).saturating_mul(10));

            let mut frames = Vec::new();
            match self.mft.ProcessInput(0, &sample, 0) {
                Ok(()) => {}
                Err(e) if e.code() == MF_E_NOTACCEPTING => {
                    // Drain pending output first, then retry input once.
                    self.drain_outputs(&mut frames)?;
                    self.mft.ProcessInput(0, &sample, 0).map_err(|e2| {
                        CamSpeakError::video_decoder_error(&format!(
                            "ProcessInput retry failed: {e2}"
                        ))
                    })?;
                }
                Err(e) => {
                    return Err(CamSpeakError::video_decoder_error(&format!(
                        "ProcessInput failed: {e}"
                    )));
                }
            }

            self.drain_outputs(&mut frames)?;
            Ok(frames)
        }
    }

    unsafe fn drain_outputs(&mut self, out: &mut Vec<DecodedFrame>) -> Result<()> {
        for _ in 0..8 {
            let out_sample = MFCreateSample().map_err(|e| {
                CamSpeakError::video_decoder_error(&format!("MFCreateSample(out) failed: {e}"))
            })?;
            let out_buf = MFCreateMemoryBuffer(self.out_sample_size as u32).map_err(|e| {
                CamSpeakError::video_decoder_error(&format!(
                    "MFCreateMemoryBuffer(out) failed: {e}"
                ))
            })?;
            out_sample.AddBuffer(&out_buf).map_err(|e| {
                CamSpeakError::video_decoder_error(&format!("AddBuffer(out) failed: {e}"))
            })?;

            let mut buffers = [MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: 0,
                pSample: std::mem::ManuallyDrop::new(Some(out_sample)),
                dwStatus: 0,
                pEvents: std::mem::ManuallyDrop::new(None),
            }];
            let mut status = 0u32;

            let res = self.mft.ProcessOutput(0, &mut buffers, &mut status);
            let taken_sample = std::mem::ManuallyDrop::take(&mut buffers[0].pSample);
            let _taken_events = std::mem::ManuallyDrop::take(&mut buffers[0].pEvents);

            match res {
                Ok(()) => {
                    if let Some(sample) = taken_sample {
                        if let Some(frame) = self.extract_nv12(&sample) {
                            out.push(frame);
                        }
                    }
                }
                Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => {
                    break;
                }
                Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                    self.select_nv12_output_type()?;
                    continue;
                }
                Err(e) => {
                    return Err(CamSpeakError::video_decoder_error(&format!(
                        "ProcessOutput failed: {e}"
                    )));
                }
            }
        }
        Ok(())
    }

    unsafe fn extract_nv12(&self, sample: &IMFSample) -> Option<DecodedFrame> {
        let buf: IMFMediaBuffer = sample.ConvertToContiguousBuffer().ok()?;
        let disp_w = self.out_display_w & !1;
        let disp_h = self.out_display_h & !1;
        let coded_h = self.out_coded_h;
        if disp_w < 16 || disp_h < 16 {
            return None;
        }

        let mut nv12 = vec![0u8; disp_w * disp_h * 3 / 2];

        // Prefer IMF2DBuffer when available so we read the exact hardware pitch cleanly.
        if let Ok(buf2d) = buf.cast::<IMF2DBuffer>() {
            let mut scan0: *mut u8 = ptr::null_mut();
            let mut pitch: i32 = 0;
            if buf2d.Lock2D(&mut scan0, &mut pitch).is_ok() && !scan0.is_null() {
                let stride = pitch.unsigned_abs() as usize;
                if stride >= disp_w {
                    for y in 0..disp_h {
                        let src = scan0.add(y * stride);
                        ptr::copy_nonoverlapping(src, nv12.as_mut_ptr().add(y * disp_w), disp_w);
                    }
                    let uv_dst_off = disp_w * disp_h;
                    let uv_src_base = scan0.add(coded_h * stride);
                    for uy in 0..(disp_h / 2) {
                        let src = uv_src_base.add(uy * stride);
                        ptr::copy_nonoverlapping(
                            src,
                            nv12.as_mut_ptr().add(uv_dst_off + uy * disp_w),
                            disp_w,
                        );
                    }
                }
                let _ = buf2d.Unlock2D();
                return Some(DecodedFrame {
                    width: disp_w,
                    height: disp_h,
                    nv12,
                });
            }
        }

        let mut raw_ptr: *mut u8 = ptr::null_mut();
        let mut cur_len: u32 = 0;
        buf.Lock(&mut raw_ptr, None, Some(&mut cur_len)).ok()?;
        let total = cur_len as usize;
        let stride = self.out_stride.max(disp_w);
        let needed_coded = stride * (coded_h + disp_h / 2);
        if !raw_ptr.is_null() && total >= needed_coded {
            for y in 0..disp_h {
                ptr::copy_nonoverlapping(
                    raw_ptr.add(y * stride),
                    nv12.as_mut_ptr().add(y * disp_w),
                    disp_w,
                );
            }
            let uv_dst_off = disp_w * disp_h;
            let uv_src_base = raw_ptr.add(coded_h * stride);
            for uy in 0..(disp_h / 2) {
                ptr::copy_nonoverlapping(
                    uv_src_base.add(uy * stride),
                    nv12.as_mut_ptr().add(uv_dst_off + uy * disp_w),
                    disp_w,
                );
            }
        } else if !raw_ptr.is_null() && total >= disp_w * disp_h * 3 / 2 {
            // Fallback for tightly packed buffer with display height == coded height.
            ptr::copy_nonoverlapping(raw_ptr, nv12.as_mut_ptr(), disp_w * disp_h * 3 / 2);
        }
        let _ = buf.Unlock();
        Some(DecodedFrame {
            width: disp_w,
            height: disp_h,
            nv12,
        })
    }
}

/// Rotates an NV12 frame by 0, 90, 180, or 270 degrees clockwise (fast integer coordinate remap).
pub fn rotate_nv12(src: &[u8], width: usize, height: usize, degrees: u16) -> (usize, usize, Vec<u8>) {
    let deg = (degrees / 90) * 90 % 360;
    if deg == 0 {
        return (width, height, src.to_vec());
    }
    let src_y_len = width * height;
    if src.len() < src_y_len + src_y_len / 2 {
        return (width, height, src.to_vec());
    }
    let (out_w, out_h) = if deg == 90 || deg == 270 {
        (height, width)
    } else {
        (width, height)
    };
    let out_y_len = out_w * out_h;
    let mut dst = vec![0u8; out_y_len + out_y_len / 2];

    match deg {
        90 => {
            for y in 0..height {
                let s_row = y * width;
                let dx = height - 1 - y;
                for x in 0..width {
                    dst[x * out_w + dx] = src[s_row + x];
                }
            }
            let src_uv_h = height / 2;
            let src_uv_w = width / 2;
            for uy in 0..src_uv_h {
                let s_row = src_y_len + uy * width;
                let dux = src_uv_h - 1 - uy;
                for ux in 0..src_uv_w {
                    let s_idx = s_row + ux * 2;
                    let d_idx = out_y_len + ux * out_w + dux * 2;
                    dst[d_idx] = src[s_idx];
                    dst[d_idx + 1] = src[s_idx + 1];
                }
            }
        }
        180 => {
            for y in 0..height {
                let s_row = y * width;
                let d_row = (height - 1 - y) * width;
                for x in 0..width {
                    dst[d_row + (width - 1 - x)] = src[s_row + x];
                }
            }
            let uv_h = height / 2;
            let uv_w = width / 2;
            for uy in 0..uv_h {
                let s_row = src_y_len + uy * width;
                let d_row = out_y_len + (uv_h - 1 - uy) * width;
                for ux in 0..uv_w {
                    let s_idx = s_row + ux * 2;
                    let d_idx = d_row + (uv_w - 1 - ux) * 2;
                    dst[d_idx] = src[s_idx];
                    dst[d_idx + 1] = src[s_idx + 1];
                }
            }
        }
        270 => {
            for y in 0..height {
                let s_row = y * width;
                for x in 0..width {
                    let dy = width - 1 - x;
                    dst[dy * out_w + y] = src[s_row + x];
                }
            }
            let src_uv_h = height / 2;
            let src_uv_w = width / 2;
            for uy in 0..src_uv_h {
                let s_row = src_y_len + uy * width;
                for ux in 0..src_uv_w {
                    let duy = src_uv_w - 1 - ux;
                    let s_idx = s_row + ux * 2;
                    let d_idx = out_y_len + duy * out_w + uy * 2;
                    dst[d_idx] = src[s_idx];
                    dst[d_idx + 1] = src[s_idx + 1];
                }
            }
        }
        _ => {}
    }

    (out_w, out_h, dst)
}
