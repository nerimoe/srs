#![allow(non_snake_case, non_camel_case_types, dead_code)]

use std::ffi::c_void;
use std::sync::atomic::{AtomicUsize, Ordering};

use windows_sys::Win32::Foundation::{BOOL, HMODULE};
use windows_sys::Win32::System::SystemServices::DLL_PROCESS_ATTACH;
use windows_sys::Win32::System::Threading::ExitProcess;

use bus::Bus;
use platform::{platform_hook_init, PlatformConfig};
use winhook::dprintf;
use winhook::iobuf::failed;
use winhook::process::{process_hijack_startup, ProcessEntryFn};
use winhook::toml::TomlDoc;

static SELF_MOD: AtomicUsize = AtomicUsize::new(0);
static ORIG_STARTUP: AtomicUsize = AtomicUsize::new(0);

/// Reports settings that do nothing, most likely because they are misspelled. `idle` are
/// plugins that are there but not running, so nobody reads their settings.
fn warn_unused(doc: &TomlDoc, idle: &[String]) {
    for key in doc.unused_keys() {
        let mut parts = key.split('.');
        let unread = match (parts.next(), parts.next(), parts.next()) {
            (Some("plugin"), Some("builtin"), Some(device)) => {
                !doc.get_bool(&format!("device.{device}.enable"), true)
            }
            (Some("plugin"), Some(name), _) => idle.iter().any(|i| i == name),
            _ => false,
        };
        if !unread {
            dprintf!("Config: WARNING: nothing uses '{key}'\n");
        }
    }
}

extern "system" fn pre_startup() -> u32 {
    winhook::log::init_logging();
    dprintf!("--- Begin srs startup ---\n");

    let self_mod = SELF_MOD.load(Ordering::Acquire) as HMODULE;
    let doc: &'static TomlDoc = Box::leak(Box::new(TomlDoc::load_default()));
    let bus: &'static Bus = Box::leak(Box::default());

    let game_id = doc.get_str("platform.game_id", "SDEZ");
    let platform_id = doc.get_str("platform.platform_id", "ACA1");

    let check = |what: &str, hr: i32| {
        if failed(hr) {
            dprintf!("srs: {what} failed: 0x{:08x}\n", hr as u32);
            unsafe { ExitProcess(1) };
        }
    };

    // 1. Arcade OS environment
    let hr = platform_hook_init(&PlatformConfig::load(doc), &game_id, &platform_id, self_mod);
    check("platform", hr);
    // 2. Devices, which only decode commands
    check("devices", devices::init(doc, bus).err().unwrap_or(0));
    // 3. Plugins, which handle them. The first one is built in
    let idle = plugins::load_plugins(doc, &game_id, bus);
    warn_unused(doc, &idle);

    dprintf!("---  End  srs startup (game={game_id}, platform={platform_id}) ---\n");

    let orig_addr = ORIG_STARTUP.load(Ordering::Acquire);
    if orig_addr != 0 {
        unsafe {
            let orig: ProcessEntryFn = std::mem::transmute(orig_addr);
            return orig();
        }
    }
    0
}

#[no_mangle]
pub unsafe extern "system" fn DllMain(
    hmod: HMODULE,
    reason: u32,
    _reserved: *mut c_void,
) -> BOOL {
    if reason != DLL_PROCESS_ATTACH {
        return 1;
    }
    SELF_MOD.store(hmod as usize, Ordering::Release);
    let mut orig: Option<ProcessEntryFn> = None;
    let hr = process_hijack_startup(pre_startup, &mut orig);
    if let Some(f) = orig {
        ORIG_STARTUP.store(f as usize, Ordering::Release);
    }
    if hr >= 0 { 1 } else { 0 }
}

// ============================================================================
// Exported amVideo symbols (Ordinals @1..@4 via hook.def)
// ============================================================================

#[no_mangle]
pub extern "C" fn amDllVideoOpen(ctx: *mut c_void) -> i32 {
    platform::amvideo::am_dll_video_open(ctx)
}

#[no_mangle]
pub extern "C" fn amDllVideoClose(ctx: *mut c_void) -> i32 {
    platform::amvideo::am_dll_video_close(ctx)
}

#[no_mangle]
pub extern "C" fn amDllVideoSetResolution(ctx: *mut c_void, param: *mut c_void) -> i32 {
    platform::amvideo::am_dll_video_set_resolution(ctx, param)
}

#[no_mangle]
pub unsafe extern "C" fn amDllVideoGetVBiosVersion(
    ctx: *mut c_void,
    dest: *mut u8,
    nchars: usize,
) -> i32 {
    platform::amvideo::am_dll_video_get_vbios_version(ctx, dest, nchars)
}
