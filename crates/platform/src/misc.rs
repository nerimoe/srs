use std::ffi::c_void;
use std::ptr;

use windows_sys::core::HRESULT;
use windows_sys::Win32::Foundation::{BOOL, S_FALSE, S_OK};
use windows_sys::Win32::System::Registry::{HKEY_LOCAL_MACHINE, REG_SZ};

use winhook::dprintf;
use winhook::pe::{hook_table_apply, HookSymbol};
use winhook::reg::{reg_hook_push_key, RegValueEntry};

use crate::config::MiscConfig;

unsafe extern "system" fn hook_exit_windows_ex(_flags: u32, _reason: u32) -> BOOL {
    dprintf!("Misc: Blocked system reboot\n");
    1
}

pub fn init(cfg: &MiscConfig, platform_id: &str) -> HRESULT {
    if !cfg.enable {
        return S_FALSE;
    }

    reg_hook_push_key(
        HKEY_LOCAL_MACHINE,
        r"SYSTEM\SEGA\SystemProperty",
        vec![RegValueEntry::sz("OSVersion", "0_0_0")],
    );

    reg_hook_push_key(
        HKEY_LOCAL_MACHINE,
        r"SYSTEM\SEGA\SystemProperty\static",
        vec![
            RegValueEntry::dword("CpuTempError", 100),
            RegValueEntry::dword("CpuTempWarning", 95),
            RegValueEntry::sz("PlatformId", platform_id),
            RegValueEntry::sz("PlatformName", "ALLS MX2.1"),
        ],
    );

    reg_hook_push_key(
        HKEY_LOCAL_MACHINE,
        r"SYSTEM\SEGA\SystemProperty\Master",
        vec![
            RegValueEntry::dword("AppLoaderCount", 1),
            RegValueEntry::sz("NextProcess", ""),
            RegValueEntry::dynamic("SystemError", REG_SZ, None, None),
        ],
    );

    reg_hook_push_key(
        HKEY_LOCAL_MACHINE,
        r"SYSTEM\SEGA\SystemProperty\wirelessNetwork",
        vec![
            RegValueEntry::sz("main_nic", ""),
            RegValueEntry::sz("extend_nic", ""),
        ],
    );

    reg_hook_push_key(
        HKEY_LOCAL_MACHINE,
        r"SYSTEM\SEGA\SystemProperty\downloadui",
        vec![RegValueEntry::dword("IsDone", 1)],
    );

    if !cfg.allow_reboot {
        let syms = [HookSymbol::new(
            "ExitWindowsEx",
            hook_exit_windows_ex as *const c_void,
            None,
        )];
        unsafe {
            hook_table_apply(ptr::null_mut(), "user32.dll", &syms);
        }
    }

    S_OK
}
