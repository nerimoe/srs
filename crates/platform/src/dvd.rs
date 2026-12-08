use std::ffi::c_void;
use std::ptr;

use windows_sys::core::HRESULT;
use windows_sys::Win32::Foundation::{S_FALSE, S_OK};
use windows_sys::Win32::Storage::FileSystem::QueryDosDeviceW;

use winhook::dprintf;
use winhook::pe::{hook_table_apply, HookSymbol};

use crate::config::DvdConfig;

static mut NEXT_QUERY_DOS_DEVICE_W: *const c_void = ptr::null();

unsafe extern "system" fn hook_query_dos_device_w(
    dev_name: *const u16,
    target_path: *mut u16,
    max_chars: u32,
) -> u32 {
    let next: unsafe extern "system" fn(*const u16, *mut u16, u32) -> u32 =
        if NEXT_QUERY_DOS_DEVICE_W.is_null() {
            QueryDosDeviceW
        } else {
            std::mem::transmute(NEXT_QUERY_DOS_DEVICE_W)
        };

    let n = next(dev_name, target_path, max_chars);
    if n > 0 && !target_path.is_null() {
        let slice = std::slice::from_raw_parts(target_path, n as usize);
        let text = String::from_utf16_lossy(slice);
        if text.contains("CdRom") {
            dprintf!("DVD: Hiding DVD drive\n");
            return 0;
        }
    }
    n
}

pub fn init(cfg: &DvdConfig) -> HRESULT {
    if !cfg.enable {
        return S_FALSE;
    }
    let syms = [HookSymbol::new(
        "QueryDosDeviceW",
        hook_query_dos_device_w as *const c_void,
        Some(std::ptr::addr_of_mut!(NEXT_QUERY_DOS_DEVICE_W)),
    )];
    unsafe {
        hook_table_apply(ptr::null_mut(), "kernel32.dll", &syms);
    }
    dprintf!("DVD: hook enabled\n");
    S_OK
}
