//! What amdaemon asks its own API about the drives of a cabinet. Where the drives are comes from
//! plugins, as paths that lead elsewhere (`winhook::path`): this only tells amdaemon the same.

use std::ffi::c_void;
use std::ptr;
use std::sync::OnceLock;

use winhook::path::path_transform;
use winhook::pe::HookSymbol;
use winhook::procaddr::proc_addr_table_push;

/// Where the game keeps its own files, and where the options are, as wide strings.
static ROOTS: OnceLock<[Vec<u16>; 2]> = OnceLock::new();

fn root(at: usize) -> *const u16 {
    ROOTS.get().map_or(ptr::null(), |roots| roots[at].as_ptr())
}

unsafe extern "C" fn hook_app_root_path() -> *const u16 {
    root(0)
}

unsafe extern "C" fn hook_option_mount_root_path() -> *const u16 {
    root(1)
}

/// Does nothing unless the drive `Y:` of a cabinet leads somewhere.
pub fn init(game_id: &str) {
    // Where amdaemon keeps what belongs to the game, as on a cabinet: `Y:\<game ID>\`.
    let Some(app_root) = path_transform(&format!("Y:\\{game_id}\\")) else {
        return;
    };
    let option = path_transform("C:\\Mount\\Option\\").unwrap_or_default();
    let wide = |text: String| text.encode_utf16().chain([0]).collect();
    let _ = ROOTS.set([wide(app_root), wide(option)]);

    let amdaemon_syms = [
        HookSymbol::new("System_getAppRootPath", hook_app_root_path as *const c_void, None),
        HookSymbol::new(
            "AppImage_getOptionMountRootPath",
            hook_option_mount_root_path as *const c_void,
            None,
        ),
    ];
    proc_addr_table_push(ptr::null_mut(), "amdaemon_api.dll", &amdaemon_syms);
}
