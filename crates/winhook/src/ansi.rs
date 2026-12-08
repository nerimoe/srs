//! Strings of the `...A` Win32 functions, which use the system code page and not UTF-8.

use std::ffi::{CStr, CString};
use std::ptr;

use windows_sys::Win32::Globalization::{MultiByteToWideChar, WideCharToMultiByte, CP_ACP};

/// # Safety
/// `s` must point to a NUL-terminated string.
pub unsafe fn ansi_to_wide(s: *const u8) -> Vec<u16> {
    let len = CStr::from_ptr(s.cast()).count_bytes() as i32 + 1;
    let n = MultiByteToWideChar(CP_ACP, 0, s, len, ptr::null_mut(), 0);
    let mut wide = vec![0; n.max(1) as usize];
    MultiByteToWideChar(CP_ACP, 0, s, len, wide.as_mut_ptr(), n);
    wide
}

/// # Safety
/// `s` must point to a NUL-terminated string.
pub unsafe fn ansi_to_string(s: *const u8) -> String {
    let wide = ansi_to_wide(s);
    String::from_utf16_lossy(&wide[..wide.len() - 1])
}

pub fn string_to_ansi(s: &str) -> Option<CString> {
    let wide: Vec<u16> = s.encode_utf16().collect();
    let (src, len, null) = (wide.as_ptr(), wide.len() as i32, ptr::null_mut());
    unsafe {
        let n = WideCharToMultiByte(CP_ACP, 0, src, len, null, 0, ptr::null(), null.cast());
        let mut ansi = vec![0; n as usize];
        WideCharToMultiByte(CP_ACP, 0, src, len, ansi.as_mut_ptr(), n, ptr::null(), null.cast());
        CString::new(ansi).ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrips() {
        for text in ["", r"C:\game.txt"] {
            let ansi = string_to_ansi(text).unwrap();
            assert_eq!(unsafe { ansi_to_string(ansi.as_ptr().cast()) }, text);
        }
    }
}
