//! Pure-Rust Windows 11 Media Foundation Virtual Camera COM Server (`camspeak_vcam.dll`).
//!
//! Exports standard in-proc COM entry points (`DllMain`, `DllGetClassObject`, `DllCanUnloadNow`,
//! `DllRegisterServer`, `DllUnregisterServer`) with panic barriers around every FFI boundary so
//! Windows Camera FrameServer (`CamSvc`) can never crash from a Rust unwind.

mod activator;
mod media_source;
mod media_stream;
mod mf_attrs;
mod shm;

use activator::CamSpeakActivator;
use camspeak_core::vcam_shm::{VCAM_CLSID_STR, VCAM_CLSID_U128};
use std::ffi::c_void;
use std::panic::catch_unwind;
use std::sync::atomic::{AtomicIsize, AtomicU32, Ordering};
use windows::Win32::Foundation::{
    BOOL, CLASS_E_CLASSNOTAVAILABLE, CLASS_E_NOAGGREGATION, E_FAIL, E_POINTER, HMODULE,
    S_FALSE, S_OK,
};
use windows::Win32::System::Com::{IClassFactory, IClassFactory_Impl};
use windows::Win32::System::LibraryLoader::{DisableThreadLibraryCalls, GetModuleFileNameW};
use windows::Win32::System::Registry::{
    HKEY, HKEY_LOCAL_MACHINE, KEY_WRITE, REG_OPTION_NON_VOLATILE, REG_SZ, RegCloseKey,
    RegCreateKeyExW, RegDeleteTreeW, RegSetValueExW,
};
use windows_core::{ComObject, GUID, HRESULT, HSTRING, IUnknown, Interface, PCWSTR, Result, implement};

const DLL_PROCESS_ATTACH: u32 = 1;

static MODULE_HANDLE: AtomicIsize = AtomicIsize::new(0);
static SERVER_LOCKS: AtomicU32 = AtomicU32::new(0);

#[implement(IClassFactory)]
struct CamSpeakClassFactory;

impl IClassFactory_Impl for CamSpeakClassFactory_Impl {
    fn CreateInstance(
        &self,
        punkouter: Option<&IUnknown>,
        riid: *const GUID,
        ppvobject: *mut *mut c_void,
    ) -> Result<()> {
        if riid.is_null() || ppvobject.is_null() {
            return Err(windows::core::Error::from(E_POINTER));
        }
        unsafe { *ppvobject = std::ptr::null_mut() };
        if punkouter.is_some() {
            return Err(windows::core::Error::from(CLASS_E_NOAGGREGATION));
        }

        let activator: ComObject<CamSpeakActivator> = CamSpeakActivator::new()?.into();
        let unk: IUnknown = activator.to_interface();
        unsafe { unk.query(riid, ppvobject).ok() }
    }

    fn LockServer(&self, flock: BOOL) -> Result<()> {
        if flock.as_bool() {
            SERVER_LOCKS.fetch_add(1, Ordering::AcqRel);
        } else {
            let _ = SERVER_LOCKS.try_update(Ordering::AcqRel, Ordering::Acquire, |v| {
                Some(v.saturating_sub(1))
            });
        }
        Ok(())
    }
}

#[no_mangle]
pub unsafe extern "system" fn DllMain(
    hmodule: HMODULE,
    reason: u32,
    _reserved: *mut c_void,
) -> BOOL {
    if reason == DLL_PROCESS_ATTACH {
        MODULE_HANDLE.store(hmodule.0 as isize, Ordering::Release);
        let _ = DisableThreadLibraryCalls(hmodule);
    }
    BOOL(1)
}

#[no_mangle]
pub unsafe extern "system" fn DllCanUnloadNow() -> HRESULT {
    if SERVER_LOCKS.load(Ordering::Acquire) > 0 {
        S_FALSE
    } else {
        S_OK
    }
}

#[no_mangle]
pub unsafe extern "system" fn DllGetClassObject(
    rclsid: *const GUID,
    riid: *const GUID,
    ppv: *mut *mut c_void,
) -> HRESULT {
    catch_unwind(|| {
        if rclsid.is_null() || riid.is_null() || ppv.is_null() {
            return E_POINTER;
        }
        *ppv = std::ptr::null_mut();

        let expected = GUID::from_u128(VCAM_CLSID_U128);
        if *rclsid != expected {
            return CLASS_E_CLASSNOTAVAILABLE;
        }

        let factory: ComObject<CamSpeakClassFactory> = CamSpeakClassFactory.into();
        let unk: IUnknown = factory.to_interface();
        unk.query(riid, ppv)
    })
    .unwrap_or(E_FAIL)
}

#[no_mangle]
pub unsafe extern "system" fn DllRegisterServer() -> HRESULT {
    catch_unwind(|| {
        let hmod = HMODULE(MODULE_HANDLE.load(Ordering::Acquire) as *mut c_void);
        let mut buf = vec![0u16; 1024];
        let len = GetModuleFileNameW(hmod, &mut buf) as usize;
        if len == 0 {
            return E_FAIL;
        }
        let dll_path = String::from_utf16_lossy(&buf[..len]);

        // FrameServer (`CamSvc`) runs as LOCAL SERVICE, so the CLSID MUST live in HKLM.
        let subkey = format!(r"Software\Classes\CLSID\{VCAM_CLSID_STR}\InprocServer32");
        let subkey_w = HSTRING::from(&subkey);
        let mut hkey = HKEY::default();
        let rc = RegCreateKeyExW(
            HKEY_LOCAL_MACHINE,
            PCWSTR(subkey_w.as_ptr()),
            0,
            PCWSTR::null(),
            REG_OPTION_NON_VOLATILE,
            KEY_WRITE,
            None,
            &mut hkey,
            None,
        );
        if rc.0 != 0 {
            return HRESULT::from_win32(rc.0);
        }

        let write_sz = |name: Option<&str>, value: &str| -> HRESULT {
            let name_h = name.map(HSTRING::from);
            let name_ptr = match name_h {
                Some(ref h) => PCWSTR(h.as_ptr()),
                None => PCWSTR::null(),
            };
            let wide: Vec<u16> = value.encode_utf16().chain(std::iter::once(0)).collect();
            let bytes = std::slice::from_raw_parts(wide.as_ptr() as *const u8, wide.len() * 2);
            let st = RegSetValueExW(hkey, name_ptr, 0, REG_SZ, Some(bytes));
            if st.0 == 0 {
                S_OK
            } else {
                HRESULT::from_win32(st.0)
            }
        };

        let hr1 = write_sz(None, &dll_path);
        let hr2 = write_sz(Some("ThreadingModel"), "Both");
        let _ = RegCloseKey(hkey);

        if hr1.is_err() {
            return hr1;
        }
        if hr2.is_err() {
            return hr2;
        }

        // Also prepare `C:\ProgramData\CamSpeak\vcam_frame.shm` with LOCAL SERVICE + Users ACLs.
        if shm::ensure_shm_file_with_acl().is_err() {
            return E_FAIL;
        }

        S_OK
    })
    .unwrap_or(E_FAIL)
}

#[no_mangle]
pub unsafe extern "system" fn DllUnregisterServer() -> HRESULT {
    catch_unwind(|| {
        let subkey = format!(r"Software\Classes\CLSID\{VCAM_CLSID_STR}");
        let subkey_w = HSTRING::from(&subkey);
        let rc = RegDeleteTreeW(HKEY_LOCAL_MACHINE, PCWSTR(subkey_w.as_ptr()));
        if rc.0 == 0 || rc.0 == 2 {
            S_OK
        } else {
            HRESULT::from_win32(rc.0)
        }
    })
    .unwrap_or(E_FAIL)
}
