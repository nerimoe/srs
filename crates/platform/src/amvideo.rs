//! Stands in for the DLL of a cabinet that sets up its screen, and does nothing. It is there for
//! whoever loads [`NAME`], which the game does if the registry says so: see the plugin `amvideo`.

use std::ffi::c_void;

use windows_sys::Win32::Foundation::HMODULE;

use winhook::dll::dll_hook_push;
use winhook::dprintf;

const NAME: &str = "$amvideo";

pub fn init(redir_mod: HMODULE) {
    dll_hook_push(redir_mod, NAME);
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
