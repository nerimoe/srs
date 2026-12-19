//! The time that the game sees, see [`crate::pc`].

use std::ffi::c_void;
use std::ptr;
use std::sync::OnceLock;

use windows_sys::Win32::Foundation::{
    SetLastError, BOOL, ERROR_INVALID_PARAMETER, ERROR_SUCCESS, FILETIME, SYSTEMTIME,
};
use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
use windows_sys::Win32::System::SystemInformation::GetSystemTimeAsFileTime;
use windows_sys::Win32::System::Time::{FileTimeToSystemTime, TIME_ZONE_INFORMATION};

use winhook::dprintf;
use winhook::pe::{hook_table_apply, HookSymbol};

const JIFFIES_PER_MINUTE: i64 = 10_000_000 * 60;
const MINUTES_PER_DAY: i64 = 24 * 60;

/// A day that is over early: what happens in all of it seems to happen in its first minutes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Day {
    /// The minute of the day, in UTC, at which it starts.
    starts: i64,
    /// How many minutes it seems to have.
    lasts: i64,
}

impl Day {
    pub fn new(starts: u16, lasts: u16) -> Option<Self> {
        let (starts, lasts) = (i64::from(starts), i64::from(lasts));
        let fits = starts < MINUTES_PER_DAY && (1..=MINUTES_PER_DAY).contains(&lasts);
        fits.then_some(Self { starts, lasts })
    }

    /// What time it seems to be at `real`, both as a `FILETIME`.
    fn seems(&self, real: i64) -> i64 {
        const DAY: i64 = MINUTES_PER_DAY * JIFFIES_PER_MINUTE;
        let starts = self.starts * JIFFIES_PER_MINUTE;
        let (day, time) = ((real - starts).div_euclid(DAY), (real - starts).rem_euclid(DAY));
        day * DAY + time * self.lasts / MINUTES_PER_DAY + starts
    }
}

static DAY: OnceLock<Day> = OnceLock::new();
/// In minutes east of UTC.
static TIMEZONE: OnceLock<i32> = OnceLock::new();

static mut NEXT_GSTAFT: *const c_void = ptr::null();

unsafe extern "system" fn my_get_system_time_as_file_time(out: *mut FILETIME) {
    let next: unsafe extern "system" fn(*mut FILETIME) = std::mem::transmute(NEXT_GSTAFT);
    let Some(day) = DAY.get() else {
        next(out);
        return;
    };
    if out.is_null() {
        SetLastError(ERROR_INVALID_PARAMETER);
        return;
    }
    let mut raw = FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 };
    next(&mut raw);
    let seems = day.seems(((raw.dwHighDateTime as i64) << 32) | (raw.dwLowDateTime as i64));
    (*out).dwLowDateTime = seems as u32;
    (*out).dwHighDateTime = (seems >> 32) as u32;
}

/// In minutes east of UTC.
fn timezone() -> i32 {
    TIMEZONE.get().copied().unwrap_or(0)
}

unsafe extern "system" fn my_get_local_time(out: *mut SYSTEMTIME) {
    let mut ft = FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 };
    my_get_system_time_as_file_time(&mut ft);
    let linear = (((ft.dwHighDateTime as u64) << 32) | (ft.dwLowDateTime as u64))
        .wrapping_add_signed(i64::from(timezone()) * JIFFIES_PER_MINUTE);
    ft.dwLowDateTime = linear as u32;
    ft.dwHighDateTime = (linear >> 32) as u32;
    FileTimeToSystemTime(&ft, out);
}

unsafe extern "system" fn my_get_system_time(out: *mut SYSTEMTIME) {
    let mut ft = FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 };
    my_get_system_time_as_file_time(&mut ft);
    FileTimeToSystemTime(&ft, out);
}

unsafe extern "system" fn my_get_tz_info(tz: *mut TIME_ZONE_INFORMATION) -> u32 {
    if tz.is_null() {
        SetLastError(ERROR_INVALID_PARAMETER);
        return u32::MAX;
    }
    ptr::write_bytes(tz, 0, 1);
    (*tz).Bias = -timezone();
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

/// Without any of these, the time is that of Windows, and the game may set it unless
/// `keeps_clock`.
pub fn init(timezone: Option<i32>, day: Option<Day>, keeps_clock: bool) {
    unsafe {
        let k32: Vec<u16> = "kernel32.dll\0".encode_utf16().collect();
        let hmod = GetModuleHandleW(k32.as_ptr());
        if !hmod.is_null() {
            NEXT_GSTAFT = GetProcAddress(hmod, c"GetSystemTimeAsFileTime".as_ptr().cast())
                .map(|f| f as *const c_void)
                .unwrap_or(GetSystemTimeAsFileTime as *const c_void);
        }
    }
    let hook = |symbols: &[HookSymbol]| unsafe {
        hook_table_apply(ptr::null_mut(), "kernel32.dll", symbols);
    };
    if let Some(day) = day {
        let _ = DAY.set(day);
        hook(&[HookSymbol::new(
            "GetSystemTimeAsFileTime",
            my_get_system_time_as_file_time as *const c_void,
            Some(std::ptr::addr_of_mut!(NEXT_GSTAFT)),
        )]);
    }
    if let Some(timezone) = timezone {
        let _ = TIMEZONE.set(timezone);
        hook(&[
            HookSymbol::new("GetLocalTime", my_get_local_time as *const c_void, None),
            HookSymbol::new("GetSystemTime", my_get_system_time as *const c_void, None),
            HookSymbol::new("GetTimeZoneInformation", my_get_tz_info as *const c_void, None),
        ]);
    }
    if keeps_clock {
        hook(&[
            HookSymbol::new("SetLocalTime", my_set_local_time as *const c_void, None),
            HookSymbol::new("SetSystemTime", my_set_system_time as *const c_void, None),
            HookSymbol::new("SetTimeZoneInformation", my_set_tz_info as *const c_void, None),
        ]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_day_that_is_over_early_goes_on_from_one_to_the_next() {
        const HOUR: i64 = 60 * JIFFIES_PER_MINUTE;
        let day = Day::new(22 * 60, 19 * 60).unwrap();
        let start = 1000 * 24 * HOUR + 22 * HOUR;
        assert_eq!(day.seems(start), start);
        assert_eq!(day.seems(start + 12 * HOUR), start + 12 * HOUR * 19 / 24);
        let end = day.seems(start + 24 * HOUR - 1);
        assert!(end < start + 19 * HOUR && end > start + 19 * HOUR - 10, "{end}");
        assert_eq!(day.seems(start + 24 * HOUR), start + 24 * HOUR);
        // One that has all its minutes is as it is.
        let whole = Day::new(0, 1440).unwrap();
        assert_eq!(whole.seems(start + 12345), start + 12345);
    }
}
