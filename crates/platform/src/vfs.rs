use std::ffi::c_void;
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::OnceLock;

use windows_sys::core::HRESULT;
use windows_sys::Win32::Foundation::{E_FAIL, S_FALSE, S_OK};
use windows_sys::Win32::System::Registry::HKEY_LOCAL_MACHINE;

use winhook::dprintf;
use winhook::path::path_hook_push;
use winhook::pe::HookSymbol;
use winhook::procaddr::proc_addr_table_push;
use winhook::reg::{reg_hook_push_key, RegValueEntry};

use crate::config::VfsConfig;

struct VfsPaths {
    amfs: String,
    appdata: String,
    option: String,
    user_home: String,
    option_wide: Vec<u16>,
    app_root_wide: Vec<u16>,
}

static VFS: OnceLock<VfsPaths> = OnceLock::new();

fn normalize_dir(raw: &str, use_rel_env: bool) -> String {
    let mut pb = PathBuf::from(raw.trim());
    if pb.is_relative() {
        if use_rel_env {
            if let Ok(base) = std::env::var("SEGATOOLS_VFS_RELATIVE_PATH") {
                if !base.is_empty() {
                    pb = PathBuf::from(base).join(pb);
                }
            }
        }
        if let Ok(cwd) = std::env::current_dir() {
            pb = cwd.join(pb);
        }
    }
    let mut s = pb.to_string_lossy().replace('/', "\\");
    if !s.ends_with('\\') {
        s.push('\\');
    }
    s
}

fn replace_prefix_ci(src: &str, prefix: &str, replacement: &str) -> Option<String> {
    let src_norm = src.replace('/', "\\");
    let (head, rest) = src_norm.split_at_checked(prefix.len())?;
    if !head.eq_ignore_ascii_case(prefix) {
        return None;
    }
    if !rest.is_empty() && !rest.starts_with('\\') {
        return None;
    }
    let rest = rest.trim_start_matches('\\');
    Some(format!("{replacement}{rest}"))
}

unsafe extern "C" fn hook_app_root_path() -> *const u16 {
    VFS.get().map(|v| v.app_root_wide.as_ptr()).unwrap_or(ptr::null())
}

unsafe extern "C" fn hook_option_mount_root_path() -> *const u16 {
    VFS.get().map(|v| v.option_wide.as_ptr()).unwrap_or(ptr::null())
}

pub fn init(cfg: &VfsConfig, game_id: &str) -> HRESULT {
    if !cfg.enable {
        return S_FALSE;
    }

    if cfg.amfs.trim().is_empty() {
        dprintf!("Vfs: FATAL: [vfs] amfs path not specified in INI\n");
        return E_FAIL;
    }
    if cfg.appdata.trim().is_empty() {
        dprintf!("Vfs: FATAL: [vfs] appdata path not specified in INI\n");
        return E_FAIL;
    }

    let amfs = normalize_dir(&cfg.amfs, true);
    let appdata = normalize_dir(&cfg.appdata, true);
    let option = match cfg.option.trim() {
        "" => {
            dprintf!("Vfs: WARNING: [vfs] option path not specified\n");
            String::new()
        }
        option => normalize_dir(option, true),
    };

    let user_home = std::env::var("USERPROFILE")
        .map(|p| normalize_dir(&p, false))
        .unwrap_or_else(|_| normalize_dir(".", false));

    // What is missing is made, empty: the game fills in appdata, and an empty option is fine.
    // Without an ICF in amfs, amdaemon says so itself (error 4105).
    for (what, dir) in [("amfs", &amfs), ("appdata", &appdata), ("option", &option)] {
        if dir.is_empty() || Path::new(dir).is_dir() {
            continue;
        }
        if let Err(e) = std::fs::create_dir_all(dir) {
            dprintf!("Vfs: FATAL: cannot make the {what} folder {dir}: {e}\n");
            return E_FAIL;
        }
        dprintf!("Vfs: made the {what} folder {dir}\n");
    }
    let _ = std::fs::create_dir_all(Path::new(&user_home).join("temp"));

    // Where amdaemon keeps what belongs to the game, as on a cabinet: `Y:\<game ID>\`.
    let app_root = format!("{appdata}{game_id}\\");

    let paths = VfsPaths {
        amfs: amfs.clone(),
        appdata: appdata.clone(),
        option: option.clone(),
        user_home: user_home.clone(),
        option_wide: option.encode_utf16().chain(std::iter::once(0)).collect(),
        app_root_wide: app_root.encode_utf16().chain(std::iter::once(0)).collect(),
    };
    let _ = VFS.set(paths);

    path_hook_push(Box::new(|src: &str| {
        let v = VFS.get()?;
        // E:\tmpIcf.icf -> appdata\tmpIcf.icf
        if src.replace('/', "\\").eq_ignore_ascii_case(r"E:\tmpIcf.icf") {
            return Some(format!("{}tmpIcf.icf", v.appdata));
        }
        // E: -> amfs, Y: -> appdata
        let bytes = src.as_bytes();
        if bytes.len() >= 2 && bytes[1] == b':' {
            match bytes[0] {
                b'e' | b'E' => {
                    let rest = src[2..].trim_start_matches(['\\', '/']);
                    return Some(format!("{}{rest}", v.amfs));
                }
                b'y' | b'Y' => {
                    let rest = src[2..].trim_start_matches(['\\', '/']);
                    return Some(format!("{}{rest}", v.appdata));
                }
                _ => {}
            }
        }
        if let Some(m) = replace_prefix_ci(src, r"C:\Documents and Settings\AppUser", &v.user_home)
        {
            return Some(m);
        }
        if let Some(m) = replace_prefix_ci(src, r"C:\Users\AppUser", &v.user_home) {
            return Some(m);
        }
        if !v.option.is_empty() {
            if let Some(m) = replace_prefix_ci(src, r"C:\Mount\Option", &v.option) {
                return Some(m);
            }
        }
        None
    }));

    reg_hook_push_key(
        HKEY_LOCAL_MACHINE,
        r"SYSTEM\SEGA\SystemProperty\mount",
        // The drives of a cabinet, which the paths above lead to the folders.
        vec![RegValueEntry::sz("AMFS", "E:\\"), RegValueEntry::sz("APPDATA", "Y:\\")],
    );

    let amdaemon_syms = [
        HookSymbol::new("System_getAppRootPath", hook_app_root_path as *const c_void, None),
        HookSymbol::new(
            "AppImage_getOptionMountRootPath",
            hook_option_mount_root_path as *const c_void,
            None,
        ),
    ];
    proc_addr_table_push(ptr::null_mut(), "amdaemon_api.dll", &amdaemon_syms);

    S_OK
}
