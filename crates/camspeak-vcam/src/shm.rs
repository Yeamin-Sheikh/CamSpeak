//! Cross-session shared-memory reader + ACL bootstrapper for `camspeak_vcam.dll`.
//!
//! Windows Camera FrameServer (`CamSvc`) loads this DLL inside Session 0 under
//! `NT AUTHORITY\LOCAL SERVICE`, while `camspeak-pc.exe` runs in the interactive user session.
//! Using a file-backed mapping at `C:\ProgramData\CamSpeak\vcam_frame.shm` with an explicit
//! DACL granting `LOCAL SERVICE` and `BUILTIN\Users` read/write access lets both processes
//! exchange 1080p NV12 frames lock-free without needing admin privileges at runtime.

use camspeak_core::vcam_shm::{
    VCAM_MAX_HEIGHT, VCAM_MAX_NV12_BYTES, VCAM_MAX_WIDTH, VCAM_SHM_DIR,
    VCAM_SHM_PATH, VCAM_SLOT_COUNT, VCAM_STATE_LIVE, VCAM_STATE_PAUSED, VCAM_TOTAL_SHM_SIZE,
    VcamShmHeader, blit_nv12_aspect_fit, render_standby_nv12, slot_offset,
};
use std::ptr;
use std::sync::atomic::Ordering;
use std::time::{SystemTime, UNIX_EPOCH};
use windows::Win32::Foundation::{CloseHandle, GENERIC_READ, GENERIC_WRITE, HANDLE, INVALID_HANDLE_VALUE, LocalFree, HLOCAL};
use windows::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1, SE_FILE_OBJECT,
    SetNamedSecurityInfoW,
};
use windows::Win32::Security::{
    DACL_SECURITY_INFORMATION, GetSecurityDescriptorDacl, PSECURITY_DESCRIPTOR,
};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
    OPEN_ALWAYS, OPEN_EXISTING, SetEndOfFile, SetFilePointerEx, FILE_BEGIN,
};
use windows::Win32::System::Memory::{
    CreateFileMappingW, FILE_MAP_ALL_ACCESS, MEMORY_MAPPED_VIEW_ADDRESS, MapViewOfFile,
    PAGE_READWRITE, UnmapViewOfFile,
};
use windows::core::{HSTRING, PCWSTR, PWSTR};

/// Stale threshold: if the PC producer has not pushed a frame for 2.5 seconds,
/// render the clean CamSpeak standby slate instead of a frozen frame.
const STALE_FRAME_MS: u64 = 2500;

/// SDDL granting SYSTEM + Administrators Full Control, and LOCAL SERVICE + Builtin Users Read/Write.
const SHM_SDDL: &str = "D:(A;OICI;GA;;;SY)(A;OICI;GA;;;BA)(A;OICI;GRGW;;;LS)(A;OICI;GRGW;;;BU)";

/// Creates `C:\ProgramData\CamSpeak` and `vcam_frame.shm`, initializes its header, and sets
/// cross-session `LOCAL SERVICE` + `Users` ACLs. Called once during elevated `DllRegisterServer`.
pub fn ensure_shm_file_with_acl() -> Result<(), String> {
    std::fs::create_dir_all(VCAM_SHM_DIR)
        .map_err(|e| format!("failed to create {VCAM_SHM_DIR}: {e}"))?;
    apply_sddl_to_path(VCAM_SHM_DIR)?;

    unsafe {
        let path_w = HSTRING::from(VCAM_SHM_PATH);
        let h_file = CreateFileW(
            PCWSTR(path_w.as_ptr()),
            GENERIC_READ.0 | GENERIC_WRITE.0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            None,
            OPEN_ALWAYS,
            FILE_ATTRIBUTE_NORMAL,
            HANDLE::default(),
        )
        .map_err(|e| format!("CreateFileW({VCAM_SHM_PATH}) failed: {e}"))?;

        if h_file == INVALID_HANDLE_VALUE {
            return Err("CreateFileW returned INVALID_HANDLE_VALUE".to_string());
        }

        let res = (|| -> Result<(), String> {
            SetFilePointerEx(h_file, VCAM_TOTAL_SHM_SIZE as i64, None, FILE_BEGIN)
                .map_err(|e| format!("SetFilePointerEx failed: {e}"))?;
            SetEndOfFile(h_file).map_err(|e| format!("SetEndOfFile failed: {e}"))?;

            let h_map = CreateFileMappingW(
                h_file,
                None,
                PAGE_READWRITE,
                0,
                VCAM_TOTAL_SHM_SIZE as u32,
                PCWSTR::null(),
            )
            .map_err(|e| format!("CreateFileMappingW failed: {e}"))?;

            let view = MapViewOfFile(h_map, FILE_MAP_ALL_ACCESS, 0, 0, VCAM_TOTAL_SHM_SIZE);
            if !view.Value.is_null() {
                let hdr = &mut *(view.Value as *mut VcamShmHeader);
                if !hdr.is_valid() {
                    hdr.init_in_place();
                }
                let _ = UnmapViewOfFile(view);
            }
            let _ = CloseHandle(h_map);
            Ok(())
        })();

        let _ = CloseHandle(h_file);
        res?;
    }

    apply_sddl_to_path(VCAM_SHM_PATH)?;
    Ok(())
}

fn apply_sddl_to_path(path: &str) -> Result<(), String> {
    unsafe {
        let sddl_w = HSTRING::from(SHM_SDDL);
        let mut sd = PSECURITY_DESCRIPTOR::default();
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            PCWSTR(sddl_w.as_ptr()),
            SDDL_REVISION_1,
            &mut sd,
            None,
        )
        .map_err(|e| format!("ConvertStringSecurityDescriptor failed: {e}"))?;

        let mut dacl_present = windows::Win32::Foundation::BOOL(0);
        let mut dacl = ptr::null_mut();
        let mut dacl_defaulted = windows::Win32::Foundation::BOOL(0);
        let dacl_ok = GetSecurityDescriptorDacl(sd, &mut dacl_present, &mut dacl, &mut dacl_defaulted);

        let result = if dacl_ok.is_ok() && dacl_present.as_bool() {
            let mut path_buf: Vec<u16> = path.encode_utf16().chain(std::iter::once(0)).collect();
            let err = SetNamedSecurityInfoW(
                PWSTR(path_buf.as_mut_ptr()),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION,
                None,
                None,
                Some(dacl),
                None,
            );
            if err.0 == 0 {
                Ok(())
            } else {
                Err(format!("SetNamedSecurityInfoW({path}) returned win32={}", err.0))
            }
        } else {
            Err("GetSecurityDescriptorDacl failed".to_string())
        };

        let _ = LocalFree(HLOCAL(sd.0));
        result
    }
}

/// Active read-write mapping held by a `MediaStream` inside Windows FrameServer.
pub struct ShmReader {
    h_file: HANDLE,
    h_map: HANDLE,
    view: MEMORY_MAPPED_VIEW_ADDRESS,
    scratch: Vec<u8>,
}

// SAFETY: The mapped view stays valid for the lifetime of `ShmReader`, and all header fields use atomics.
unsafe impl Send for ShmReader {}
unsafe impl Sync for ShmReader {}

impl ShmReader {
    pub fn try_open() -> Option<Self> {
        unsafe {
            let path_w = HSTRING::from(VCAM_SHM_PATH);
            let h_file = CreateFileW(
                PCWSTR(path_w.as_ptr()),
                GENERIC_READ.0 | GENERIC_WRITE.0,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                None,
                OPEN_EXISTING,
                FILE_ATTRIBUTE_NORMAL,
                HANDLE::default(),
            )
            .ok()?;

            if h_file == INVALID_HANDLE_VALUE {
                return None;
            }

            let h_map = match CreateFileMappingW(
                h_file,
                None,
                PAGE_READWRITE,
                0,
                VCAM_TOTAL_SHM_SIZE as u32,
                PCWSTR::null(),
            ) {
                Ok(m) => m,
                Err(_) => {
                    let _ = CloseHandle(h_file);
                    return None;
                }
            };

            let view = MapViewOfFile(h_map, FILE_MAP_ALL_ACCESS, 0, 0, VCAM_TOTAL_SHM_SIZE);
            if view.Value.is_null() {
                let _ = CloseHandle(h_map);
                let _ = CloseHandle(h_file);
                return None;
            }

            let hdr = &*(view.Value as *const VcamShmHeader);
            if !hdr.is_valid() {
                let _ = UnmapViewOfFile(view);
                let _ = CloseHandle(h_map);
                let _ = CloseHandle(h_file);
                return None;
            }

            Some(Self {
                h_file,
                h_map,
                view,
                scratch: vec![0u8; VCAM_MAX_NV12_BYTES],
            })
        }
    }

    fn header(&self) -> &VcamShmHeader {
        unsafe { &*(self.view.Value as *const VcamShmHeader) }
    }

    pub fn set_negotiated(&self, width: u32, height: u32) {
        let hdr = self.header();
        hdr.negotiated_width.store(width, Ordering::Relaxed);
        hdr.negotiated_height.store(height, Ordering::Relaxed);
    }

    pub fn inc_clients(&self) {
        self.header().active_clients.fetch_add(1, Ordering::AcqRel);
    }

    pub fn dec_clients(&self) {
        let hdr = self.header();
        let _ = hdr.active_clients.try_update(Ordering::AcqRel, Ordering::Acquire, |v| {
            Some(v.saturating_sub(1))
        });
    }

    /// Reads the latest frame into `dst_nv12` (`dst_w x dst_h` NV12).
    /// Automatically falls back to the standby/paused slate when the phone is disconnected or paused.
    pub fn read_frame_nv12(&mut self, dst_nv12: &mut [u8], dst_w: usize, dst_h: usize) {
        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);

        let view_base = self.view.Value as *const u8;
        let (state, src_w, src_h, got_live) = unsafe {
            let hdr = &*(view_base as *const VcamShmHeader);
            let state = hdr.state.load(Ordering::Acquire);
            let last_ms = hdr.last_update_ms.load(Ordering::Acquire);

            if state != VCAM_STATE_LIVE || now_ms.saturating_sub(last_ms) > STALE_FRAME_MS {
                (state, 0usize, 0usize, false)
            } else {
                // Seqlock-style tear-free copy from triple-buffered slot
                let mut copied = false;
                let mut w = 0usize;
                let mut h = 0usize;
                for _ in 0..3 {
                    let seq1 = hdr.frame_seq.load(Ordering::Acquire);
                    if seq1 == 0 {
                        break;
                    }
                    let sw = hdr.width.load(Ordering::Acquire) as usize;
                    let sh = hdr.height.load(Ordering::Acquire) as usize;
                    if sw == 0 || sh == 0 || sw > VCAM_MAX_WIDTH || sh > VCAM_MAX_HEIGHT {
                        break;
                    }
                    let need = sw * sh * 3 / 2;
                    let slot_idx = (seq1 as usize) % VCAM_SLOT_COUNT;
                    let base = slot_offset(slot_idx);
                    if base + need <= VCAM_TOTAL_SHM_SIZE && need <= self.scratch.len() {
                        let src_ptr = view_base.add(base);
                        ptr::copy_nonoverlapping(src_ptr, self.scratch.as_mut_ptr(), need);
                        let seq2 = hdr.frame_seq.load(Ordering::Acquire);
                        // With 3 slots, even if producer advanced by 1, our slot is still untouched.
                        if seq2.saturating_sub(seq1) <= 1 {
                            w = sw;
                            h = sh;
                            copied = true;
                            break;
                        }
                    }
                }
                (state, w, h, copied)
            }
        };

        if got_live && src_w > 0 && src_h > 0 {
            let need = src_w * src_h * 3 / 2;
            blit_nv12_aspect_fit(&self.scratch[..need], src_w, src_h, dst_nv12, dst_w, dst_h);
        } else {
            let paused = state == VCAM_STATE_PAUSED;
            render_standby_nv12(dst_nv12, dst_w, dst_h, paused);
        }
    }
}

impl Drop for ShmReader {
    fn drop(&mut self) {
        unsafe {
            if !self.view.Value.is_null() {
                let _ = UnmapViewOfFile(self.view);
            }
            if !self.h_map.is_invalid() {
                let _ = CloseHandle(self.h_map);
            }
            if !self.h_file.is_invalid() {
                let _ = CloseHandle(self.h_file);
            }
        }
    }
}
