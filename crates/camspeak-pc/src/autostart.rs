//! Windows startup registry integration (`Start with Windows`), single-instance guard
//! (so clicking the Desktop/Start Menu shortcut wakes the tray window cleanly instead of failing
//! on port 47820), and Windows 11 build verification.

use windows::Win32::Foundation::{CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HANDLE};
use windows::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_READ, KEY_WRITE, REG_OPTION_NON_VOLATILE,
    REG_SZ, REG_VALUE_TYPE, RegCloseKey, RegCreateKeyExW, RegDeleteValueW, RegOpenKeyExW,
    RegQueryValueExW, RegSetValueExW,
};
use windows::Win32::System::Threading::{
    CreateEventW, CreateMutexW, EVENT_MODIFY_STATE, OpenEventW, SetEvent,
};
use windows_core::{HSTRING, PCWSTR};

const RUN_SUBKEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const RUN_VALUE_NAME: &str = "CamSpeak";
const SINGLETON_MUTEX_NAME: &str = r"Local\CamSpeakDesktopSingletonV1";
pub const WAKE_EVENT_NAME: &str = r"Local\CamSpeakWakeWindowV1";

/// Holds the single-instance Win32 mutex alive for the lifetime of the desktop process.
pub struct InstanceGuard {
    mutex: HANDLE,
    pub wake_event: HANDLE,
}

unsafe impl Send for InstanceGuard {}
unsafe impl Sync for InstanceGuard {}

impl InstanceGuard {
    /// Returns `Ok(Some(guard))` if this is the primary instance, or `Ok(None)` if another
    /// CamSpeak desktop instance is already running (and has been signaled to show its window).
    pub fn acquire_or_wake_existing() -> Option<Self> {
        unsafe {
            let mutex_name = HSTRING::from(SINGLETON_MUTEX_NAME);
            let h_mutex = CreateMutexW(None, false, PCWSTR(mutex_name.as_ptr())).ok()?;
            let already = GetLastError() == ERROR_ALREADY_EXISTS;
            if already {
                let _ = CloseHandle(h_mutex);
                let ev_name = HSTRING::from(WAKE_EVENT_NAME);
                if let Ok(h_ev) = OpenEventW(EVENT_MODIFY_STATE, false, PCWSTR(ev_name.as_ptr())) {
                    let _ = SetEvent(h_ev);
                    let _ = CloseHandle(h_ev);
                }
                return None;
            }

            let ev_name = HSTRING::from(WAKE_EVENT_NAME);
            let h_ev = CreateEventW(None, false, false, PCWSTR(ev_name.as_ptr()))
                .unwrap_or_default();
            Some(Self {
                mutex: h_mutex,
                wake_event: h_ev,
            })
        }
    }
}

impl Drop for InstanceGuard {
    fn drop(&mut self) {
        unsafe {
            if !self.wake_event.is_invalid() {
                let _ = CloseHandle(self.wake_event);
            }
            if !self.mutex.is_invalid() {
                let _ = CloseHandle(self.mutex);
            }
        }
    }
}

/// Enables or disables launching `camspeak.exe --minimized` automatically when Windows signs in.
pub fn set_start_with_windows(enabled: bool) -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| format!("current_exe failed: {e}"))?;
    let cmd = format!("\"{}\" --minimized", exe.display());

    unsafe {
        let subkey_w = HSTRING::from(RUN_SUBKEY);
        let name_w = HSTRING::from(RUN_VALUE_NAME);
        let mut hkey = HKEY::default();
        let rc = RegCreateKeyExW(
            HKEY_CURRENT_USER,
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
            return Err(format!("RegCreateKeyExW failed with win32={}", rc.0));
        }

        let res = if enabled {
            let wide: Vec<u16> = cmd.encode_utf16().chain(std::iter::once(0)).collect();
            let bytes = std::slice::from_raw_parts(wide.as_ptr() as *const u8, wide.len() * 2);
            let st = RegSetValueExW(hkey, PCWSTR(name_w.as_ptr()), 0, REG_SZ, Some(bytes));
            if st.0 == 0 {
                Ok(())
            } else {
                Err(format!("RegSetValueExW failed with win32={}", st.0))
            }
        } else {
            let st = RegDeleteValueW(hkey, PCWSTR(name_w.as_ptr()));
            if st.0 == 0 || st.0 == 2 {
                Ok(())
            } else {
                Err(format!("RegDeleteValueW failed with win32={}", st.0))
            }
        };

        let _ = RegCloseKey(hkey);
        res
    }
}

/// Reads the current Windows OS build number from HKLM CurrentVersion (`>= 22000` is Windows 11).
pub fn windows_build_number() -> u32 {
    unsafe {
        let subkey_w = HSTRING::from(r"SOFTWARE\Microsoft\Windows NT\CurrentVersion");
        let val_w = HSTRING::from("CurrentBuildNumber");
        let mut hkey = HKEY::default();
        if RegOpenKeyExW(
            HKEY_LOCAL_MACHINE,
            PCWSTR(subkey_w.as_ptr()),
            0,
            KEY_READ,
            &mut hkey,
        )
        .0 != 0
        {
            return 22000;
        }
        let mut buf = vec![0u16; 64];
        let mut byte_len = (buf.len() * 2) as u32;
        let mut ty = REG_VALUE_TYPE(0);
        let ok = RegQueryValueExW(
            hkey,
            PCWSTR(val_w.as_ptr()),
            None,
            Some(&mut ty),
            Some(buf.as_mut_ptr() as *mut u8),
            Some(&mut byte_len),
        )
        .0 == 0;
        let _ = RegCloseKey(hkey);
        if !ok {
            return 22000;
        }
        let chars = (byte_len as usize / 2).saturating_sub(1);
        let s = String::from_utf16_lossy(&buf[..chars.min(buf.len())]);
        s.trim_end_matches('\0').parse::<u32>().unwrap_or(22000)
    }
}
