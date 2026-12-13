//! Named pipes in message mode, which both sides use.

use std::ptr;

use windows_sys::Win32::Foundation::{GetLastError, ERROR_MORE_DATA, HANDLE};
use windows_sys::Win32::Storage::FileSystem::{ReadFile, WriteFile};

/// The longest message: a call of segatools never comes near.
const CHUNK: usize = 64 * 1024;

pub fn name(base: &str, which: &str) -> Vec<u16> {
    format!(r"\\.\pipe\{base}.{which}").encode_utf16().chain([0]).collect()
}

/// A whole message, `None` once the other side is gone.
pub fn read(pipe: HANDLE) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    loop {
        let start = out.len();
        out.resize(start + CHUNK, 0);
        let mut read = 0u32;
        let ok = unsafe {
            ReadFile(
                pipe,
                out[start..].as_mut_ptr().cast(),
                CHUNK as u32,
                &mut read,
                ptr::null_mut(),
            )
        };
        out.truncate(start + read as usize);
        if ok != 0 {
            return Some(out);
        }
        if unsafe { GetLastError() } != ERROR_MORE_DATA {
            return None;
        }
    }
}

pub fn write(pipe: HANDLE, data: &[u8]) -> bool {
    let mut written = 0u32;
    let ok = unsafe {
        WriteFile(pipe, data.as_ptr().cast(), data.len() as u32, &mut written, ptr::null_mut())
    };
    ok != 0 && written as usize == data.len()
}
