use std::ffi::{c_void, CStr};
use std::ptr;
use std::sync::{Mutex, OnceLock};

use windows_sys::Win32::Foundation::{FARPROC, HMODULE};
use windows_sys::Win32::System::LibraryLoader::{
    GetModuleFileNameW, GetModuleHandleW, GetProcAddress,
};

use crate::pe::{hook_table_apply, HookSymbol};

#[derive(Clone)]
struct ProcAddrEntry {
    dll_lower: String,
    sym_name: String,
    ordinal: u16,
    patch: usize,
}

static ENTRIES: OnceLock<Mutex<Vec<ProcAddrEntry>>> = OnceLock::new();
static mut NEXT_GET_PROC_ADDRESS: *const c_void = ptr::null();

type GetProcAddressFn = unsafe extern "system" fn(HMODULE, *const u8) -> FARPROC;

fn entries() -> &'static Mutex<Vec<ProcAddrEntry>> {
    ENTRIES.get_or_init(|| Mutex::new(Vec::new()))
}

fn ensure_next_gpa() -> GetProcAddressFn {
    unsafe {
        if NEXT_GET_PROC_ADDRESS.is_null() {
            let k32 = GetModuleHandleW(widestr("kernel32.dll").as_ptr());
            if !k32.is_null() {
                if let Some(f) = GetProcAddress(k32, b"GetProcAddress\0".as_ptr()) {
                    NEXT_GET_PROC_ADDRESS = f as *const c_void;
                }
            }
        }
        std::mem::transmute(NEXT_GET_PROC_ADDRESS)
    }
}

fn widestr(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

pub(crate) fn module_basename_lower(hmod: HMODULE) -> Option<String> {
    if hmod.is_null() {
        return None;
    }
    let mut buf = [0u16; 512];
    let len = unsafe { GetModuleFileNameW(hmod, buf.as_mut_ptr(), buf.len() as u32) as usize };
    if len == 0 {
        return None;
    }
    let full = String::from_utf16_lossy(&buf[..len]);
    let base = full.rsplit(['\\', '/']).next().unwrap_or(&full);
    Some(base.to_ascii_lowercase())
}

unsafe extern "system" fn hook_get_proc_address(hmod: HMODULE, proc_name: *const u8) -> FARPROC {
    let real_gpa = ensure_next_gpa();
    if proc_name.is_null() {
        return real_gpa(hmod, proc_name);
    }

    if let Some(mod_lower) = module_basename_lower(hmod) {
        let addr_val = proc_name as usize;
        let is_ordinal = addr_val <= 0xFFFF;
        let name_str = if is_ordinal {
            None
        } else {
            Some(CStr::from_ptr(proc_name as *const i8).to_string_lossy())
        };

        if let Ok(guard) = entries().lock() {
            for e in guard.iter() {
                if e.dll_lower != mod_lower {
                    continue;
                }
                let matched = if is_ordinal {
                    e.ordinal != 0 && e.ordinal == addr_val as u16
                } else {
                    name_str.as_deref() == Some(e.sym_name.as_str())
                };
                if matched {
                    return Some(
                        std::mem::transmute::<usize, unsafe extern "system" fn() -> isize>(e.patch),
                    );
                }
            }
        }
    }

    real_gpa(hmod, proc_name)
}

/// Inserts `GetProcAddress` hook into `target`, or into every loaded module if null.
pub fn proc_addr_insert_hooks(target: HMODULE) {
    let _ = ensure_next_gpa();
    let syms = [HookSymbol::new(
        "GetProcAddress",
        hook_get_proc_address as *const c_void,
        Some(std::ptr::addr_of_mut!(NEXT_GET_PROC_ADDRESS)),
    )];
    unsafe {
        hook_table_apply(target, "kernel32.dll", &syms);
    }
}

/// Registers dynamic `GetProcAddress` overrides for `dll_name` and hooks `target`.
pub fn proc_addr_table_push(target: HMODULE, dll_name: &str, syms: &[HookSymbol]) {
    proc_addr_insert_hooks(target);

    let dll_lower = dll_name.to_ascii_lowercase();
    for sym in syms {
        // Also resolve original pointer if requested and module is already loaded.
        if let Some(link) = sym.link {
            unsafe {
                if (*link).is_null() {
                    let w = widestr(dll_name);
                    let hmod = GetModuleHandleW(w.as_ptr());
                    if !hmod.is_null() {
                        let real_gpa = ensure_next_gpa();
                        let cname = format!("{}\0", sym.name);
                        if let Some(orig) = real_gpa(hmod, cname.as_ptr()) {
                            *link = orig as *const c_void;
                        }
                    }
                }
            }
        }
        proc_addr_push(dll_lower.clone(), sym.name.to_string(), sym.ordinal, sym.patch as usize);
    }
}

/// Makes `GetProcAddress` find `patch` as `sym_name` of `dll_lower`, the name of a DLL in small
/// letters, where the hook for it is.
pub(crate) fn proc_addr_push(dll_lower: String, sym_name: String, ordinal: u16, patch: usize) {
    if let Ok(mut guard) = entries().lock() {
        guard.push(ProcAddrEntry { dll_lower, sym_name, ordinal, patch });
    }
}
