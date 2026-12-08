use std::ffi::{c_void, CStr};
use std::ptr;
use std::sync::{Mutex, OnceLock};

use windows_sys::Win32::Foundation::{
    FreeLibrary, SetLastError, BOOL, ERROR_INVALID_PARAMETER, ERROR_SUCCESS, HANDLE, HMODULE,
};
use windows_sys::Win32::System::LibraryLoader::{
    GetModuleHandleA, GetModuleHandleW, GetProcAddress, LoadLibraryA, LoadLibraryExA,
    LoadLibraryExW, LoadLibraryW,
};

use crate::pe::{hook_table_apply, HookSymbol};

struct DllRedir {
    name_lower: String,
    redir_mod: usize,
}

static REDIRS: OnceLock<Mutex<Vec<DllRedir>>> = OnceLock::new();
static INIT: OnceLock<()> = OnceLock::new();

static mut NEXT_FREE_LIBRARY: *const c_void = ptr::null();
static mut NEXT_GET_MODULE_HANDLE_A: *const c_void = ptr::null();
static mut NEXT_GET_MODULE_HANDLE_W: *const c_void = ptr::null();
static mut NEXT_LOAD_LIBRARY_A: *const c_void = ptr::null();
static mut NEXT_LOAD_LIBRARY_W: *const c_void = ptr::null();
static mut NEXT_LOAD_LIBRARY_EX_A: *const c_void = ptr::null();
static mut NEXT_LOAD_LIBRARY_EX_W: *const c_void = ptr::null();

fn redirs() -> &'static Mutex<Vec<DllRedir>> {
    REDIRS.get_or_init(|| Mutex::new(Vec::new()))
}

fn search_redir(name: &str) -> Option<HMODULE> {
    let lower = name.to_ascii_lowercase();
    let base = lower
        .rsplit(|c| c == '\\' || c == '/')
        .next()
        .unwrap_or(&lower);
    let guard = redirs().lock().ok()?;
    for r in guard.iter() {
        if r.name_lower == lower || r.name_lower == base {
            return Some(r.redir_mod as HMODULE);
        }
    }
    None
}

fn is_redir_mod(hmod: HMODULE) -> bool {
    let val = hmod as usize;
    redirs()
        .lock()
        .map(|g| g.iter().any(|r| r.redir_mod == val))
        .unwrap_or(false)
}

unsafe fn wstr_to_string(ptr: *const u16) -> String {
    let mut len = 0usize;
    while *ptr.add(len) != 0 {
        len += 1;
    }
    String::from_utf16_lossy(std::slice::from_raw_parts(ptr, len))
}

unsafe extern "system" fn hook_free_library(hmod: HMODULE) -> BOOL {
    if is_redir_mod(hmod) {
        SetLastError(ERROR_SUCCESS);
        return 1;
    }
    let next: unsafe extern "system" fn(HMODULE) -> BOOL = std::mem::transmute(NEXT_FREE_LIBRARY);
    next(hmod)
}

unsafe extern "system" fn hook_get_module_handle_a(name: *const u8) -> HMODULE {
    if !name.is_null() {
        let s = CStr::from_ptr(name as *const i8).to_string_lossy();
        if let Some(m) = search_redir(&s) {
            SetLastError(ERROR_SUCCESS);
            return m;
        }
    }
    let next: unsafe extern "system" fn(*const u8) -> HMODULE =
        std::mem::transmute(NEXT_GET_MODULE_HANDLE_A);
    next(name)
}

unsafe extern "system" fn hook_get_module_handle_w(name: *const u16) -> HMODULE {
    if !name.is_null() {
        let s = wstr_to_string(name);
        if let Some(m) = search_redir(&s) {
            SetLastError(ERROR_SUCCESS);
            return m;
        }
    }
    let next: unsafe extern "system" fn(*const u16) -> HMODULE =
        std::mem::transmute(NEXT_GET_MODULE_HANDLE_W);
    next(name)
}

unsafe extern "system" fn hook_load_library_a(name: *const u8) -> HMODULE {
    if name.is_null() {
        SetLastError(ERROR_INVALID_PARAMETER);
        return ptr::null_mut();
    }
    let s = CStr::from_ptr(name as *const i8).to_string_lossy();
    if let Some(m) = search_redir(&s) {
        SetLastError(ERROR_SUCCESS);
        return m;
    }
    let next: unsafe extern "system" fn(*const u8) -> HMODULE =
        std::mem::transmute(NEXT_LOAD_LIBRARY_A);
    next(name)
}

unsafe extern "system" fn hook_load_library_w(name: *const u16) -> HMODULE {
    if name.is_null() {
        SetLastError(ERROR_INVALID_PARAMETER);
        return ptr::null_mut();
    }
    let s = wstr_to_string(name);
    if let Some(m) = search_redir(&s) {
        SetLastError(ERROR_SUCCESS);
        return m;
    }
    let next: unsafe extern "system" fn(*const u16) -> HMODULE =
        std::mem::transmute(NEXT_LOAD_LIBRARY_W);
    next(name)
}

unsafe extern "system" fn hook_load_library_ex_a(
    name: *const u8,
    file: HANDLE,
    flags: u32,
) -> HMODULE {
    if name.is_null() {
        SetLastError(ERROR_INVALID_PARAMETER);
        return ptr::null_mut();
    }
    let s = CStr::from_ptr(name as *const i8).to_string_lossy();
    if let Some(m) = search_redir(&s) {
        SetLastError(ERROR_SUCCESS);
        return m;
    }
    let next: unsafe extern "system" fn(*const u8, HANDLE, u32) -> HMODULE =
        std::mem::transmute(NEXT_LOAD_LIBRARY_EX_A);
    next(name, file, flags)
}

unsafe extern "system" fn hook_load_library_ex_w(
    name: *const u16,
    file: HANDLE,
    flags: u32,
) -> HMODULE {
    if name.is_null() {
        SetLastError(ERROR_INVALID_PARAMETER);
        return ptr::null_mut();
    }
    let s = wstr_to_string(name);
    if let Some(m) = search_redir(&s) {
        SetLastError(ERROR_SUCCESS);
        return m;
    }
    let next: unsafe extern "system" fn(*const u16, HANDLE, u32) -> HMODULE =
        std::mem::transmute(NEXT_LOAD_LIBRARY_EX_W);
    next(name, file, flags)
}

fn dll_hook_init() {
    INIT.get_or_init(|| unsafe {
        let k32: Vec<u16> = "kernel32.dll\0".encode_utf16().collect();
        let hmod = GetModuleHandleW(k32.as_ptr());
        if !hmod.is_null() {
            NEXT_FREE_LIBRARY = GetProcAddress(hmod, b"FreeLibrary\0".as_ptr())
                .map(|f| f as *const c_void)
                .unwrap_or(FreeLibrary as *const c_void);
            NEXT_GET_MODULE_HANDLE_A = GetProcAddress(hmod, b"GetModuleHandleA\0".as_ptr())
                .map(|f| f as *const c_void)
                .unwrap_or(GetModuleHandleA as *const c_void);
            NEXT_GET_MODULE_HANDLE_W = GetProcAddress(hmod, b"GetModuleHandleW\0".as_ptr())
                .map(|f| f as *const c_void)
                .unwrap_or(GetModuleHandleW as *const c_void);
            NEXT_LOAD_LIBRARY_A = GetProcAddress(hmod, b"LoadLibraryA\0".as_ptr())
                .map(|f| f as *const c_void)
                .unwrap_or(LoadLibraryA as *const c_void);
            NEXT_LOAD_LIBRARY_W = GetProcAddress(hmod, b"LoadLibraryW\0".as_ptr())
                .map(|f| f as *const c_void)
                .unwrap_or(LoadLibraryW as *const c_void);
            NEXT_LOAD_LIBRARY_EX_A = GetProcAddress(hmod, b"LoadLibraryExA\0".as_ptr())
                .map(|f| f as *const c_void)
                .unwrap_or(LoadLibraryExA as *const c_void);
            NEXT_LOAD_LIBRARY_EX_W = GetProcAddress(hmod, b"LoadLibraryExW\0".as_ptr())
                .map(|f| f as *const c_void)
                .unwrap_or(LoadLibraryExW as *const c_void);
        }

        dll_hook_insert_hooks(ptr::null_mut());
    });
}

pub fn dll_hook_insert_hooks(target: HMODULE) {
    let syms = [
        HookSymbol::new(
            "FreeLibrary",
            hook_free_library as *const c_void,
            Some(std::ptr::addr_of_mut!(NEXT_FREE_LIBRARY)),
        ),
        HookSymbol::new(
            "GetModuleHandleA",
            hook_get_module_handle_a as *const c_void,
            Some(std::ptr::addr_of_mut!(NEXT_GET_MODULE_HANDLE_A)),
        ),
        HookSymbol::new(
            "GetModuleHandleW",
            hook_get_module_handle_w as *const c_void,
            Some(std::ptr::addr_of_mut!(NEXT_GET_MODULE_HANDLE_W)),
        ),
        HookSymbol::new(
            "LoadLibraryA",
            hook_load_library_a as *const c_void,
            Some(std::ptr::addr_of_mut!(NEXT_LOAD_LIBRARY_A)),
        ),
        HookSymbol::new(
            "LoadLibraryW",
            hook_load_library_w as *const c_void,
            Some(std::ptr::addr_of_mut!(NEXT_LOAD_LIBRARY_W)),
        ),
        HookSymbol::new(
            "LoadLibraryExA",
            hook_load_library_ex_a as *const c_void,
            Some(std::ptr::addr_of_mut!(NEXT_LOAD_LIBRARY_EX_A)),
        ),
        HookSymbol::new(
            "LoadLibraryExW",
            hook_load_library_ex_w as *const c_void,
            Some(std::ptr::addr_of_mut!(NEXT_LOAD_LIBRARY_EX_W)),
        ),
    ];
    unsafe {
        hook_table_apply(target, "kernel32.dll", &syms);
    }
}

/// Redirects `LoadLibrary*` / `GetModuleHandle*` requests for `name` to `redir_mod`.
pub fn dll_hook_push(redir_mod: HMODULE, name: &str) {
    dll_hook_init();
    if let Ok(mut guard) = redirs().lock() {
        guard.push(DllRedir {
            name_lower: name.to_ascii_lowercase(),
            redir_mod: redir_mod as usize,
        });
    }
}
