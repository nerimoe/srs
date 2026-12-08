use std::ffi::c_void;

use windows_sys::core::HRESULT;
use windows_sys::Win32::Foundation::{HMODULE, S_FALSE, S_OK};
use windows_sys::Win32::System::Registry::HKEY_LOCAL_MACHINE;

use winhook::dll::dll_hook_push;
use winhook::dprintf;
use winhook::reg::{reg_hook_push_key, RegValueEntry};

use crate::config::AmvideoConfig;

const AMVIDEO_DLL_NAME: &str = "$amvideo";

pub fn init(cfg: &AmvideoConfig, redir_mod: HMODULE) -> HRESULT {
    if !cfg.enable {
        return S_FALSE;
    }

    reg_hook_push_key(
        HKEY_LOCAL_MACHINE,
        r"SYSTEM\SEGA\SystemProperty\amVideo",
        vec![
            RegValueEntry::sz("name", AMVIDEO_DLL_NAME),
            RegValueEntry::sz("name_x86", AMVIDEO_DLL_NAME),
        ],
    );

    reg_hook_push_key(
        HKEY_LOCAL_MACHINE,
        r"SYSTEM\SEGA\SystemProperty\sgsetdisplaysetting\CurrentSetting",
        vec![
            RegValueEntry::sz("monitor_setting_1", "0"),
            RegValueEntry::sz("monitor_setting_2", "0"),
            RegValueEntry::dword("port_1", 1),
            RegValueEntry::dword("port_2", 1),
            RegValueEntry::dword("port_3", 1),
            RegValueEntry::dword("port_4", 1),
            RegValueEntry::dword("port_5", 1),
            RegValueEntry::dword("port_6", 1),
            RegValueEntry::dword("port_7", 1),
            RegValueEntry::dword("port_8", 1),
            RegValueEntry::sz("resolution_1", "1920x1080"),
            RegValueEntry::sz("resolution_2", "1920x1080"),
            RegValueEntry::dword("use_segatiming", 0),
        ],
    );

    dll_hook_push(redir_mod, AMVIDEO_DLL_NAME);
    S_OK
}

pub extern "C" fn am_dll_video_open(_ctx: *mut c_void) -> i32 {
    dprintf!("AmVideo: amDllVideoOpen\n");
    0
}

pub extern "C" fn am_dll_video_close(_ctx: *mut c_void) -> i32 {
    dprintf!("AmVideo: amDllVideoClose\n");
    0
}

pub extern "C" fn am_dll_video_set_resolution(_ctx: *mut c_void, _param: *mut c_void) -> i32 {
    dprintf!("AmVideo: amDllVideoSetResolution\n");
    0
}

pub unsafe extern "C" fn am_dll_video_get_vbios_version(
    _ctx: *mut c_void,
    dest: *mut u8,
    nchars: usize,
) -> i32 {
    dprintf!("AmVideo: amDllVideoGetVBiosVersion\n");
    let ver = b"01.02.03.04.05\0";
    if !dest.is_null() && nchars >= ver.len() {
        std::ptr::copy_nonoverlapping(ver.as_ptr(), dest, ver.len());
    }
    0
}
