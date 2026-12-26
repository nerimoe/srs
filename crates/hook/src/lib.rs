#![allow(non_snake_case, non_camel_case_types)]

mod transport;

use std::ffi::c_void;
use std::ptr;
use std::sync::atomic::{AtomicUsize, Ordering};

use windows_sys::Win32::Foundation::{BOOL, HMODULE};
use windows_sys::Win32::System::SystemServices::DLL_PROCESS_ATTACH;
use windows_sys::Win32::System::Threading::ExitProcess;
use windows_sys::Win32::UI::WindowsAndMessaging::{MessageBoxW, MB_ICONERROR, MB_TOPMOST};

use bus::ipc::Client;
use platform::{platform_hook_init, PlatformConfig};
use winhook::dprintf;
use winhook::iobuf::failed;
use winhook::process::{process_hijack_startup, ProcessEntryFn};
use winhook::toml::TomlDoc;

static SELF_MOD: AtomicUsize = AtomicUsize::new(0);
static ORIG_STARTUP: AtomicUsize = AtomicUsize::new(0);

/// The game cannot run: says why, also to those who do not look at logs, and ends it.
fn fatal(msg: &str) -> ! {
    dprintf!("srs: {msg}\n");
    let text: Vec<u16> = format!("{msg}\n\nThe log of srs (srs.exe -d) tells more.")
        .encode_utf16()
        .chain([0])
        .collect();
    let title: Vec<u16> = "srs".encode_utf16().chain([0]).collect();
    unsafe {
        MessageBoxW(ptr::null_mut(), text.as_ptr(), title.as_ptr(), MB_ICONERROR | MB_TOPMOST);
        ExitProcess(1)
    };
}

/// Has srs.exe hear of the writes that `winhook::watch` finds, over `client`. Not on the thread
/// that writes: that one only hands over the path. Several writes to a file that are found before
/// srs.exe has heard of the first are told as one.
fn tell_of_writes(client: Client) {
    let (written, told) = std::sync::mpsc::channel::<String>();
    let written = std::sync::Mutex::new(written);
    winhook::watch::watch_set_sink(move |path| {
        let _ = written.lock().unwrap().send(path.to_string());
    });
    let tell = move || {
        while let Ok(first) = told.recv() {
            let mut paths = vec![first];
            paths.extend(told.try_iter());
            paths.dedup();
            for path in paths {
                if client.report_written(&path).is_err() {
                    return;
                }
            }
        }
    };
    let _ = std::thread::Builder::new().name("srs-written".into()).spawn(tell);
}

extern "system" fn pre_startup() -> u32 {
    winhook::log::use_own_console();
    winhook::log::init_logging();
    dprintf!("--- Begin srs hook startup ---\n");

    let pipe_name = match std::env::var("SRS_IPC") {
        Ok(name) if !name.is_empty() => name,
        _ => fatal("SRS_IPC is not set; start the game through srs.exe"),
    };
    let client = match Client::connect(&pipe_name) {
        Ok(client) => client,
        Err(err) => fatal(&format!("cannot connect to srs.exe: {err}")),
    };

    // A process that opens some devices itself and leaves all else to amdaemon gets those and
    // nothing more of srs: no table of plugins, and nothing of the platform.
    if let Ok(ids) = std::env::var(winhook::HOOK_DEVICES) {
        let ids: Vec<&str> = ids.split(',').filter(|id| !id.is_empty()).collect();
        if let Err(hr) = transport::init(&client, Some(&ids)) {
            fatal(&format!("transport failed: 0x{:08x}", hr as u32));
        }
        drop(client);
        dprintf!("---  End  srs hook startup (only {}) ---\n", ids.join(", "));
        return resume();
    }

    let self_mod = SELF_MOD.load(Ordering::Acquire) as HMODULE;
    let doc = match client.config().map(|bytes| TomlDoc::from_bytes(&bytes)) {
        Ok(Some(doc)) => doc,
        Ok(None) => fatal("srs.exe sent malformed settings"),
        Err(err) => fatal(&err),
    };
    let game_id = doc.get_str("platform.game_id", "");
    if game_id.is_empty() {
        fatal("platform.game_id is not set");
    }
    let platform_id = doc.get_str("platform.platform_id", "ACA1");

    let check = |what: &str, hr: i32| {
        if failed(hr) {
            fatal(&format!("{what} failed: 0x{:08x}", hr as u32));
        }
    };

    // What plugins make up of the registry: the hook knows no key by itself.
    for line in doc.get_string_list("registry") {
        if let Err(why) = winhook::reg::reg_hook_push_line(&line) {
            dprintf!("Registry: '{line}': {why}\n");
        }
    }
    // And of where files are.
    let paths = doc.get_string_list("paths");
    for wrong in winhook::path::path_hook_push_lines(paths.iter().map(String::as_str)) {
        dprintf!("Paths: {wrong}\n");
    }
    // And of where names and addresses lead, and of the network that the PC is in.
    let names = doc.get_string_list("names");
    for wrong in winhook::dns::dns_hook_push_lines(names.iter().map(String::as_str)) {
        dprintf!("Names: {wrong}\n");
    }
    let addresses = doc.get_string_list("addresses");
    for wrong in winhook::connect::connect_hook_push_lines(addresses.iter().map(String::as_str)) {
        dprintf!("Addresses: {wrong}\n");
    }
    let network = doc.get_string_list("network");
    if let Err(why) = platform::netenv::install_lines(network.iter().map(String::as_str)) {
        dprintf!("Network: {why}\n");
    }
    // And of the PC itself.
    let pc = doc.get_string_list("pc");
    for wrong in platform::pc::install_lines(pc.iter().map(String::as_str)) {
        dprintf!("PC: {wrong}\n");
    }
    // And of functions of DLLs, some of which say where files are.
    let functions = doc.get_string_list("functions");
    let functions = functions.iter().map(String::as_str);
    for wrong in winhook::functions::functions_hook_push_lines(self_mod, functions) {
        dprintf!("Functions: {wrong}\n");
    }
    // And of the code of the game itself, where the user wants it to be another.
    let patches = doc.get_string_list("patches");
    for said in winhook::patch::patch_apply_lines(patches.iter().map(String::as_str)) {
        dprintf!("Patches: {said}\n");
    }
    // 1. What only the process itself can do
    // And of the windows of a game with Direct3D 9.
    let d3d9 = doc.get_string_list("d3d9");
    let hr = platform_hook_init(&PlatformConfig::load(&doc, &d3d9));
    check("platform", hr);
    // 2. Devices: pure raw Win32 I/O proxies backed by srs.exe over IPC
    if let Err(hr) = transport::init(&client, None) {
        check("transport", hr);
    }

    // And of the files that they want to know of when this process writes to them.
    let watched = doc.get_string_list("watched");
    for wrong in winhook::watch::watch_push_lines(watched.iter().map(String::as_str)) {
        dprintf!("Watched: {wrong}\n");
    }

    // Tell srs.exe which config keys we read so unused-setting warnings cover both processes.
    if let Err(err) = client.report_used_keys(&doc.used_keys()) {
        dprintf!("srs: {err}\n");
    }
    if watched.is_empty() {
        drop(client);
    } else {
        tell_of_writes(client);
    }

    dprintf!("---  End  srs hook startup (game={game_id}, platform={platform_id}) ---\n");
    resume()
}

/// Goes on with what the process was about to do when the hook came in.
fn resume() -> u32 {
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
pub unsafe extern "system" fn DllMain(hmod: HMODULE, reason: u32, _reserved: *mut c_void) -> BOOL {
    if reason != DLL_PROCESS_ATTACH {
        return 1;
    }
    SELF_MOD.store(hmod as usize, Ordering::Release);
    let mut orig: Option<ProcessEntryFn> = None;
    let hr = process_hijack_startup(pre_startup, &mut orig);
    if let Some(f) = orig {
        ORIG_STARTUP.store(f as usize, Ordering::Release);
    }
    if hr >= 0 {
        1
    } else {
        0
    }
}

/// Hosts a DLL of segatools for srs, in a process of its own: `rundll32 <this>,DllHost <args>`.
/// rundll32 calls the one with a W for the arguments as UTF-16.
/// See `dllhost::host`.
///
/// # Safety
/// `args` is a nul-terminated string, as rundll32 passes it.
#[no_mangle]
pub unsafe extern "system" fn DllHostW(
    _window: *mut c_void,
    _instance: *mut c_void,
    args: *const u16,
    _show: i32,
) {
    let len = (0..).take_while(|&i| *args.add(i) != 0).count();
    let args = String::from_utf16_lossy(std::slice::from_raw_parts(args, len));
    dllhost::host::serve(&args)
}
