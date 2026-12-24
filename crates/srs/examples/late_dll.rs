//! A DLL that a game loads when it already runs, for the integration tests: it opens a device as
//! its own code does, and as code that looks functions up by name does.

use std::ptr;

use windows_sys::Win32::Foundation::{CloseHandle, GENERIC_READ, GENERIC_WRITE, HANDLE};
use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
use windows_sys::Win32::Storage::FileSystem::{CreateFileW, ReadFile, WriteFile, OPEN_EXISTING};
use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleA, GetProcAddress};

type Open = unsafe extern "system" fn(
    *const u16,
    u32,
    u32,
    *const SECURITY_ATTRIBUTES,
    u32,
    u32,
    HANDLE,
) -> HANDLE;

/// Whether the device answers `RAW:hello` to `hello`.
unsafe fn answers(open: Open, path: *const u16) -> bool {
    let access = GENERIC_READ | GENERIC_WRITE;
    let device = open(path, access, 3, ptr::null(), OPEN_EXISTING, 0, ptr::null_mut());
    let (mut answer, mut n) = ([0u8; 64], 0);
    WriteFile(device, b"hello".as_ptr(), 5, &mut n, ptr::null_mut());
    ReadFile(device, answer.as_mut_ptr(), 64, &mut n, ptr::null_mut());
    CloseHandle(device);
    &answer[..n as usize] == b"RAW:hello"
}

/// Bit 0: the device answered when opened with the function that this DLL imports. Bit 1: with
/// the one that it looked up by name.
///
/// # Safety
/// `path` is a nul-terminated string.
#[no_mangle]
pub unsafe extern "system" fn talks(path: *const u16) -> u32 {
    let kernel32 = GetModuleHandleA(c"kernel32.dll".as_ptr().cast());
    let found = GetProcAddress(kernel32, c"CreateFileW".as_ptr().cast());
    let found: Open = std::mem::transmute(found.unwrap());
    u32::from(answers(CreateFileW as Open, path)) | u32::from(answers(found, path)) << 1
}
