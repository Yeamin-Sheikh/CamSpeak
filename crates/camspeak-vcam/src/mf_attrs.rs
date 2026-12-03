//! Helper functions for delegating `IMFAttributes` calls to an internal Media Foundation
//! attribute store, plus Media Foundation frame-rate/size packing.

use windows::Win32::Foundation::E_POINTER;
use windows::Win32::Media::MediaFoundation::{IMFAttributes, MFCreateAttributes};
use windows_core::Result;

/// Pack two `u32` values into a single `u64` (exact equivalent of C++ `MFSetAttributeSize` / `MFSetAttributeRatio`).
#[inline]
pub fn pack_u32_pair(high: u32, low: u32) -> u64 {
    ((high as u64) << 32) | (low as u64)
}

#[inline]
pub fn unpack_u32_pair(packed: u64) -> (u32, u32) {
    ((packed >> 32) as u32, (packed & 0xFFFF_FFFF) as u32)
}

pub fn new_mf_attributes(initial_size: u32) -> Result<IMFAttributes> {
    let mut attrs: Option<IMFAttributes> = None;
    unsafe { MFCreateAttributes(&mut attrs, initial_size)? };
    attrs.ok_or_else(|| windows_core::Error::from(E_POINTER))
}

/// Macro generating complete `IMFAttributes_Impl` delegation for a `#[implement(...)]` `<Name>_Impl`
/// struct holding `self.attrs: IMFAttributes`.
#[macro_export]
macro_rules! delegate_mf_attributes {
    ($impl_name:ident) => {
        impl IMFAttributes_Impl for $impl_name {
            fn GetItem(&self, guidkey: *const GUID, pvalue: *mut PROPVARIANT) -> Result<()> {
                let opt = if pvalue.is_null() { None } else { Some(pvalue) };
                unsafe { self.attrs.GetItem(guidkey, opt) }
            }
            fn GetItemType(&self, guidkey: *const GUID) -> Result<MF_ATTRIBUTE_TYPE> {
                unsafe { self.attrs.GetItemType(guidkey) }
            }
            fn CompareItem(
                &self,
                guidkey: *const GUID,
                value: *const PROPVARIANT,
            ) -> Result<windows::Win32::Foundation::BOOL> {
                unsafe { self.attrs.CompareItem(guidkey, value) }
            }
            fn Compare(
                &self,
                ptheirs: Option<&IMFAttributes>,
                matchtype: MF_ATTRIBUTES_MATCH_TYPE,
            ) -> Result<windows::Win32::Foundation::BOOL> {
                unsafe { self.attrs.Compare(ptheirs, matchtype) }
            }
            fn GetUINT32(&self, guidkey: *const GUID) -> Result<u32> {
                unsafe { self.attrs.GetUINT32(guidkey) }
            }
            fn GetUINT64(&self, guidkey: *const GUID) -> Result<u64> {
                unsafe { self.attrs.GetUINT64(guidkey) }
            }
            fn GetDouble(&self, guidkey: *const GUID) -> Result<f64> {
                unsafe { self.attrs.GetDouble(guidkey) }
            }
            fn GetGUID(&self, guidkey: *const GUID) -> Result<GUID> {
                unsafe { self.attrs.GetGUID(guidkey) }
            }
            fn GetStringLength(&self, guidkey: *const GUID) -> Result<u32> {
                unsafe { self.attrs.GetStringLength(guidkey) }
            }
            fn GetString(
                &self,
                guidkey: *const GUID,
                pwszvalue: PWSTR,
                cchbufsize: u32,
                pcchlength: *mut u32,
            ) -> Result<()> {
                let slice = if pwszvalue.0.is_null() || cchbufsize == 0 {
                    &mut [][..]
                } else {
                    unsafe { std::slice::from_raw_parts_mut(pwszvalue.0, cchbufsize as usize) }
                };
                let len_opt = if pcchlength.is_null() {
                    None
                } else {
                    Some(pcchlength)
                };
                unsafe { self.attrs.GetString(guidkey, slice, len_opt) }
            }
            fn GetAllocatedString(
                &self,
                guidkey: *const GUID,
                ppwszvalue: *mut PWSTR,
                pcchlength: *mut u32,
            ) -> Result<()> {
                unsafe { self.attrs.GetAllocatedString(guidkey, ppwszvalue, pcchlength) }
            }
            fn GetBlobSize(&self, guidkey: *const GUID) -> Result<u32> {
                unsafe { self.attrs.GetBlobSize(guidkey) }
            }
            fn GetBlob(
                &self,
                guidkey: *const GUID,
                pbuf: *mut u8,
                cbbufsize: u32,
                pcbblobsize: *mut u32,
            ) -> Result<()> {
                let slice = if pbuf.is_null() || cbbufsize == 0 {
                    &mut [][..]
                } else {
                    unsafe { std::slice::from_raw_parts_mut(pbuf, cbbufsize as usize) }
                };
                let len_opt = if pcbblobsize.is_null() {
                    None
                } else {
                    Some(pcbblobsize)
                };
                unsafe { self.attrs.GetBlob(guidkey, slice, len_opt) }
            }
            fn GetAllocatedBlob(
                &self,
                guidkey: *const GUID,
                ppbuf: *mut *mut u8,
                pcbsize: *mut u32,
            ) -> Result<()> {
                unsafe { self.attrs.GetAllocatedBlob(guidkey, ppbuf, pcbsize) }
            }
            fn GetUnknown(
                &self,
                guidkey: *const GUID,
                riid: *const GUID,
                ppv: *mut *mut std::ffi::c_void,
            ) -> Result<()> {
                unsafe {
                    (windows_core::Interface::vtable(&self.attrs).GetUnknown)(
                        windows_core::Interface::as_raw(&self.attrs),
                        guidkey,
                        riid,
                        ppv,
                    )
                    .ok()
                }
            }
            fn SetItem(&self, guidkey: *const GUID, value: *const PROPVARIANT) -> Result<()> {
                unsafe { self.attrs.SetItem(guidkey, value) }
            }
            fn DeleteItem(&self, guidkey: *const GUID) -> Result<()> {
                unsafe { self.attrs.DeleteItem(guidkey) }
            }
            fn DeleteAllItems(&self) -> Result<()> {
                unsafe { self.attrs.DeleteAllItems() }
            }
            fn SetUINT32(&self, guidkey: *const GUID, unvalue: u32) -> Result<()> {
                unsafe { self.attrs.SetUINT32(guidkey, unvalue) }
            }
            fn SetUINT64(&self, guidkey: *const GUID, unvalue: u64) -> Result<()> {
                unsafe { self.attrs.SetUINT64(guidkey, unvalue) }
            }
            fn SetDouble(&self, guidkey: *const GUID, fvalue: f64) -> Result<()> {
                unsafe { self.attrs.SetDouble(guidkey, fvalue) }
            }
            fn SetGUID(&self, guidkey: *const GUID, guidvalue: *const GUID) -> Result<()> {
                unsafe { self.attrs.SetGUID(guidkey, guidvalue) }
            }
            fn SetString(&self, guidkey: *const GUID, wszvalue: &PCWSTR) -> Result<()> {
                unsafe { self.attrs.SetString(guidkey, *wszvalue) }
            }
            fn SetBlob(&self, guidkey: *const GUID, pbuf: *const u8, cbbufsize: u32) -> Result<()> {
                let slice = if pbuf.is_null() || cbbufsize == 0 {
                    &[][..]
                } else {
                    unsafe { std::slice::from_raw_parts(pbuf, cbbufsize as usize) }
                };
                unsafe { self.attrs.SetBlob(guidkey, slice) }
            }
            fn SetUnknown(&self, guidkey: *const GUID, punknown: Option<&IUnknown>) -> Result<()> {
                unsafe { self.attrs.SetUnknown(guidkey, punknown) }
            }
            fn LockStore(&self) -> Result<()> {
                unsafe { self.attrs.LockStore() }
            }
            fn UnlockStore(&self) -> Result<()> {
                unsafe { self.attrs.UnlockStore() }
            }
            fn GetCount(&self) -> Result<u32> {
                unsafe { self.attrs.GetCount() }
            }
            fn GetItemByIndex(
                &self,
                unindex: u32,
                pguidkey: *mut GUID,
                pvalue: *mut PROPVARIANT,
            ) -> Result<()> {
                let opt = if pvalue.is_null() { None } else { Some(pvalue) };
                unsafe { self.attrs.GetItemByIndex(unindex, pguidkey, opt) }
            }
            fn CopyAllItems(&self, pdest: Option<&IMFAttributes>) -> Result<()> {
                unsafe { self.attrs.CopyAllItems(pdest) }
            }
        }
    };
}
