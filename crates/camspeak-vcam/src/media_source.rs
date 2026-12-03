//! `IMFMediaSourceEx` implementation hosted by Windows 11 Camera FrameServer (`CamSvc`).

use crate::delegate_mf_attributes;
use crate::media_stream::CamSpeakMediaStream;
use crate::mf_attrs::new_mf_attributes;
use parking_lot::Mutex;
use std::ffi::c_void;
use windows::Win32::Foundation::{E_FAIL, E_INVALIDARG, E_POINTER, ERROR_SET_NOT_FOUND, S_OK};
use windows::Win32::Media::KernelStreaming::{IKsControl, IKsControl_Impl, KSIDENTIFIER};
use windows::Win32::Media::MediaFoundation::{
    IMFAsyncCallback, IMFAsyncResult, IMFAttributes, IMFAttributes_Impl, IMFGetService,
    IMFGetService_Impl, IMFMediaEvent, IMFMediaEventGenerator_Impl, IMFMediaEventQueue,
    IMFMediaSource, IMFMediaSource_Impl, IMFMediaSourceEx, IMFMediaSourceEx_Impl,
    IMFPresentationDescriptor, IMFSampleAllocatorControl, IMFSampleAllocatorControl_Impl,
    IMFStreamDescriptor, MF_ATTRIBUTE_TYPE, MF_ATTRIBUTES_MATCH_TYPE,
    MF_DEVICEMFT_SENSORPROFILE_COLLECTION, MF_E_INVALID_STATE_TRANSITION, MF_E_SHUTDOWN,
    MF_E_UNSUPPORTED_SERVICE, MF_STREAM_STATE_STOPPED, MFCreateEventQueue,
    MFCreatePresentationDescriptor, MFCreateSensorProfile, MFCreateSensorProfileCollection,
    MFGetSystemTime, MFMEDIASOURCE_IS_LIVE, MFSampleAllocatorUsage, MENewStream, MESourceStarted,
    MESourceStopped, MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS,
};
use windows_core::{
    ComObject, GUID, HRESULT, HSTRING, IUnknown, PCWSTR, PROPVARIANT, PWSTR, Result,
    implement,
};

// Exact GUIDs from Windows 11 SDK `ksmedia.h` (10.0.26100.0):
const KSCAMERAPROFILE_LEGACY: GUID = GUID::from_u128(0xB4894D81_62B7_4EEC_8740_80658C4A9D3E);
const KSCAMERAPROFILE_HIGH_FRAME_RATE: GUID = GUID::from_u128(0x566E6113_8C35_48E7_B89F_D23FDC1219DC);

struct SourceInner {
    queue: Option<IMFMediaEventQueue>,
    descriptor: Option<IMFPresentationDescriptor>,
    stream: Option<ComObject<CamSpeakMediaStream>>,
}

#[implement(
    IMFMediaSourceEx,
    IMFAttributes,
    IMFGetService,
    IMFSampleAllocatorControl,
    IKsControl
)]
pub struct CamSpeakMediaSource {
    attrs: IMFAttributes,
    inner: Mutex<SourceInner>,
}

delegate_mf_attributes!(CamSpeakMediaSource_Impl);

impl CamSpeakMediaSource {
    pub fn create_and_init(parent_attrs: Option<&IMFAttributes>) -> Result<ComObject<Self>> {
        let attrs = new_mf_attributes(12)?;
        if let Some(src_attrs) = parent_attrs {
            unsafe {
                let _ = src_attrs.CopyAllItems(&attrs);
            }
        }

        // Register sensor profiles required by Windows 11 FrameServer (30fps legacy + 60fps HFR).
        unsafe {
            let collection = MFCreateSensorProfileCollection()?;
            let legacy = MFCreateSensorProfile(&KSCAMERAPROFILE_LEGACY, 0, None)?;
            let filter_legacy = HSTRING::from("((RES==;FRT<=30,1;SUT==))");
            legacy.AddProfileFilter(0, &filter_legacy)?;
            collection.AddProfile(&legacy)?;

            let hfr = MFCreateSensorProfile(&KSCAMERAPROFILE_HIGH_FRAME_RATE, 0, None)?;
            let filter_hfr = HSTRING::from("((RES==;FRT>=60,1;SUT==))");
            hfr.AddProfileFilter(0, &filter_hfr)?;
            collection.AddProfile(&hfr)?;

            attrs.SetUnknown(&MF_DEVICEMFT_SENSORPROFILE_COLLECTION, &collection)?;
        }

        let queue = unsafe { MFCreateEventQueue()? };

        let source_obj: ComObject<Self> = Self {
            attrs,
            inner: Mutex::new(SourceInner {
                queue: Some(queue),
                descriptor: None,
                stream: None,
            }),
        }
        .into();

        // Construct the single capture stream (stream ID 0) and presentation descriptor.
        let source_ex: IMFMediaSourceEx = source_obj.to_interface();
        let source_iface: IMFMediaSource = source_ex.into();
        let stream_obj: ComObject<CamSpeakMediaStream> =
            CamSpeakMediaStream::new(source_iface, 0)?.into();
        let stream_desc = stream_obj.get_descriptor()?;
        let descriptors: [Option<IMFStreamDescriptor>; 1] = [Some(stream_desc)];
        let pres_desc = unsafe { MFCreatePresentationDescriptor(Some(&descriptors))? };

        {
            let mut inner = source_obj.inner.lock();
            inner.stream = Some(stream_obj);
            inner.descriptor = Some(pres_desc);
        }

        Ok(source_obj)
    }
}

impl IMFMediaEventGenerator_Impl for CamSpeakMediaSource_Impl {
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

impl IMFMediaSource_Impl for CamSpeakMediaSource_Impl {
    fn GetCharacteristics(&self) -> Result<u32> {
        Ok(MFMEDIASOURCE_IS_LIVE.0 as u32)
    }

    fn CreatePresentationDescriptor(&self) -> Result<IMFPresentationDescriptor> {
        let desc = self
            .inner
            .lock()
            .descriptor
            .clone()
            .ok_or_else(|| windows::core::Error::from(MF_E_SHUTDOWN))?;
        unsafe { desc.Clone() }
    }

    fn Start(
        &self,
        ppresentationdescriptor: Option<&IMFPresentationDescriptor>,
        pguidtimeformat: *const GUID,
        pvarstartposition: *const PROPVARIANT,
    ) -> Result<()> {
        let req_pd = ppresentationdescriptor.ok_or_else(|| windows::core::Error::from(E_POINTER))?;
        if pvarstartposition.is_null() {
            return Err(windows::core::Error::from(E_POINTER));
        }
        if !pguidtimeformat.is_null() && unsafe { *pguidtimeformat } != GUID::zeroed() {
            return Err(windows::core::Error::from(E_INVALIDARG));
        }

        let (queue, own_pd, stream) = {
            let inner = self.inner.lock();
            (
                inner
                    .queue
                    .clone()
                    .ok_or_else(|| windows::core::Error::from(MF_E_SHUTDOWN))?,
                inner
                    .descriptor
                    .clone()
                    .ok_or_else(|| windows::core::Error::from(MF_E_SHUTDOWN))?,
                inner
                    .stream
                    .clone()
                    .ok_or_else(|| windows::core::Error::from(MF_E_SHUTDOWN))?,
            )
        };

        let count = unsafe { req_pd.GetStreamDescriptorCount()? };
        if count != 1 {
            return Err(windows::core::Error::from(E_INVALIDARG));
        }

        let mut selected = windows::Win32::Foundation::BOOL(0);
        let mut req_sd: Option<IMFStreamDescriptor> = None;
        unsafe { req_pd.GetStreamDescriptorByIndex(0, &mut selected, &mut req_sd)? };
        let req_sd = req_sd.ok_or_else(|| windows::core::Error::from(E_FAIL))?;

        let mut own_selected = windows::Win32::Foundation::BOOL(0);
        let mut _own_sd: Option<IMFStreamDescriptor> = None;
        unsafe { own_pd.GetStreamDescriptorByIndex(0, &mut own_selected, &mut _own_sd)? };

        let cur_state = stream.get_state();
        let was_active = own_selected.as_bool() && cur_state != MF_STREAM_STATE_STOPPED;

        if selected.as_bool() != was_active {
            if selected.as_bool() {
                unsafe { own_pd.SelectStream(0)? };
                let stream_unk: IUnknown = stream.to_interface();
                unsafe {
                    queue.QueueEventParamUnk(
                        MENewStream.0 as u32,
                        &GUID::zeroed(),
                        S_OK,
                        &stream_unk,
                    )?;
                }
                let req_mt = unsafe { req_sd.GetMediaTypeHandler()?.GetCurrentMediaType()? };
                stream.start_stream(Some(&req_mt))?;
            } else {
                unsafe { own_pd.DeselectStream(0)? };
                stream.stop_stream()?;
            }
        }

        let now_var = PROPVARIANT::from(unsafe { MFGetSystemTime() });
        unsafe {
            queue.QueueEventParamVar(
                MESourceStarted.0 as u32,
                &GUID::zeroed(),
                S_OK,
                &now_var,
            )?;
        }
        Ok(())
    }

    fn Stop(&self) -> Result<()> {
        let (queue, own_pd, stream) = {
            let inner = self.inner.lock();
            (
                inner
                    .queue
                    .clone()
                    .ok_or_else(|| windows::core::Error::from(MF_E_SHUTDOWN))?,
                inner
                    .descriptor
                    .clone()
                    .ok_or_else(|| windows::core::Error::from(MF_E_SHUTDOWN))?,
                inner
                    .stream
                    .clone()
                    .ok_or_else(|| windows::core::Error::from(MF_E_SHUTDOWN))?,
            )
        };

        stream.stop_stream()?;
        unsafe {
            let _ = own_pd.DeselectStream(0);
            let now_var = PROPVARIANT::from(MFGetSystemTime());
            queue.QueueEventParamVar(
                MESourceStopped.0 as u32,
                &GUID::zeroed(),
                S_OK,
                &now_var,
            )?;
        }
        Ok(())
    }

    fn Pause(&self) -> Result<()> {
        // Live camera sources do not support Pause per Media Foundation spec.
        Err(windows::core::Error::from(MF_E_INVALID_STATE_TRANSITION))
    }

    fn Shutdown(&self) -> Result<()> {
        let mut inner = self.inner.lock();
        if let Some(ref stream) = inner.stream {
            stream.shutdown_stream();
        }
        if let Some(ref queue) = inner.queue {
            let _ = unsafe { queue.Shutdown() };
        }
        inner.stream = None;
        inner.descriptor = None;
        inner.queue = None;
        Ok(())
    }
}

impl IMFMediaSourceEx_Impl for CamSpeakMediaSource_Impl {
    fn GetSourceAttributes(&self) -> Result<IMFAttributes> {
        Ok(self.attrs.clone())
    }

    fn GetStreamAttributes(&self, dwstreamidentifier: u32) -> Result<IMFAttributes> {
        if dwstreamidentifier != 0 {
            return Err(windows::core::Error::from(E_FAIL));
        }
        let stream = self
            .inner
            .lock()
            .stream
            .clone()
            .ok_or_else(|| windows::core::Error::from(MF_E_SHUTDOWN))?;
        Ok(stream.to_interface())
    }

    fn SetD3DManager(&self, _pmanager: Option<&IUnknown>) -> Result<()> {
        // Intentionally stay on CPU-accessible NV12/RGB32 buffers allocated by FrameServer's
        // allocator to guarantee zero cross-process D3D device lock conflicts across drivers.
        Ok(())
    }
}

impl IMFGetService_Impl for CamSpeakMediaSource_Impl {
    fn GetService(
        &self,
        _guidservice: *const GUID,
        _riid: *const GUID,
        ppvobject: *mut *mut c_void,
    ) -> Result<()> {
        if !ppvobject.is_null() {
            unsafe { *ppvobject = std::ptr::null_mut() };
        }
        Err(windows::core::Error::from(MF_E_UNSUPPORTED_SERVICE))
    }
}

impl IMFSampleAllocatorControl_Impl for CamSpeakMediaSource_Impl {
    fn SetDefaultAllocator(
        &self,
        dwoutputstreamid: u32,
        pallocator: Option<&IUnknown>,
    ) -> Result<()> {
        if dwoutputstreamid != 0 {
            return Err(windows::core::Error::from(E_FAIL));
        }
        let alloc = pallocator.ok_or_else(|| windows::core::Error::from(E_POINTER))?;
        let stream = self
            .inner
            .lock()
            .stream
            .clone()
            .ok_or_else(|| windows::core::Error::from(MF_E_SHUTDOWN))?;
        stream.set_allocator(alloc)
    }

    fn GetAllocatorUsage(
        &self,
        dwoutputstreamid: u32,
        pdwinputstreamid: *mut u32,
        peusage: *mut MFSampleAllocatorUsage,
    ) -> Result<()> {
        if dwoutputstreamid != 0 {
            return Err(windows::core::Error::from(E_FAIL));
        }
        if pdwinputstreamid.is_null() || peusage.is_null() {
            return Err(windows::core::Error::from(E_POINTER));
        }
        let stream = self
            .inner
            .lock()
            .stream
            .clone()
            .ok_or_else(|| windows::core::Error::from(MF_E_SHUTDOWN))?;
        unsafe {
            *pdwinputstreamid = dwoutputstreamid;
            *peusage = stream.get_allocator_usage();
        }
        Ok(())
    }
}

impl IKsControl_Impl for CamSpeakMediaSource_Impl {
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
