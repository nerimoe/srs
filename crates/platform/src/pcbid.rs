use std::ffi::c_void;
use std::ptr;
use std::sync::OnceLock;

use windows_sys::core::HRESULT;
use windows_sys::Win32::Foundation::{
    SetLastError, BOOL, ERROR_INSUFFICIENT_BUFFER, ERROR_INVALID_PARAMETER, ERROR_SUCCESS,
    E_INVALIDARG, S_FALSE, S_OK,
};

use winhook::dprintf;
use winhook::pe::{hook_table_apply, HookSymbol};

use crate::config::PcbidConfig;

static SERIAL_NO: OnceLock<String> = OnceLock::new();

unsafe extern "system" fn hook_get_computer_name_a(dest: *mut u8, len: *mut u32) -> BOOL {
    if dest.is_null() || len.is_null() {
        SetLastError(ERROR_INVALID_PARAMETER);
        return 0;
    }
    let serial = SERIAL_NO.get().map(|s| s.as_str()).unwrap_or("ACAE01A99999999");
    let required = (serial.len() + 1) as u32;
    if *len < required {
        *len = required;
        SetLastError(ERROR_INSUFFICIENT_BUFFER);
        return 0;
    }
    dprintf!("Pcbid: Get PCB serial -> {serial}\n");
    ptr::copy_nonoverlapping(serial.as_ptr(), dest, serial.len());
    *dest.add(serial.len()) = 0;
    *len = serial.len() as u32;
    SetLastError(ERROR_SUCCESS);
    1
}

pub fn init(cfg: &PcbidConfig) -> HRESULT {
    if !cfg.enable {
        return S_FALSE;
    }
    if cfg.serial_no.len() != 15 {
        dprintf!("Pcbid: ERROR: serialNo must be 15 chars (e.g. ACAE01A99999999)\n");
        return E_INVALIDARG;
    }
    let _ = SERIAL_NO.set(cfg.serial_no.clone());
    let syms = [HookSymbol::new(
        "GetComputerNameA",
        hook_get_computer_name_a as *const c_void,
        None,
    )];
    unsafe {
        hook_table_apply(ptr::null_mut(), "kernel32.dll", &syms);
    }
    S_OK
}
