//! Small Win32 helpers: wide strings, DPAPI, autostart registry value, monitor list.

use std::mem::size_of;

use windows::core::{w, BOOL, PCWSTR};
use windows::Win32::Foundation::{HLOCAL, LPARAM, POINT, RECT};
use windows::Win32::Graphics::Gdi::{
    EnumDisplayMonitors, GetMonitorInfoW, MonitorFromPoint, HDC, HMONITOR, MONITORINFO, MONITORINFOEXW,
    MONITOR_DEFAULTTOPRIMARY,
};
use windows::Win32::Security::Cryptography::{
    CryptProtectData, CryptUnprotectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB,
};
use windows::Win32::System::LibraryLoader::GetModuleFileNameW;
use windows::Win32::System::Registry::{
    RegCloseKey, RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW, HKEY, HKEY_CURRENT_USER,
    KEY_QUERY_VALUE, KEY_SET_VALUE, REG_SZ,
};
use windows::Win32::UI::WindowsAndMessaging::MONITORINFOF_PRIMARY;

pub fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

pub fn from_wide(buf: &[u16]) -> String {
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..end])
}

// --- DPAPI (token encryption bound to the Windows user) -----------------------------------------

unsafe fn take_blob(blob: &CRYPT_INTEGER_BLOB) -> Vec<u8> {
    let bytes = std::slice::from_raw_parts(blob.pbData, blob.cbData as usize).to_vec();
    LocalFree(Some(HLOCAL(blob.pbData.cast())));
    bytes
}

use windows::Win32::Foundation::LocalFree;

pub fn dpapi_protect(data: &[u8]) -> Option<Vec<u8>> {
    unsafe {
        let input = CRYPT_INTEGER_BLOB { cbData: data.len() as u32, pbData: data.as_ptr() as *mut u8 };
        let mut out = CRYPT_INTEGER_BLOB::default();
        CryptProtectData(&input, w!("GamingLightsForHA"), None, None, None, CRYPTPROTECT_UI_FORBIDDEN, &mut out).ok()?;
        Some(take_blob(&out))
    }
}

pub fn dpapi_unprotect(data: &[u8]) -> Option<Vec<u8>> {
    unsafe {
        let input = CRYPT_INTEGER_BLOB { cbData: data.len() as u32, pbData: data.as_ptr() as *mut u8 };
        let mut out = CRYPT_INTEGER_BLOB::default();
        CryptUnprotectData(&input, None, None, None, None, CRYPTPROTECT_UI_FORBIDDEN, &mut out).ok()?;
        Some(take_blob(&out))
    }
}

// --- Autostart (HKCU\...\Run) ----------------------------------------------------------------------

const RUN_KEY: PCWSTR = w!("Software\\Microsoft\\Windows\\CurrentVersion\\Run");
const RUN_VALUE: PCWSTR = w!("GamingLightsForHA");

pub fn exe_path() -> String {
    let mut buf = vec![0u16; 2048];
    let n = unsafe { GetModuleFileNameW(None, &mut buf) } as usize;
    String::from_utf16_lossy(&buf[..n.min(buf.len())])
}

fn open_run_key(access: windows::Win32::System::Registry::REG_SAM_FLAGS) -> Option<HKEY> {
    let mut key = HKEY::default();
    unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, RUN_KEY, None, access, &mut key) }.ok().ok()?;
    Some(key)
}

pub fn autostart_enabled() -> bool {
    let Some(key) = open_run_key(KEY_QUERY_VALUE) else { return false };
    let mut buf = [0u16; 2048];
    let mut size = (buf.len() * 2) as u32;
    let r = unsafe { RegQueryValueExW(key, RUN_VALUE, None, None, Some(buf.as_mut_ptr().cast()), Some(&mut size)) };
    unsafe {
        let _ = RegCloseKey(key);
    }
    r.is_ok() && from_wide(&buf).to_lowercase().contains(&exe_path().to_lowercase())
}

pub fn set_autostart(on: bool) -> Result<(), String> {
    let key = open_run_key(KEY_SET_VALUE).ok_or("레지스트리를 열 수 없습니다")?;
    let r = unsafe {
        if on {
            let value = wide(&format!("\"{}\"", exe_path()));
            let bytes = std::slice::from_raw_parts(value.as_ptr().cast::<u8>(), value.len() * 2);
            RegSetValueExW(key, RUN_VALUE, None, REG_SZ, Some(bytes))
        } else {
            RegDeleteValueW(key, RUN_VALUE)
        }
    };
    unsafe {
        let _ = RegCloseKey(key);
    }
    if r.is_ok() || !on {
        Ok(())
    } else {
        Err(format!("자동 실행 등록 실패 ({})", r.0))
    }
}

// --- Monitors --------------------------------------------------------------------------------------

pub struct Monitor {
    /// Device name such as `\\.\DISPLAY1` (what the config stores).
    pub device: String,
    pub label: String,
    pub handle: isize,
}

pub fn monitors() -> Vec<Monitor> {
    unsafe extern "system" fn collect(hmon: HMONITOR, _: HDC, _: *mut RECT, data: LPARAM) -> BOOL {
        let list = &mut *(data.0 as *mut Vec<Monitor>);
        let mut info = MONITORINFOEXW::default();
        info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
        if GetMonitorInfoW(hmon, (&mut info as *mut MONITORINFOEXW).cast::<MONITORINFO>()).as_bool() {
            let device = from_wide(&info.szDevice);
            let r = info.monitorInfo.rcMonitor;
            let primary = info.monitorInfo.dwFlags & MONITORINFOF_PRIMARY != 0;
            let label = format!(
                "{} · {}×{}{}",
                device.trim_start_matches("\\\\.\\"),
                r.right - r.left,
                r.bottom - r.top,
                if primary { " (주 모니터)" } else { "" }
            );
            list.push(Monitor { device, label, handle: hmon.0 as isize });
        }
        BOOL::from(true)
    }
    let mut list: Vec<Monitor> = Vec::new();
    unsafe {
        let _ = EnumDisplayMonitors(None, None, Some(collect), LPARAM(&mut list as *mut Vec<Monitor> as isize));
    }
    list
}

pub fn primary_monitor() -> isize {
    unsafe { MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY) }.0 as isize
}

/// Monitor handle for a device name; `None` if it is not connected.
pub fn monitor_by_device(device: &str) -> Option<isize> {
    monitors().into_iter().find(|m| m.device.eq_ignore_ascii_case(device)).map(|m| m.handle)
}
