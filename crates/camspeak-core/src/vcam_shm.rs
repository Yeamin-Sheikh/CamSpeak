//! Lock-free shared-memory frame layout shared between `camspeak-pc` (writer, Session 1)
//! and `camspeak_vcam.dll` (reader, Windows FrameServer / Session 0 LOCAL SERVICE).
//!
//! Why file-backed shared memory in `C:\ProgramData\CamSpeak\vcam_frame.shm`:
//! - Creating `Global\` named mappings requires `SeCreateGlobalPrivilege` (admin rights).
//! - A file-backed mapping inside `%ProgramData%\CamSpeak\` with an ACL granting `LOCAL SERVICE`
//!   and `Users` read/write access crosses Session 1 <-> Session 0 cleanly without needing admin
//!   privileges every time the user launches CamSpeak.
//! - Triple-buffered NV12 slots + monotonic sequence counter prevent torn frames with zero locks.

use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};

pub const VCAM_SHM_MAGIC: u32 = 0x4353_5643; // "CSVC"
pub const VCAM_SHM_VERSION: u32 = 1;

pub const VCAM_MAX_WIDTH: usize = 1920;
pub const VCAM_MAX_HEIGHT: usize = 1080;
/// NV12 uses 1.5 bytes per pixel (Y plane = W*H, interleaved UV plane = W*H/2).
pub const VCAM_MAX_NV12_BYTES: usize = VCAM_MAX_WIDTH * VCAM_MAX_HEIGHT * 3 / 2;
pub const VCAM_SLOT_COUNT: usize = 3;

pub const VCAM_HEADER_SIZE: usize = 4096;
pub const VCAM_SLOT_STRIDE: usize = (VCAM_MAX_NV12_BYTES + 4095) & !4095;
pub const VCAM_TOTAL_SHM_SIZE: usize = VCAM_HEADER_SIZE + VCAM_SLOT_COUNT * VCAM_SLOT_STRIDE;

pub const VCAM_STATE_STANDBY: u32 = 0;
pub const VCAM_STATE_LIVE: u32 = 1;
pub const VCAM_STATE_PAUSED: u32 = 2;

/// Permanent CLSID for CamSpeak Windows 11 Virtual Camera COM activator:
/// `{8E4C92A1-6F14-4C89-A9D2-3B7E41C50A19}`
pub const VCAM_CLSID_STR: &str = "{8E4C92A1-6F14-4C89-A9D2-3B7E41C50A19}";
pub const VCAM_CLSID_U128: u128 = 0x8e4c92a1_6f14_4c89_a9d2_3b7e41c50a19;

pub const VCAM_FRIENDLY_NAME: &str = "CamSpeak Camera";
pub const VCAM_SHM_DIR: &str = r"C:\ProgramData\CamSpeak";
pub const VCAM_SHM_PATH: &str = r"C:\ProgramData\CamSpeak\vcam_frame.shm";

#[repr(C)]
pub struct VcamShmHeader {
    pub magic: u32,
    pub version: u32,
    /// Monotonically increasing frame sequence published by the PC producer.
    /// Active slot index is `(frame_seq % VCAM_SLOT_COUNT as u64)`.
    pub frame_seq: AtomicU64,
    /// Dimensions of the currently published NV12 frame inside the active slot.
    pub width: AtomicU32,
    pub height: AtomicU32,
    pub fps: AtomicU32,
    /// `VCAM_STATE_STANDBY` (0), `VCAM_STATE_LIVE` (1), or `VCAM_STATE_PAUSED` (2).
    pub state: AtomicU32,
    /// Producer wall-clock update timestamp in Unix epoch milliseconds.
    pub last_update_ms: AtomicU64,
    /// Active stream dimensions negotiated by Windows FrameServer (informational).
    pub negotiated_width: AtomicU32,
    pub negotiated_height: AtomicU32,
    /// Number of FrameServer MediaStream instances currently running.
    pub active_clients: AtomicU32,
    pub _reserved: [u32; 16],
}

impl VcamShmHeader {
    pub fn init_in_place(&mut self) {
        self.magic = VCAM_SHM_MAGIC;
        self.version = VCAM_SHM_VERSION;
        self.frame_seq.store(0, Ordering::Release);
        self.width.store(1280, Ordering::Release);
        self.height.store(720, Ordering::Release);
        self.fps.store(30, Ordering::Release);
        self.state.store(VCAM_STATE_STANDBY, Ordering::Release);
        self.last_update_ms.store(0, Ordering::Release);
        self.negotiated_width.store(1280, Ordering::Release);
        self.negotiated_height.store(720, Ordering::Release);
        self.active_clients.store(0, Ordering::Release);
    }

    pub fn is_valid(&self) -> bool {
        self.magic == VCAM_SHM_MAGIC && self.version == VCAM_SHM_VERSION
    }
}

/// Byte offset from the start of the mapped SHM buffer to NV12 slot `slot_idx`.
#[inline]
pub fn slot_offset(slot_idx: usize) -> usize {
    VCAM_HEADER_SIZE + (slot_idx % VCAM_SLOT_COUNT) * VCAM_SLOT_STRIDE
}

/// Renders a clean, minimal dark-slate standby/privacy frame directly in NV12 format
/// (with a crisp centered lens emblem so Zoom/Discord/OBS never show garbage or frozen frames).
pub fn render_standby_nv12(dst: &mut [u8], width: usize, height: usize, paused: bool) {
    let y_len = width * height;
    let uv_len = y_len / 2;
    if dst.len() < y_len + uv_len {
        return;
    }

    // Grounded neutral charcoal slate (Y=26, U=128, V=128) — zero neon glare.
    let bg_y: u8 = if paused { 22 } else { 26 };
    dst[..y_len].fill(bg_y);
    dst[y_len..y_len + uv_len].fill(128);

    // Draw a crisp subtle geometric camera-lens ring + center dot in the middle of the frame.
    let cx = (width / 2) as isize;
    let cy = (height / 2) as isize;
    let min_dim = width.min(height) as isize;
    let outer_r = min_dim / 7;
    let outer_r_in = outer_r - (min_dim / 90).max(3);
    let inner_r = min_dim / 19;
    let wave_r1 = outer_r + (min_dim / 26).max(8);
    let wave_r2 = wave_r1 + (min_dim / 95).max(3);

    let y_start = (cy - wave_r2 - 4).max(0) as usize;
    let y_end = (cy + wave_r2 + 4).min(height as isize) as usize;
    let x_start = (cx - wave_r2 - 4).max(0) as usize;
    let x_end = (cx + wave_r2 + 4).min(width as isize) as usize;

    // Accent color in BT.601 limited range:
    // Standby: fresh calm teal/emerald (R=16, G=185, B=129 -> Y~122, U~126, V~58)
    // Paused:  warm muted amber (R=217, G=119, B=6 -> Y~130, U~72, V~175)
    let (acc_y, acc_u, acc_v): (u8, u8, u8) = if paused {
        (134, 76, 172)
    } else {
        (126, 126, 62)
    };

    for py in y_start..y_end {
        let dy = py as isize - cy;
        let dy2 = dy * dy;
        let row = py * width;
        for px in x_start..x_end {
            let dx = px as isize - cx;
            let dist2 = dx * dx + dy2;

            let on_ring = dist2 <= outer_r * outer_r && dist2 >= outer_r_in * outer_r_in;
            let on_dot = dist2 <= inner_r * inner_r;
            // Right-side acoustic wave arc (minimal CamSpeak emblem signature)
            let on_arc = dx > outer_r / 2
                && dy.abs() * 2 <= dx * 2
                && dist2 <= wave_r2 * wave_r2
                && dist2 >= wave_r1 * wave_r1;

            if on_ring {
                dst[row + px] = 212; // crisp off-white ring
            } else if on_dot || on_arc {
                dst[row + px] = acc_y;
                if (py & 1) == 0 && (px & 1) == 0 {
                    let uv_idx = y_len + (py / 2) * width + px;
                    if uv_idx + 1 < y_len + uv_len {
                        dst[uv_idx] = acc_u;
                        dst[uv_idx + 1] = acc_v;
                    }
                }
            }
        }
    }
}

/// Scales/letterboxes a source NV12 image (`src_w x src_h`) into a target NV12 buffer (`dst_w x dst_h`)
/// while preserving aspect ratio (so portrait phone feeds never look stretched in landscape Zoom/OBS!).
pub fn blit_nv12_aspect_fit(
    src: &[u8],
    src_w: usize,
    src_h: usize,
    dst: &mut [u8],
    dst_w: usize,
    dst_h: usize,
) {
    let src_y_len = src_w * src_h;
    let dst_y_len = dst_w * dst_h;
    if src_w == 0
        || src_h == 0
        || dst_w == 0
        || dst_h == 0
        || src.len() < src_y_len + src_y_len / 2
        || dst.len() < dst_y_len + dst_y_len / 2
    {
        return;
    }

    // Fast path: identical dimensions -> single direct memcpy!
    if src_w == dst_w && src_h == dst_h {
        dst[..dst_y_len + dst_y_len / 2].copy_from_slice(&src[..src_y_len + src_y_len / 2]);
        return;
    }

    // Fill letterbox matte with deep neutral black-slate (Y=16, UV=128)
    dst[..dst_y_len].fill(16);
    dst[dst_y_len..dst_y_len + dst_y_len / 2].fill(128);

    // Compute aspect-preserving target rectangle aligned to even pixel boundaries (required for NV12 4:2:0)
    let scale_x = dst_w as f64 / src_w as f64;
    let scale_y = dst_h as f64 / src_h as f64;
    let scale = scale_x.min(scale_y);

    let fit_w = (((src_w as f64 * scale).round() as usize) & !1).clamp(2, dst_w);
    let fit_h = (((src_h as f64 * scale).round() as usize) & !1).clamp(2, dst_h);
    let off_x = ((dst_w - fit_w) / 2) & !1;
    let off_y = ((dst_h - fit_h) / 2) & !1;

    // Fast fixed-point bilinear Y plane interpolation (8 fractional bits) so thin screen-share
    // text strokes stay crisp and legible instead of dropping pixels like nearest-neighbor.
    let x_step = if fit_w > 1 {
        (((src_w - 1) as u64) << 8) / ((fit_w - 1) as u64)
    } else {
        0
    };
    let y_step = if fit_h > 1 {
        (((src_h - 1) as u64) << 8) / ((fit_h - 1) as u64)
    } else {
        0
    };
    let max_sx = src_w - 1;
    let max_sy = src_h - 1;

    for y in 0..fit_h {
        let fy = (y as u64) * y_step;
        let sy0 = (fy >> 8) as usize;
        let sy1 = (sy0 + 1).min(max_sy);
        let wy = (fy & 0xFF) as u32;
        let wy_inv = 256 - wy;
        let row0 = sy0 * src_w;
        let row1 = sy1 * src_w;
        let d_row = (off_y + y) * dst_w + off_x;

        for x in 0..fit_w {
            let fx = (x as u64) * x_step;
            let sx0 = (fx >> 8) as usize;
            let sx1 = (sx0 + 1).min(max_sx);
            let wx = (fx & 0xFF) as u32;
            let wx_inv = 256 - wx;

            let p00 = src[row0 + sx0] as u32;
            let p10 = src[row0 + sx1] as u32;
            let p01 = src[row1 + sx0] as u32;
            let p11 = src[row1 + sx1] as u32;

            let top = p00 * wx_inv + p10 * wx;
            let bot = p01 * wx_inv + p11 * wx;
            let val = (top * wy_inv + bot * wy + 32768) >> 16;
            dst[d_row + x] = val as u8;
        }
    }

    // Bilinear interleaved UV plane interpolation (half width in UV pairs, half height)
    let fit_uv_h = fit_h / 2;
    let fit_uv_w = fit_w / 2;
    let src_uv_h = (src_h / 2).max(1);
    let src_uv_w = (src_w / 2).max(1);
    let dst_uv_off_y = off_y / 2;
    let ux_step = if fit_uv_w > 1 {
        (((src_uv_w - 1) as u64) << 8) / ((fit_uv_w - 1) as u64)
    } else {
        0
    };
    let uy_step = if fit_uv_h > 1 {
        (((src_uv_h - 1) as u64) << 8) / ((fit_uv_h - 1) as u64)
    } else {
        0
    };
    let max_sux = src_uv_w - 1;
    let max_suy = src_uv_h - 1;

    for uy in 0..fit_uv_h {
        let fuy = (uy as u64) * uy_step;
        let suy0 = (fuy >> 8) as usize;
        let suy1 = (suy0 + 1).min(max_suy);
        let wy = (fuy & 0xFF) as u32;
        let wy_inv = 256 - wy;
        let row0 = src_y_len + suy0 * src_w;
        let row1 = src_y_len + suy1 * src_w;
        let d_row = dst_y_len + (dst_uv_off_y + uy) * dst_w + off_x;

        for ux in 0..fit_uv_w {
            let fux = (ux as u64) * ux_step;
            let sux0 = ((fux >> 8) as usize) * 2;
            let sux1 = (((fux >> 8) as usize + 1).min(max_sux)) * 2;
            let wx = (fux & 0xFF) as u32;
            let wx_inv = 256 - wx;

            let u00 = src[row0 + sux0] as u32;
            let u10 = src[row0 + sux1] as u32;
            let u01 = src[row1 + sux0] as u32;
            let u11 = src[row1 + sux1] as u32;
            let u_val = ((u00 * wx_inv + u10 * wx) * wy_inv
                + (u01 * wx_inv + u11 * wx) * wy
                + 32768)
                >> 16;

            let v00 = src[row0 + sux0 + 1] as u32;
            let v10 = src[row0 + sux1 + 1] as u32;
            let v01 = src[row1 + sux0 + 1] as u32;
            let v11 = src[row1 + sux1 + 1] as u32;
            let v_val = ((v00 * wx_inv + v10 * wx) * wy_inv
                + (v01 * wx_inv + v11 * wx) * wy
                + 32768)
                >> 16;

            let dx = ux * 2;
            dst[d_row + dx] = u_val as u8;
            dst[d_row + dx + 1] = v_val as u8;
        }
    }
}

/// Flips an NV12 frame horizontally in-place (mirrors both Y luminance rows and interleaved UV pairs).
pub fn flip_nv12_horizontal(nv12: &mut [u8], width: usize, height: usize) {
    let y_len = width * height;
    if width < 2 || height < 2 || nv12.len() < y_len + y_len / 2 {
        return;
    }
    // Reverse each Y row
    for row in 0..height {
        let start = row * width;
        nv12[start..start + width].reverse();
    }
    // Reverse UV pairs (2 bytes per chroma sample, keeping U before V)
    let uv_pairs = width / 2;
    for row in 0..(height / 2) {
        let start = y_len + row * width;
        let line = &mut nv12[start..start + width];
        for i in 0..(uv_pairs / 2) {
            let left = i * 2;
            let right = (uv_pairs - 1 - i) * 2;
            line.swap(left, right);
            line.swap(left + 1, right + 1);
        }
    }
}

/// Converts NV12 (`width x height`) to BGRA/RGB32 (`width * height * 4` bytes) for legacy RGB32 Media Foundation clients
/// or preview rendering. Uses fast integer BT.601 conversion.
pub fn nv12_to_bgra(nv12: &[u8], width: usize, height: usize, dst_bgra: &mut [u8]) {
    let y_len = width * height;
    if nv12.len() < y_len + y_len / 2 || dst_bgra.len() < y_len * 4 {
        return;
    }
    let y_plane = &nv12[..y_len];
    let uv_plane = &nv12[y_len..y_len + y_len / 2];

    for py in 0..height {
        let y_row = py * width;
        let uv_row = (py / 2) * width;
        let dst_row = y_row * 4;
        for px in 0..width {
            let y_val = (y_plane[y_row + px] as i32 - 16).max(0);
            let uv_idx = uv_row + (px & !1);
            let u_val = uv_plane[uv_idx] as i32 - 128;
            let v_val = uv_plane[uv_idx + 1] as i32 - 128;

            let c = 298 * y_val;
            let r = ((c + 409 * v_val + 128) >> 8).clamp(0, 255) as u8;
            let g = ((c - 100 * u_val - 208 * v_val + 128) >> 8).clamp(0, 255) as u8;
            let b = ((c + 516 * u_val + 128) >> 8).clamp(0, 255) as u8;

            let o = dst_row + px * 4;
            dst_bgra[o] = b;
            dst_bgra[o + 1] = g;
            dst_bgra[o + 2] = r;
            dst_bgra[o + 3] = 255;
        }
    }
}

/// Converts NV12 (`width x height`) to tightly packed RGB24 (`width * height * 3`) for JPEG preview encoding.
pub fn nv12_to_rgb24(nv12: &[u8], width: usize, height: usize, dst_rgb: &mut [u8]) {
    let y_len = width * height;
    if nv12.len() < y_len + y_len / 2 || dst_rgb.len() < y_len * 3 {
        return;
    }
    let y_plane = &nv12[..y_len];
    let uv_plane = &nv12[y_len..y_len + y_len / 2];

    for py in 0..height {
        let y_row = py * width;
        let uv_row = (py / 2) * width;
        let dst_row = y_row * 3;
        for px in 0..width {
            let y_val = (y_plane[y_row + px] as i32 - 16).max(0);
            let uv_idx = uv_row + (px & !1);
            let u_val = uv_plane[uv_idx] as i32 - 128;
            let v_val = uv_plane[uv_idx + 1] as i32 - 128;

            let c = 298 * y_val;
            let r = ((c + 409 * v_val + 128) >> 8).clamp(0, 255) as u8;
            let g = ((c - 100 * u_val - 208 * v_val + 128) >> 8).clamp(0, 255) as u8;
            let b = ((c + 516 * u_val + 128) >> 8).clamp(0, 255) as u8;

            let o = dst_row + px * 3;
            dst_rgb[o] = r;
            dst_rgb[o + 1] = g;
            dst_rgb[o + 2] = b;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn standby_and_blit_preserve_bounds() {
        let w = 320;
        let h = 240;
        let mut src = vec![0u8; w * h * 3 / 2];
        render_standby_nv12(&mut src, w, h, false);

        let mut dst = vec![0u8; 640 * 360 * 3 / 2];
        blit_nv12_aspect_fit(&src, w, h, &mut dst, 640, 360);

        let mut bgra = vec![0u8; 640 * 360 * 4];
        nv12_to_bgra(&dst, 640, 360, &mut bgra);
        assert_eq!(bgra[3], 255);
    }
}
