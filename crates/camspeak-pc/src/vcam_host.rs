//! Windows 11 Virtual Camera host controller + lock-free NV12 shared memory publisher.
//!
//! Responsibilities:
//! 1. Calls `MFCreateVirtualCamera` on a dedicated COM MTA thread so Windows FrameServer exposes
//!    `CamSpeak Camera` to Zoom, Discord, OBS, Chrome, Teams, and Windows Camera while CamSpeak runs.
//! 2. Publishes decoded NV12 frames into the triple-buffered `C:\ProgramData\CamSpeak\vcam_frame.shm`
//!    ring buffer with zero mutex blocking on FrameServer.
//! 3. Immediately switches the virtual camera to Standby or Paused state on disconnect/privacy toggle.

use crate::state::AppState;
use camspeak_core::error::CamSpeakError;
use camspeak_core::vcam_shm::{
    VCAM_CLSID_STR, VCAM_FRIENDLY_NAME, VCAM_MAX_HEIGHT, VCAM_MAX_WIDTH, VCAM_SHM_DIR,
    VCAM_SHM_PATH, VCAM_SLOT_COUNT, VCAM_STATE_LIVE, VCAM_STATE_PAUSED, VCAM_STATE_STANDBY,
    VCAM_TOTAL_SHM_SIZE, VcamShmHeader, blit_nv12_aspect_fit, slot_offset,
};
use parking_lot::Mutex;
use std::ptr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use windows::Win32::Foundation::{CloseHandle, GENERIC_READ, GENERIC_WRITE, HANDLE, INVALID_HANDLE_VALUE};
use windows::Win32::Media::MediaFoundation::{
    IMFVirtualCamera, MF_VERSION, MFCreateVirtualCamera, MFShutdown, MFStartup,
    MFVirtualCameraAccess_CurrentUser, MFVirtualCameraLifetime_Session,
    MFVirtualCameraType_SoftwareCameraSource, MFSTARTUP_FULL,
};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_BEGIN, FILE_SHARE_DELETE, FILE_SHARE_READ,
    FILE_SHARE_WRITE, OPEN_ALWAYS, SetEndOfFile, SetFilePointerEx,
};
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize};
use windows::Win32::System::Memory::{
    CreateFileMappingW, FILE_MAP_ALL_ACCESS, MEMORY_MAPPED_VIEW_ADDRESS, MapViewOfFile,
    PAGE_READWRITE, UnmapViewOfFile,
};
use windows_core::{HSTRING, PCWSTR};

struct ShmWriter {
    h_file: HANDLE,
    h_map: HANDLE,
    view: MEMORY_MAPPED_VIEW_ADDRESS,
    scale_scratch: Vec<u8>,
}

unsafe impl Send for ShmWriter {}
unsafe impl Sync for ShmWriter {}

impl ShmWriter {
    fn open_or_create() -> Result<Self, String> {
        let _ = std::fs::create_dir_all(VCAM_SHM_DIR);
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

            if let Err(e) = SetFilePointerEx(h_file, VCAM_TOTAL_SHM_SIZE as i64, None, FILE_BEGIN) {
                let _ = CloseHandle(h_file);
                return Err(format!("SetFilePointerEx failed: {e}"));
            }
            if let Err(e) = SetEndOfFile(h_file) {
                let _ = CloseHandle(h_file);
                return Err(format!("SetEndOfFile failed: {e}"));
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
                Err(e) => {
                    let _ = CloseHandle(h_file);
                    return Err(format!("CreateFileMappingW failed: {e}"));
                }
            };

            let view = MapViewOfFile(h_map, FILE_MAP_ALL_ACCESS, 0, 0, VCAM_TOTAL_SHM_SIZE);
            if view.Value.is_null() {
                let _ = CloseHandle(h_map);
                let _ = CloseHandle(h_file);
                return Err("MapViewOfFile returned null".to_string());
            }

            let hdr = &mut *(view.Value as *mut VcamShmHeader);
            if !hdr.is_valid() {
                hdr.init_in_place();
            }

            Ok(Self {
                h_file,
                h_map,
                view,
                scale_scratch: vec![0u8; VCAM_MAX_WIDTH * VCAM_MAX_HEIGHT * 3 / 2],
            })
        }
    }

    fn header(&self) -> &VcamShmHeader {
        unsafe { &*(self.view.Value as *const VcamShmHeader) }
    }

    fn publish_nv12(&mut self, nv12: &[u8], width: usize, height: usize, fps: u32) {
        if width == 0 || height == 0 {
            return;
        }
        // Clamp oversized frames cleanly down into 1920x1080 so we never exceed shared slot capacity.
        let (src_bytes, out_w, out_h) = if width > VCAM_MAX_WIDTH || height > VCAM_MAX_HEIGHT {
            blit_nv12_aspect_fit(
                nv12,
                width,
                height,
                &mut self.scale_scratch,
                VCAM_MAX_WIDTH,
                VCAM_MAX_HEIGHT,
            );
            (
                &self.scale_scratch[..VCAM_MAX_WIDTH * VCAM_MAX_HEIGHT * 3 / 2],
                VCAM_MAX_WIDTH,
                VCAM_MAX_HEIGHT,
            )
        } else {
            let need = width * height * 3 / 2;
            if nv12.len() < need {
                return;
            }
            (&nv12[..need], width, height)
        };

        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);

        let view_base = self.view.Value as *mut u8;
        unsafe {
            let hdr = &*(view_base as *const VcamShmHeader);
            let next_seq = hdr.frame_seq.load(Ordering::Relaxed).wrapping_add(1).max(1);
            let slot_idx = (next_seq as usize) % VCAM_SLOT_COUNT;
            let dst_off = slot_offset(slot_idx);
            if dst_off + src_bytes.len() <= VCAM_TOTAL_SHM_SIZE {
                ptr::copy_nonoverlapping(src_bytes.as_ptr(), view_base.add(dst_off), src_bytes.len());
                hdr.width.store(out_w as u32, Ordering::Release);
                hdr.height.store(out_h as u32, Ordering::Release);
                hdr.fps.store(fps.clamp(15, 60), Ordering::Release);
                hdr.last_update_ms.store(now_ms, Ordering::Release);
                hdr.state.store(VCAM_STATE_LIVE, Ordering::Release);
                // Publish sequence last with Release semantics so readers see consistent metadata + pixels.
                hdr.frame_seq.store(next_seq, Ordering::Release);
            }
        }
    }

    fn set_state(&self, state: u32) {
        self.header().state.store(state, Ordering::Release);
    }

    fn active_clients(&self) -> u32 {
        self.header().active_clients.load(Ordering::Relaxed)
    }
}

impl Drop for ShmWriter {
    fn drop(&mut self) {
        self.set_state(VCAM_STATE_STANDBY);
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

pub struct VcamHost {
    writer: Mutex<Option<ShmWriter>>,
    active: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
}

impl VcamHost {
    pub fn start(state: Arc<AppState>) -> Arc<Self> {
        let writer = match ShmWriter::open_or_create() {
            Ok(w) => Some(w),
            Err(e) => {
                state.push_error(CamSpeakError::vcam_runtime_error(&e));
                None
            }
        };

        let host = Arc::new(Self {
            writer: Mutex::new(writer),
            active: Arc::new(AtomicBool::new(false)),
            stop: Arc::new(AtomicBool::new(false)),
        });

        let host_bg = host.clone();
        let state_bg = state.clone();
        let mut reload_rx = state.vcam_reload_tx.subscribe();

        std::thread::Builder::new()
            .name("camspeak-vcam-host".into())
            .spawn(move || {
                unsafe {
                    let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
                    let _ = MFStartup(MF_VERSION, MFSTARTUP_FULL);
                }

                let mut vcam: Option<IMFVirtualCamera> = None;

                while !host_bg.stop.load(Ordering::Relaxed) {
                    // Check if user requested a re-activation after running Driver Setup.
                    if reload_rx.try_recv().is_ok() {
                        if let Some(old) = vcam.take() {
                            unsafe {
                                let _ = old.Stop();
                                let _ = old.Shutdown();
                            }
                        }
                        host_bg.active.store(false, Ordering::Release);
                        // Re-open SHM writer in case DllRegisterServer created the file fresh.
                        if host_bg.writer.lock().is_none() {
                            if let Ok(w) = ShmWriter::open_or_create() {
                                *host_bg.writer.lock() = Some(w);
                            }
                        }
                    }

                    if vcam.is_none() && crate::driver_setup::is_vcam_registered().0 {
                        match create_and_start_virtual_camera() {
                            Ok(cam) => {
                                tracing::info!(
                                    "Windows 11 Virtual Camera '{}' is live in FrameServer",
                                    VCAM_FRIENDLY_NAME
                                );
                                vcam = Some(cam);
                                host_bg.active.store(true, Ordering::Release);
                                let mut drv = state_bg.telemetry.lock().drivers.clone();
                                drv.vcam_registered = true;
                                drv.vcam_active = true;
                                drv.vcam_detail =
                                    "Active in Windows FrameServer (ready in Zoom, Discord, OBS, Chrome)"
                                        .to_string();
                                state_bg.set_drivers(drv);
                            }
                            Err(msg) => {
                                host_bg.active.store(false, Ordering::Release);
                                state_bg.push_error(CamSpeakError::vcam_registration_missing(&msg));
                                let mut drv = state_bg.telemetry.lock().drivers.clone();
                                drv.vcam_active = false;
                                drv.vcam_detail = msg;
                                state_bg.set_drivers(drv);
                                // Back off 5s before retrying so we don't spam FrameServer.
                                for _ in 0..25 {
                                    if host_bg.stop.load(Ordering::Relaxed)
                                        || reload_rx.try_recv().is_ok()
                                    {
                                        break;
                                    }
                                    std::thread::sleep(Duration::from_millis(200));
                                }
                            }
                        }
                    }

                    std::thread::sleep(Duration::from_millis(250));
                }

                if let Some(cam) = vcam.take() {
                    unsafe {
                        let _ = cam.Stop();
                        let _ = cam.Shutdown();
                    }
                }
                unsafe {
                    let _ = MFShutdown();
                    CoUninitialize();
                }
            })
            .expect("spawn vcam host thread");

        host
    }

    pub fn publish_frame(&self, nv12: &[u8], width: usize, height: usize, fps: u32) {
        let mut guard = self.writer.lock();
        if guard.is_none() {
            if let Ok(w) = ShmWriter::open_or_create() {
                *guard = Some(w);
            }
        }
        if let Some(w) = guard.as_mut() {
            w.publish_nv12(nv12, width, height, fps);
        }
    }

    pub fn set_standby(&self) {
        if let Some(w) = self.writer.lock().as_ref() {
            w.set_state(VCAM_STATE_STANDBY);
        }
    }

    pub fn set_paused(&self) {
        if let Some(w) = self.writer.lock().as_ref() {
            w.set_state(VCAM_STATE_PAUSED);
        }
    }

    pub fn active_clients(&self) -> u32 {
        self.writer
            .lock()
            .as_ref()
            .map(|w| w.active_clients())
            .unwrap_or(0)
    }

    pub fn shutdown(&self) {
        self.stop.store(true, Ordering::Release);
        self.set_standby();
    }
}

fn create_and_start_virtual_camera() -> Result<IMFVirtualCamera, String> {
    unsafe {
        let friendly = HSTRING::from(VCAM_FRIENDLY_NAME);
        let source_id = HSTRING::from(VCAM_CLSID_STR);
        let vcam = MFCreateVirtualCamera(
            MFVirtualCameraType_SoftwareCameraSource,
            MFVirtualCameraLifetime_Session,
            MFVirtualCameraAccess_CurrentUser,
            &friendly,
            &source_id,
            None,
        )
        .map_err(|e| format!("MFCreateVirtualCamera failed: {e}"))?;

        vcam.Start(None)
            .map_err(|e| format!("IMFVirtualCamera::Start failed: {e}"))?;
        Ok(vcam)
    }
}
