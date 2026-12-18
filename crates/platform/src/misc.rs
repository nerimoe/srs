use std::ffi::c_void;
use std::ptr;

use windows_sys::core::HRESULT;
use windows_sys::Win32::Foundation::{BOOL, S_OK};

use winhook::dprintf;
use winhook::pe::{hook_table_apply, HookSymbol};

use crate::config::MiscConfig;

unsafe extern "system" fn hook_exit_windows_ex(_flags: u32, _reason: u32) -> BOOL {
    dprintf!("Misc: Blocked system reboot\n");
    1
}

/// What the game expects of the system in the registry comes from plugins, see `winhook::reg`.
pub fn init(cfg: &MiscConfig) -> HRESULT {
    if !cfg.allow_reboot {
        let syms = [HookSymbol::new("ExitWindowsEx", hook_exit_windows_ex as *const c_void, None)];
        unsafe {
            hook_table_apply(ptr::null_mut(), "user32.dll", &syms);
        }
    }

    S_OK
}
