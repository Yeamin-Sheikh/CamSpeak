//! `IMFMediaStream2` implementation delivering NV12 and RGB32 video samples to Windows FrameServer.

use crate::delegate_mf_attributes;
use crate::mf_attrs::{new_mf_attributes, pack_u32_pair, unpack_u32_pair};
use crate::shm::ShmReader;
use camspeak_core::vcam_shm::{nv12_to_bgra, render_standby_nv12};
use parking_lot::Mutex;
use std::ffi::c_void;
use std::ptr;
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{E_POINTER, ERROR_SET_NOT_FOUND, S_OK};
use windows::Win32::Media::KernelStreaming::{
    IKsControl, IKsControl_Impl, KSIDENTIFIER, PINNAME_VIDEO_CAPTURE,
};
use windows::Win32::Media::MediaFoundation::{
    IMF2DBuffer, IMFAsyncCallback, IMFAsyncResult, IMFAttributes, IMFAttributes_Impl,
    IMFMediaBuffer, IMFMediaEvent, IMFMediaEventGenerator_Impl, IMFMediaEventQueue, IMFMediaSource,
    IMFMediaStream_Impl, IMFMediaStream2, IMFMediaStream2_Impl, IMFMediaType,
    IMFSample, IMFStreamDescriptor, IMFVideoSampleAllocatorEx, MF_ATTRIBUTE_TYPE,
    MF_ATTRIBUTES_MATCH_TYPE, MF_DEVICESTREAM_ATTRIBUTE_FRAMESOURCE_TYPES,
    MF_DEVICESTREAM_FRAMESERVER_SHARED, MF_DEVICESTREAM_STREAM_CATEGORY, MF_DEVICESTREAM_STREAM_ID,
    MF_E_INVALID_STATE_TRANSITION, MF_E_SHUTDOWN, MF_MT_ALL_SAMPLES_INDEPENDENT,
    MF_MT_AVG_BITRATE, MF_MT_DEFAULT_STRIDE, MF_MT_FIXED_SIZE_SAMPLES, MF_MT_FRAME_RATE,
    MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE, MF_MT_PIXEL_ASPECT_RATIO,
    MF_MT_SAMPLE_SIZE, MF_MT_SUBTYPE, MF_STREAM_STATE, MF_STREAM_STATE_PAUSED,
    MF_STREAM_STATE_RUNNING, MF_STREAM_STATE_STOPPED, MFCreateEventQueue, MFCreateMediaType,
    MFCreateMemoryBuffer, MFCreateSample, MFCreateStreamDescriptor, MFFrameSourceTypes_Color,
    MFGetSystemTime, MFMediaType_Video, MFSampleAllocatorUsage,
    MFSampleAllocatorUsage_UsesProvidedAllocator, MFSampleExtension_Token, MFVideoFormat_NV12,
    MFVideoFormat_RGB32, MFVideoInterlace_Progressive, MEMediaSample, MEStreamStarted,
    MEStreamStopped, MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS,
};
use windows_core::{GUID, HRESULT, IUnknown, Interface, PCWSTR, PROPVARIANT, PWSTR, Result, implement};

struct StreamInner {
    state: MF_STREAM_STATE,
    queue: Option<IMFMediaEventQueue>,
    descriptor: Option<IMFStreamDescriptor>,
    source: Option<IMFMediaSource>,
    allocator: Option<IMFVideoSampleAllocatorEx>,
    width: usize,
    height: usize,
    fps: u32,
    is_nv12: bool,
    shm: Option<ShmReader>,
    client_counted: bool,
    nv12_buf: Vec<u8>,
    bgra_buf: Vec<u8>,
    last_frame_instant: Option<Instant>,
}

#[implement(IMFMediaStream2, IMFAttributes, IKsControl)]
pub struct CamSpeakMediaStream {
    attrs: IMFAttributes,
    inner: Mutex<StreamInner>,
}

delegate_mf_attributes!(CamSpeakMediaStream_Impl);

impl CamSpeakMediaStream {
    pub fn new(source: IMFMediaSource, stream_id: u32) -> Result<Self> {
        let attrs = new_mf_attributes(8)?;
        unsafe {
            attrs.SetGUID(&MF_DEVICESTREAM_STREAM_CATEGORY, &PINNAME_VIDEO_CAPTURE)?;
            attrs.SetUINT32(&MF_DEVICESTREAM_STREAM_ID, stream_id)?;
            attrs.SetUINT32(&MF_DEVICESTREAM_FRAMESERVER_SHARED, 1)?;
            attrs.SetUINT32(
                &MF_DEVICESTREAM_ATTRIBUTE_FRAMESOURCE_TYPES,
                MFFrameSourceTypes_Color.0 as u32,
            )?;
        }

        let queue = unsafe { MFCreateEventQueue()? };

        // Offer 1080p NV12 first so Windows FrameServer clients (OBS, Zoom, Meet, Discord)
        // default to full 1080p sharpness for screen shares and HD webcams, with 720p right below.
        let modes: &[(u32, u32, u32, bool)] = &[
            (1920, 1080, 30, true),
            (1280, 720, 30, true),
            (1920, 1080, 60, true),
            (1280, 720, 60, true),
            (1920, 1080, 30, false),
            (1280, 720, 30, false),
        ];

        let mut media_types: Vec<Option<IMFMediaType>> = Vec::with_capacity(modes.len());
        for &(w, h, fps, is_nv12) in modes {
            media_types.push(Some(build_video_media_type(w, h, fps, is_nv12)?));
        }

        let descriptor = unsafe { MFCreateStreamDescriptor(stream_id, &media_types)? };
        unsafe {
            let handler = descriptor.GetMediaTypeHandler()?;
            if let Some(ref default_type) = media_types[0] {
                handler.SetCurrentMediaType(default_type)?;
            }
        }

        let default_w = 1920usize;
        let default_h = 1080usize;
        Ok(Self {
            attrs,
            inner: Mutex::new(StreamInner {
                state: MF_STREAM_STATE_STOPPED,
                queue: Some(queue),
                descriptor: Some(descriptor),
                source: Some(source),
                allocator: None,
                width: default_w,
                height: default_h,
                fps: 30,
                is_nv12: true,
                shm: ShmReader::try_open(),
                client_counted: false,
                nv12_buf: vec![0u8; default_w * default_h * 3 / 2],
                bgra_buf: vec![0u8; default_w * default_h * 4],
                last_frame_instant: None,
            }),
        })
    }

    pub fn set_allocator(&self, allocator: &IUnknown) -> Result<()> {
        let alloc: IMFVideoSampleAllocatorEx = allocator.cast()?;
        self.inner.lock().allocator = Some(alloc);
        Ok(())
    }

    pub fn get_allocator_usage(&self) -> MFSampleAllocatorUsage {
        MFSampleAllocatorUsage_UsesProvidedAllocator
    }

    pub fn start_stream(&self, media_type: Option<&IMFMediaType>) -> Result<()> {
        let mut inner = self.inner.lock();
        let queue = inner
            .queue
            .clone()
            .ok_or_else(|| windows::core::Error::from(MF_E_SHUTDOWN))?;

        let active_type = if let Some(mt) = media_type {
            Some(mt.clone())
        } else if let Some(ref desc) = inner.descriptor {
            unsafe { desc.GetMediaTypeHandler()?.GetCurrentMediaType().ok() }
        } else {
            None
        };

        if let Some(ref mt) = active_type {
            unsafe {
                if let Ok(subtype) = mt.GetGUID(&MF_MT_SUBTYPE) {
                    inner.is_nv12 = subtype == MFVideoFormat_NV12;
                }
                if let Ok(size) = mt.GetUINT64(&MF_MT_FRAME_SIZE) {
                    let (w, h) = unpack_u32_pair(size);
                    if w >= 160 && h >= 120 && w <= 1920 && h <= 1080 {
                        inner.width = w as usize;
                        inner.height = h as usize;
                    }
                }
                if let Ok(rate) = mt.GetUINT64(&MF_MT_FRAME_RATE) {
                    let (num, den) = unpack_u32_pair(rate);
                    if den > 0 && num > 0 {
                        inner.fps = (num / den).clamp(15, 60);
                    }
                }
            }
            if let Some(ref alloc) = inner.allocator {
                let _ = unsafe { alloc.UninitializeSampleAllocator() };
                unsafe { alloc.InitializeSampleAllocator(10, mt)? };
            }
        }

        let nv12_len = inner.width * inner.height * 3 / 2;
        if inner.nv12_buf.len() != nv12_len {
            inner.nv12_buf.resize(nv12_len, 0);
        }
        let bgra_len = inner.width * inner.height * 4;
        if inner.bgra_buf.len() != bgra_len {
            inner.bgra_buf.resize(bgra_len, 0);
        }

        if inner.shm.is_none() {
            inner.shm = ShmReader::try_open();
        }
        if let Some(ref shm) = inner.shm {
            shm.set_negotiated(inner.width as u32, inner.height as u32);
            if !inner.client_counted {
                shm.inc_clients();
                inner.client_counted = true;
            }
        }

        inner.last_frame_instant = None;
        inner.state = MF_STREAM_STATE_RUNNING;
        unsafe {
            queue.QueueEventParamVar(MEStreamStarted.0 as u32, &GUID::zeroed(), S_OK, ptr::null())?;
        }
        Ok(())
    }

    pub fn stop_stream(&self) -> Result<()> {
        let mut inner = self.inner.lock();
        if let Some(ref alloc) = inner.allocator {
            let _ = unsafe { alloc.UninitializeSampleAllocator() };
        }
        if inner.client_counted {
            if let Some(ref shm) = inner.shm {
                shm.dec_clients();
            }
            inner.client_counted = false;
        }
        inner.state = MF_STREAM_STATE_STOPPED;
        if let Some(ref queue) = inner.queue {
            unsafe {
                let _ = queue.QueueEventParamVar(
                    MEStreamStopped.0 as u32,
                    &GUID::zeroed(),
                    S_OK,
                    ptr::null(),
                );
            }
        }
        Ok(())
    }

    pub fn shutdown_stream(&self) {
        let mut inner = self.inner.lock();
        if inner.client_counted {
            if let Some(ref shm) = inner.shm {
                shm.dec_clients();
            }
            inner.client_counted = false;
        }
        if let Some(ref alloc) = inner.allocator {
            let _ = unsafe { alloc.UninitializeSampleAllocator() };
        }
        if let Some(ref queue) = inner.queue {
            let _ = unsafe { queue.Shutdown() };
        }
        inner.allocator = None;
        inner.queue = None;
        inner.descriptor = None;
        inner.source = None;
        inner.shm = None;
        inner.state = MF_STREAM_STATE_STOPPED;
    }

    pub fn get_descriptor(&self) -> Result<IMFStreamDescriptor> {
        self.inner
            .lock()
            .descriptor
            .clone()
            .ok_or_else(|| windows::core::Error::from(MF_E_SHUTDOWN))
    }

    pub fn get_state(&self) -> MF_STREAM_STATE {
        self.inner.lock().state
    }
}

fn build_video_media_type(width: u32, height: u32, fps: u32, is_nv12: bool) -> Result<IMFMediaType> {
    unsafe {
        let mt = MFCreateMediaType()?;
        mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        mt.SetGUID(
            &MF_MT_SUBTYPE,
            if is_nv12 {
                &MFVideoFormat_NV12
            } else {
                &MFVideoFormat_RGB32
            },
        )?;
        mt.SetUINT64(&MF_MT_FRAME_SIZE, pack_u32_pair(width, height))?;
        mt.SetUINT64(&MF_MT_FRAME_RATE, pack_u32_pair(fps, 1))?;
        mt.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack_u32_pair(1, 1))?;
        mt.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
        mt.SetUINT32(&MF_MT_ALL_SAMPLES_INDEPENDENT, 1)?;
        mt.SetUINT32(&MF_MT_FIXED_SIZE_SAMPLES, 1)?;

        let (stride, sample_size) = if is_nv12 {
            (width, width * height * 3 / 2)
        } else {
            (width * 4, width * height * 4)
        };
        mt.SetUINT32(&MF_MT_DEFAULT_STRIDE, stride)?;
        mt.SetUINT32(&MF_MT_SAMPLE_SIZE, sample_size)?;
        let avg_bitrate = (sample_size as u64).saturating_mul(8).saturating_mul(fps as u64);
        mt.SetUINT32(&MF_MT_AVG_BITRATE, avg_bitrate.min(u32::MAX as u64) as u32)?;
        Ok(mt)
    }
}

impl IMFMediaEventGenerator_Impl for CamSpeakMediaStream_Impl {
    fn GetEvent(
        &self,
        dwflags: MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS,
    ) -> Result<IMFMediaEvent> {
        let queue = self
            .inner
            .lock()
            .queue
            .clone()
            .ok_or_else(|| windows::core::Error::from(MF_E_SHUTDOWN))?;
        unsafe { queue.GetEvent(dwflags.0) }
    }

    fn BeginGetEvent(
        &self,
        pcallback: Option<&IMFAsyncCallback>,
        punkstate: Option<&IUnknown>,
    ) -> Result<()> {
        let queue = self
            .inner
            .lock()
            .queue
            .clone()
            .ok_or_else(|| windows::core::Error::from(MF_E_SHUTDOWN))?;
        unsafe { queue.BeginGetEvent(pcallback, punkstate) }
    }

    fn EndGetEvent(&self, presult: Option<&IMFAsyncResult>) -> Result<IMFMediaEvent> {
        let queue = self
            .inner
            .lock()
            .queue
            .clone()
            .ok_or_else(|| windows::core::Error::from(MF_E_SHUTDOWN))?;
        unsafe { queue.EndGetEvent(presult) }
    }

    fn QueueEvent(
        &self,
        met: u32,
        guidextendedtype: *const GUID,
        hrstatus: HRESULT,
        pvvalue: *const PROPVARIANT,
    ) -> Result<()> {
        let queue = self
            .inner
            .lock()
            .queue
            .clone()
            .ok_or_else(|| windows::core::Error::from(MF_E_SHUTDOWN))?;
        unsafe { queue.QueueEventParamVar(met, guidextendedtype, hrstatus, pvvalue) }
    }
}

impl IMFMediaStream_Impl for CamSpeakMediaStream_Impl {
    fn GetMediaSource(&self) -> Result<IMFMediaSource> {
        self.inner
            .lock()
            .source
            .clone()
            .ok_or_else(|| windows::core::Error::from(MF_E_SHUTDOWN))
    }

    fn GetStreamDescriptor(&self) -> Result<IMFStreamDescriptor> {
        self.get_descriptor()
    }

    fn RequestSample(&self, ptoken: Option<&IUnknown>) -> Result<()> {
        // Compute frame pacing sleep outside the lock so Stop/Shutdown never blocks waiting on sleep.
        let pace_sleep = {
            let inner = self.inner.lock();
            if inner.queue.is_none() {
                return Err(windows::core::Error::from(MF_E_SHUTDOWN));
            }
            let target_interval = Duration::from_micros(1_000_000 / inner.fps.max(1) as u64);
            inner.last_frame_instant.and_then(|last| {
                let elapsed = last.elapsed();
                if elapsed < target_interval {
                    Some(target_interval - elapsed)
                } else {
                    None
                }
            })
        };

        if let Some(sleep_dur) = pace_sleep {
            std::thread::sleep(sleep_dur);
        }

        let mut inner = self.inner.lock();
        let queue = inner
            .queue
            .clone()
            .ok_or_else(|| windows::core::Error::from(MF_E_SHUTDOWN))?;

        let width = inner.width;
        let height = inner.height;
        let fps = inner.fps.max(1);
        let is_nv12 = inner.is_nv12;

        // Re-attempt opening SHM lazily if the producer created it after FrameServer started.
        if inner.shm.is_none() {
            inner.shm = ShmReader::try_open();
            if let Some(ref shm) = inner.shm {
                shm.set_negotiated(width as u32, height as u32);
                if !inner.client_counted {
                    shm.inc_clients();
                    inner.client_counted = true;
                }
            }
        }

        // Fill `nv12_buf` from SHM (or standby slate if producer isn't streaming yet).
        let StreamInner {
            ref mut shm,
            ref mut nv12_buf,
            ref mut bgra_buf,
            ref allocator,
            ..
        } = *inner;

        if let Some(reader) = shm.as_mut() {
            reader.read_frame_nv12(nv12_buf, width, height);
        } else {
            render_standby_nv12(nv12_buf, width, height, false);
        }

        let sample: IMFSample = if let Some(alloc) = allocator {
            unsafe { alloc.AllocateSample()? }
        } else {
            let s = unsafe { MFCreateSample()? };
            let byte_len = if is_nv12 {
                width * height * 3 / 2
            } else {
                width * height * 4
            };
            let buf = unsafe { MFCreateMemoryBuffer(byte_len as u32)? };
            unsafe { s.AddBuffer(&buf)? };
            s
        };

        // Write pixel data into the allocated sample buffer (honoring 2D stride when IMF2DBuffer is present).
        unsafe {
            let mf_buf: IMFMediaBuffer = sample.GetBufferByIndex(0)?;
            if is_nv12 {
                write_nv12_to_mf_buffer(&mf_buf, nv12_buf, width, height)?;
            } else {
                nv12_to_bgra(nv12_buf, width, height, bgra_buf);
                write_bgra_to_mf_buffer(&mf_buf, bgra_buf, width, height)?;
            }

            sample.SetSampleTime(MFGetSystemTime())?;
            sample.SetSampleDuration((10_000_000i64) / (fps as i64))?;
            if let Some(tok) = ptoken {
                sample.SetUnknown(&MFSampleExtension_Token, tok)?;
            }
            queue.QueueEventParamUnk(
                MEMediaSample.0 as u32,
                &GUID::zeroed(),
                S_OK,
                &sample,
            )?;
        }

        inner.last_frame_instant = Some(Instant::now());
        Ok(())
    }
}

unsafe fn write_nv12_to_mf_buffer(
    mf_buf: &IMFMediaBuffer,
    nv12: &[u8],
    width: usize,
    height: usize,
) -> Result<()> {
    let total_rows = height + height / 2;
    if let Ok(buf2d) = mf_buf.cast::<IMF2DBuffer>() {
        let mut scanline0: *mut u8 = ptr::null_mut();
        let mut pitch: i32 = 0;
        buf2d.Lock2D(&mut scanline0, &mut pitch)?;
        let pitch_usize = pitch.unsigned_abs() as usize;
        if !scanline0.is_null() && pitch_usize >= width {
            for r in 0..total_rows {
                let src_row = nv12.as_ptr().add(r * width);
                let dst_row = if pitch >= 0 {
                    scanline0.add(r * pitch_usize)
                } else {
                    scanline0.sub(r * pitch_usize)
                };
                ptr::copy_nonoverlapping(src_row, dst_row, width);
            }
        }
        buf2d.Unlock2D()?;
        let _ = mf_buf.SetCurrentLength((pitch_usize * total_rows) as u32);
        return Ok(());
    }

    let mut raw_ptr: *mut u8 = ptr::null_mut();
    let mut max_len: u32 = 0;
    mf_buf.Lock(&mut raw_ptr, Some(&mut max_len), None)?;
    let copy_len = nv12.len().min(max_len as usize);
    if !raw_ptr.is_null() && copy_len > 0 {
        ptr::copy_nonoverlapping(nv12.as_ptr(), raw_ptr, copy_len);
    }
    mf_buf.Unlock()?;
    mf_buf.SetCurrentLength(copy_len as u32)?;
    Ok(())
}

unsafe fn write_bgra_to_mf_buffer(
    mf_buf: &IMFMediaBuffer,
    bgra: &[u8],
    width: usize,
    height: usize,
) -> Result<()> {
    let row_bytes = width * 4;
    if let Ok(buf2d) = mf_buf.cast::<IMF2DBuffer>() {
        let mut scanline0: *mut u8 = ptr::null_mut();
        let mut pitch: i32 = 0;
        buf2d.Lock2D(&mut scanline0, &mut pitch)?;
        let pitch_usize = pitch.unsigned_abs() as usize;
        if !scanline0.is_null() && pitch_usize >= row_bytes {
            for r in 0..height {
                let src_row = bgra.as_ptr().add(r * row_bytes);
                let dst_row = if pitch >= 0 {
                    scanline0.add(r * pitch_usize)
                } else {
                    scanline0.sub(r * pitch_usize)
                };
                ptr::copy_nonoverlapping(src_row, dst_row, row_bytes);
            }
        }
        buf2d.Unlock2D()?;
        let _ = mf_buf.SetCurrentLength((pitch_usize * height) as u32);
        return Ok(());
    }

    let mut raw_ptr: *mut u8 = ptr::null_mut();
    let mut max_len: u32 = 0;
    mf_buf.Lock(&mut raw_ptr, Some(&mut max_len), None)?;
    let copy_len = bgra.len().min(max_len as usize);
    if !raw_ptr.is_null() && copy_len > 0 {
        ptr::copy_nonoverlapping(bgra.as_ptr(), raw_ptr, copy_len);
    }
    mf_buf.Unlock()?;
    mf_buf.SetCurrentLength(copy_len as u32)?;
    Ok(())
}

impl IMFMediaStream2_Impl for CamSpeakMediaStream_Impl {
    fn SetStreamState(&self, value: MF_STREAM_STATE) -> Result<()> {
        let current = self.inner.lock().state;
        if current == value {
            return Ok(());
        }
        match value {
            MF_STREAM_STATE_PAUSED => {
                if current != MF_STREAM_STATE_RUNNING {
                    return Err(windows::core::Error::from(MF_E_INVALID_STATE_TRANSITION));
                }
                self.inner.lock().state = MF_STREAM_STATE_PAUSED;
                Ok(())
            }
            MF_STREAM_STATE_RUNNING => self.start_stream(None),
            MF_STREAM_STATE_STOPPED => self.stop_stream(),
            _ => Err(windows::core::Error::from(MF_E_INVALID_STATE_TRANSITION)),
        }
    }

    fn GetStreamState(&self) -> Result<MF_STREAM_STATE> {
        Ok(self.inner.lock().state)
    }
}

impl IKsControl_Impl for CamSpeakMediaStream_Impl {
    fn KsProperty(
        &self,
        property: *const KSIDENTIFIER,
        _propertylength: u32,
        _propertydata: *mut c_void,
        _datalength: u32,
        bytesreturned: *mut u32,
    ) -> Result<()> {
        if property.is_null() || bytesreturned.is_null() {
            return Err(windows::core::Error::from(E_POINTER));
        }
        unsafe { *bytesreturned = 0 };
        Err(windows::core::Error::from(HRESULT::from_win32(
            ERROR_SET_NOT_FOUND.0,
        )))
    }

    fn KsMethod(
        &self,
        method: *const KSIDENTIFIER,
        _methodlength: u32,
        _methoddata: *mut c_void,
        _datalength: u32,
        bytesreturned: *mut u32,
    ) -> Result<()> {
        if method.is_null() || bytesreturned.is_null() {
            return Err(windows::core::Error::from(E_POINTER));
        }
        unsafe { *bytesreturned = 0 };
        Err(windows::core::Error::from(HRESULT::from_win32(
            ERROR_SET_NOT_FOUND.0,
        )))
    }

    fn KsEvent(
        &self,
        _event: *const KSIDENTIFIER,
        _eventlength: u32,
        _eventdata: *mut c_void,
        _datalength: u32,
        bytesreturned: *mut u32,
    ) -> Result<()> {
        if bytesreturned.is_null() {
            return Err(windows::core::Error::from(E_POINTER));
        }
        unsafe { *bytesreturned = 0 };
        Err(windows::core::Error::from(HRESULT::from_win32(
            ERROR_SET_NOT_FOUND.0,
        )))
    }
}
