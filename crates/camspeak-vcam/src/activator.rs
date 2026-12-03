//! `IMFActivate` COM activator instantiated by Windows 11 FrameServer via `CoCreateInstance`.

use crate::delegate_mf_attributes;
use crate::media_source::CamSpeakMediaSource;
use crate::mf_attrs::new_mf_attributes;
use camspeak_core::vcam_shm::VCAM_CLSID_U128;
use parking_lot::Mutex;
use std::ffi::c_void;
use windows::Win32::Foundation::E_POINTER;
use windows::Win32::Media::MediaFoundation::{
    IMFActivate, IMFActivate_Impl, IMFAttributes, IMFAttributes_Impl, MF_ATTRIBUTE_TYPE,
    MF_ATTRIBUTES_MATCH_TYPE, MF_VIRTUALCAMERA_PROVIDE_ASSOCIATED_CAMERA_SOURCES,
    MFT_TRANSFORM_CLSID_Attribute,
};
use windows_core::{ComObject, GUID, IUnknown, Interface, PCWSTR, PROPVARIANT, PWSTR, Result, implement};

#[implement(IMFActivate)]
pub struct CamSpeakActivator {
    attrs: IMFAttributes,
    source: Mutex<Option<ComObject<CamSpeakMediaSource>>>,
}

delegate_mf_attributes!(CamSpeakActivator_Impl);

impl CamSpeakActivator {
    pub fn new() -> Result<Self> {
        let attrs = new_mf_attributes(6)?;
        let clsid = GUID::from_u128(VCAM_CLSID_U128);
        unsafe {
            attrs.SetUINT32(&MF_VIRTUALCAMERA_PROVIDE_ASSOCIATED_CAMERA_SOURCES, 1)?;
            attrs.SetGUID(&MFT_TRANSFORM_CLSID_Attribute, &clsid)?;
        }
        let source = CamSpeakMediaSource::create_and_init(Some(&attrs))?;
        Ok(Self {
            attrs,
            source: Mutex::new(Some(source)),
        })
    }
}

impl IMFActivate_Impl for CamSpeakActivator_Impl {
    fn ActivateObject(&self, riid: *const GUID, ppv: *mut *mut c_void) -> Result<()> {
        if riid.is_null() || ppv.is_null() {
            return Err(windows::core::Error::from(E_POINTER));
        }
        unsafe { *ppv = std::ptr::null_mut() };

        let mut guard = self.source.lock();
        if guard.is_none() {
            *guard = Some(CamSpeakMediaSource::create_and_init(Some(&self.attrs))?);
        }
        let src = guard.as_ref().unwrap();
        let unk: IUnknown = src.to_interface();
        unsafe { unk.query(riid, ppv).ok() }
    }

    fn ShutdownObject(&self) -> Result<()> {
        if let Some(src) = self.source.lock().as_ref() {
            let ms: windows::Win32::Media::MediaFoundation::IMFMediaSourceEx = src.to_interface();
            let _ = unsafe { ms.Shutdown() };
        }
        Ok(())
    }

    fn DetachObject(&self) -> Result<()> {
        *self.source.lock() = None;
        Ok(())
    }
}
