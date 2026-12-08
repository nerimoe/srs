use std::ffi::c_void;
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};

use windows_sys::core::HRESULT;
use windows_sys::Win32::Foundation::{
    SetLastError, BOOL, ERROR_INVALID_PARAMETER, ERROR_SUCCESS, FILETIME, HMODULE, SYSTEMTIME,
    S_OK,
};
use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
use windows_sys::Win32::System::SystemInformation::GetSystemTimeAsFileTime;
use windows_sys::Win32::System::Time::{
    FileTimeToSystemTime, TIME_ZONE_INFORMATION,
};

use winhook::dprintf;
use winhook::pe::{hook_table_apply, HookSymbol};

use crate::config::ClockConfig;

const JIFFIES_PER_SEC: i64 = 10_000_000;
const JIFFIES_PER_HOUR: i64 = JIFFIES_PER_SEC * 3600;
const JIFFIES_PER_DAY: i64 = JIFFIES_PER_HOUR * 24;

static CLOCK_TIMEZONE: AtomicBool = AtomicBool::new(false);
static CLOCK_TIMEWARP: AtomicBool = AtomicBool::new(false);
static CLOCK_WRITEABLE: AtomicBool = AtomicBool::new(false);

static mut NEXT_GSTAFT: *const c_void = ptr::null();

unsafe extern "system" fn my_get_system_time_as_file_time(out: *mut FILETIME) {
    let next: unsafe extern "system" fn(*mut FILETIME) = std::mem::transmute(NEXT_GSTAFT);
    if !CLOCK_TIMEWARP.load(Ordering::Relaxed) {
        next(out);
        return;
    }
    if out.is_null() {
        SetLastError(ERROR_INVALID_PARAMETER);
        return;
    }
    let mut raw = FILETIME {
        dwLowDateTime: 0,
        dwHighDateTime: 0,
    };
    next(&mut raw);
    let real_jiffies = ((raw.dwHighDateTime as i64) << 32) | (raw.dwLowDateTime as i64);
    let biased = real_jiffies + 2 * JIFFIES_PER_HOUR;
    let day = biased / JIFFIES_PER_DAY;
    let tod = biased % JIFFIES_PER_DAY;
    let fake_tod = (tod * 19) / 24;
    let fake_jiffies = (day * JIFFIES_PER_DAY + fake_tod) - 2 * JIFFIES_PER_HOUR;
    (*out).dwLowDateTime = fake_jiffies as u32;
    (*out).dwHighDateTime = (fake_jiffies >> 32) as u32;
}

unsafe extern "system" fn my_get_local_time(out: *mut SYSTEMTIME) {
    let mut ft = FILETIME {
        dwLowDateTime: 0,
        dwHighDateTime: 0,
    };
    my_get_system_time_as_file_time(&mut ft);
    let linear = (((ft.dwHighDateTime as u64) << 32) | (ft.dwLowDateTime as u64))
        .wrapping_add(9 * JIFFIES_PER_HOUR as u64);
    ft.dwLowDateTime = linear as u32;
    ft.dwHighDateTime = (linear >> 32) as u32;
    FileTimeToSystemTime(&ft, out);
}

unsafe extern "system" fn my_get_system_time(out: *mut SYSTEMTIME) {
    let mut ft = FILETIME {
        dwLowDateTime: 0,
        dwHighDateTime: 0,
    };
    my_get_system_time_as_file_time(&mut ft);
    FileTimeToSystemTime(&ft, out);
}

unsafe extern "system" fn my_get_tz_info(tz: *mut TIME_ZONE_INFORMATION) -> u32 {
    if tz.is_null() {
        SetLastError(ERROR_INVALID_PARAMETER);
        return u32::MAX;
    }
    ptr::write_bytes(tz, 0, 1);
    (*tz).Bias = -9 * 60; // JST (UTC+9)
    SetLastError(ERROR_SUCCESS);
    0 // TIME_ZONE_ID_UNKNOWN
}

unsafe extern "system" fn my_set_local_time(_in: *const SYSTEMTIME) -> BOOL {
    dprintf!("Clock: Blocked SetLocalTime\n");
    1
}

unsafe extern "system" fn my_set_system_time(_in: *const SYSTEMTIME) -> BOOL {
    dprintf!("Clock: Blocked SetSystemTime\n");
    1
}

unsafe extern "system" fn my_set_tz_info(_in: *const TIME_ZONE_INFORMATION) -> BOOL {
    dprintf!("Clock: Blocked SetTimeZoneInformation\n");
    1
}

pub fn init(cfg: &ClockConfig) -> HRESULT {
    CLOCK_TIMEZONE.store(cfg.timezone, Ordering::Relaxed);
    CLOCK_TIMEWARP.store(cfg.timewarp, Ordering::Relaxed);
    CLOCK_WRITEABLE.store(cfg.writeable, Ordering::Relaxed);

    unsafe {
        let k32: Vec<u16> = "kernel32.dll\0".encode_utf16().collect();
        let hmod = GetModuleHandleW(k32.as_ptr());
        if !hmod.is_null() {
            NEXT_GSTAFT = GetProcAddress(hmod, b"GetSystemTimeAsFileTime\0".as_ptr())
                .map(|f| f as *const c_void)
                .unwrap_or(GetSystemTimeAsFileTime as *const c_void);
        }
    }

    insert_hooks(ptr::null_mut());
    S_OK
}

pub fn insert_hooks(target: HMODULE) {
    let tz = CLOCK_TIMEZONE.load(Ordering::Relaxed);
    let tw = CLOCK_TIMEWARP.load(Ordering::Relaxed);
    let wr = CLOCK_WRITEABLE.load(Ordering::Relaxed);

    unsafe {
        if tz || tw || !wr {
            let base = [HookSymbol::new(
                "GetSystemTimeAsFileTime",
                my_get_system_time_as_file_time as *const c_void,
                Some(std::ptr::addr_of_mut!(NEXT_GSTAFT)),
            )];
            hook_table_apply(target, "kernel32.dll", &base);
        }
        if tz {
            let read = [
                HookSymbol::new("GetLocalTime", my_get_local_time as *const c_void, None),
                HookSymbol::new("GetSystemTime", my_get_system_time as *const c_void, None),
                HookSymbol::new("GetTimeZoneInformation", my_get_tz_info as *const c_void, None),
            ];
            hook_table_apply(target, "kernel32.dll", &read);
        }
        if !wr {
            let write = [
                HookSymbol::new("SetLocalTime", my_set_local_time as *const c_void, None),
                HookSymbol::new("SetSystemTime", my_set_system_time as *const c_void, None),
                HookSymbol::new("SetTimeZoneInformation", my_set_tz_info as *const c_void, None),
            ];
            hook_table_apply(target, "kernel32.dll", &write);
        }
    }
}
