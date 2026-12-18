use std::ffi::{c_void, CString};
use std::ptr;
use std::sync::{Mutex, OnceLock};

use windows_sys::Win32::Foundation::{BOOL, HANDLE, HMODULE};
use windows_sys::Win32::Storage::FileSystem::{
    CopyFileA, CopyFileW, CreateDirectoryA, CreateDirectoryW, DeleteFileA, DeleteFileW,
    FindFirstFileA, FindFirstFileExA, FindFirstFileExW, FindFirstFileW, GetFileAttributesA,
    GetFileAttributesExA, GetFileAttributesExW, GetFileAttributesW, MoveFileA, MoveFileExA,
    MoveFileExW, MoveFileW, RemoveDirectoryA, RemoveDirectoryW, SetFileAttributesA,
    SetFileAttributesW,
};
use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};

use crate::ansi::{ansi_to_string, string_to_ansi};
use crate::iohook::iohook_init;
use crate::pe::{hook_table_apply, HookSymbol};

pub type PathTransformFn = Box<dyn Fn(&str) -> Option<String> + Send + Sync>;

static HOOKS: OnceLock<Mutex<Vec<PathTransformFn>>> = OnceLock::new();
static INIT: OnceLock<()> = OnceLock::new();

static mut NEXT_CREATE_DIR_A: *const c_void = ptr::null();
static mut NEXT_CREATE_DIR_W: *const c_void = ptr::null();
static mut NEXT_DELETE_FILE_A: *const c_void = ptr::null();
static mut NEXT_DELETE_FILE_W: *const c_void = ptr::null();
static mut NEXT_REMOVE_DIR_A: *const c_void = ptr::null();
static mut NEXT_REMOVE_DIR_W: *const c_void = ptr::null();
static mut NEXT_FIND_FIRST_A: *const c_void = ptr::null();
static mut NEXT_FIND_FIRST_W: *const c_void = ptr::null();
static mut NEXT_FIND_FIRST_EX_A: *const c_void = ptr::null();
static mut NEXT_FIND_FIRST_EX_W: *const c_void = ptr::null();
static mut NEXT_GET_ATTR_A: *const c_void = ptr::null();
static mut NEXT_GET_ATTR_W: *const c_void = ptr::null();
static mut NEXT_GET_ATTR_EX_A: *const c_void = ptr::null();
static mut NEXT_GET_ATTR_EX_W: *const c_void = ptr::null();
static mut NEXT_SET_ATTR_A: *const c_void = ptr::null();
static mut NEXT_SET_ATTR_W: *const c_void = ptr::null();
static mut NEXT_MOVE_FILE_A: *const c_void = ptr::null();
static mut NEXT_MOVE_FILE_W: *const c_void = ptr::null();
static mut NEXT_MOVE_FILE_EX_A: *const c_void = ptr::null();
static mut NEXT_MOVE_FILE_EX_W: *const c_void = ptr::null();
static mut NEXT_COPY_FILE_A: *const c_void = ptr::null();
static mut NEXT_COPY_FILE_W: *const c_void = ptr::null();

fn hooks() -> &'static Mutex<Vec<PathTransformFn>> {
    HOOKS.get_or_init(|| Mutex::new(Vec::new()))
}

pub fn path_hook_push(transform: PathTransformFn) {
    path_hook_init();
    if let Ok(mut g) = hooks().lock() {
        g.push(transform);
    }
}

/// Where `src` is when paths that start with `from` are at `to` instead: `None` if it does not
/// start with it. Case and the kind of slash do not matter. `from` ends where a part of the path
/// does, or is a drive such as `E:`; a `to` that ends in `\` is a folder that the rest goes into.
pub fn redirect(src: &str, from: &str, to: &str) -> Option<String> {
    let src = src.replace('/', "\\");
    let from = from.replace('/', "\\");
    let from = if from.len() > 3 { from.trim_end_matches('\\') } else { from.as_str() };
    let (head, rest) = src.split_at_checked(from.len())?;
    let whole = rest.is_empty() || rest.starts_with('\\') || from.ends_with([':', '\\']);
    if !head.eq_ignore_ascii_case(from) || !whole {
        return None;
    }
    let rest = rest.trim_start_matches('\\');
    Some(match (rest.is_empty(), to.ends_with('\\')) {
        (true, _) => to.to_string(),
        (false, true) => format!("{to}{rest}"),
        (false, false) => format!("{to}\\{rest}"),
    })
}

/// A redirection as one line of text, which is how srs.exe tells of them: `<from> <to>`, with
/// `%20` for a space and `%25` for a `%` in `from`, and `to` up to the end of the line.
pub fn parse_line(line: &str) -> Result<(String, String), String> {
    let (from, to) = line.trim().split_once(' ').ok_or("there is no path to go to")?;
    let from = from.replace("%20", " ").replace("%25", "%");
    match (from.is_empty(), to.trim().is_empty()) {
        (false, false) => Ok((from, to.trim().to_string())),
        _ => Err("a path is empty".into()),
    }
}

/// Redirects by the `lines`, see [`parse_line`] and [`redirect`]: of those that fit a path, the one
/// with the longest `from` counts. Returns what is wrong with the lines that cannot be read.
pub fn path_hook_push_lines<'a>(lines: impl Iterator<Item = &'a str>) -> Vec<String> {
    let (mut rules, mut wrong) = (Vec::new(), Vec::new());
    for line in lines {
        match parse_line(line) {
            Ok(rule) => rules.push(rule),
            Err(why) => wrong.push(format!("'{line}': {why}")),
        }
    }
    if rules.is_empty() {
        return wrong;
    }
    rules.sort_by_key(|(from, _)| std::cmp::Reverse(from.len()));
    path_hook_push(Box::new(move |src| {
        rules.iter().find_map(|(from, to)| redirect(src, from, to))
    }));
    wrong
}

pub fn path_transform(src: &str) -> Option<String> {
    let g = hooks().lock().ok()?;
    for f in g.iter() {
        if let Some(mapped) = f(src) {
            return Some(mapped);
        }
    }
    None
}

unsafe fn wstr_to_string(p: *const u16) -> String {
    if p.is_null() {
        return String::new();
    }
    let mut len = 0;
    while *p.add(len) != 0 {
        len += 1;
    }
    String::from_utf16_lossy(std::slice::from_raw_parts(p, len))
}

fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

unsafe fn transform_w(p: *const u16) -> Option<Vec<u16>> {
    if p.is_null() {
        return None;
    }
    let s = wstr_to_string(p);
    path_transform(&s).map(|m| to_wide(&m))
}

unsafe fn transform_a(p: *const u8) -> Option<CString> {
    if p.is_null() {
        return None;
    }
    path_transform(&ansi_to_string(p)).and_then(|m| string_to_ansi(&m))
}

unsafe extern "system" fn hook_create_dir_w(name: *const u16, sec: *const c_void) -> BOOL {
    let mapped = transform_w(name);
    let ptr = mapped.as_ref().map(|v| v.as_ptr()).unwrap_or(name);
    let next: unsafe extern "system" fn(*const u16, *const c_void) -> BOOL =
        std::mem::transmute(NEXT_CREATE_DIR_W);
    next(ptr, sec)
}

unsafe extern "system" fn hook_create_dir_a(name: *const u8, sec: *const c_void) -> BOOL {
    let mapped = transform_a(name);
    let ptr = mapped.as_ref().map(|v| v.as_ptr() as *const u8).unwrap_or(name);
    let next: unsafe extern "system" fn(*const u8, *const c_void) -> BOOL =
        std::mem::transmute(NEXT_CREATE_DIR_A);
    next(ptr, sec)
}

unsafe extern "system" fn hook_delete_file_w(name: *const u16) -> BOOL {
    let mapped = transform_w(name);
    let ptr = mapped.as_ref().map(|v| v.as_ptr()).unwrap_or(name);
    let next: unsafe extern "system" fn(*const u16) -> BOOL =
        std::mem::transmute(NEXT_DELETE_FILE_W);
    next(ptr)
}

unsafe extern "system" fn hook_delete_file_a(name: *const u8) -> BOOL {
    let mapped = transform_a(name);
    let ptr = mapped.as_ref().map(|v| v.as_ptr() as *const u8).unwrap_or(name);
    let next: unsafe extern "system" fn(*const u8) -> BOOL =
        std::mem::transmute(NEXT_DELETE_FILE_A);
    next(ptr)
}

unsafe extern "system" fn hook_remove_dir_w(name: *const u16) -> BOOL {
    let mapped = transform_w(name);
    let ptr = mapped.as_ref().map(|v| v.as_ptr()).unwrap_or(name);
    let next: unsafe extern "system" fn(*const u16) -> BOOL =
        std::mem::transmute(NEXT_REMOVE_DIR_W);
    next(ptr)
}

unsafe extern "system" fn hook_remove_dir_a(name: *const u8) -> BOOL {
    let mapped = transform_a(name);
    let ptr = mapped.as_ref().map(|v| v.as_ptr() as *const u8).unwrap_or(name);
    let next: unsafe extern "system" fn(*const u8) -> BOOL = std::mem::transmute(NEXT_REMOVE_DIR_A);
    next(ptr)
}

unsafe extern "system" fn hook_find_first_w(name: *const u16, data: *mut c_void) -> HANDLE {
    let mapped = transform_w(name);
    let ptr = mapped.as_ref().map(|v| v.as_ptr()).unwrap_or(name);
    let next: unsafe extern "system" fn(*const u16, *mut c_void) -> HANDLE =
        std::mem::transmute(NEXT_FIND_FIRST_W);
    next(ptr, data)
}

unsafe extern "system" fn hook_find_first_a(name: *const u8, data: *mut c_void) -> HANDLE {
    let mapped = transform_a(name);
    let ptr = mapped.as_ref().map(|v| v.as_ptr() as *const u8).unwrap_or(name);
    let next: unsafe extern "system" fn(*const u8, *mut c_void) -> HANDLE =
        std::mem::transmute(NEXT_FIND_FIRST_A);
    next(ptr, data)
}

unsafe extern "system" fn hook_find_first_ex_w(
    name: *const u16,
    lvl: i32,
    data: *mut c_void,
    op: i32,
    filter: *mut c_void,
    flags: u32,
) -> HANDLE {
    let mapped = transform_w(name);
    let ptr = mapped.as_ref().map(|v| v.as_ptr()).unwrap_or(name);
    let next: unsafe extern "system" fn(
        *const u16,
        i32,
        *mut c_void,
        i32,
        *mut c_void,
        u32,
    ) -> HANDLE = std::mem::transmute(NEXT_FIND_FIRST_EX_W);
    next(ptr, lvl, data, op, filter, flags)
}

unsafe extern "system" fn hook_find_first_ex_a(
    name: *const u8,
    lvl: i32,
    data: *mut c_void,
    op: i32,
    filter: *mut c_void,
    flags: u32,
) -> HANDLE {
    let mapped = transform_a(name);
    let ptr = mapped.as_ref().map(|v| v.as_ptr() as *const u8).unwrap_or(name);
    let next: unsafe extern "system" fn(
        *const u8,
        i32,
        *mut c_void,
        i32,
        *mut c_void,
        u32,
    ) -> HANDLE = std::mem::transmute(NEXT_FIND_FIRST_EX_A);
    next(ptr, lvl, data, op, filter, flags)
}

unsafe extern "system" fn hook_get_attr_w(name: *const u16) -> u32 {
    let mapped = transform_w(name);
    let ptr = mapped.as_ref().map(|v| v.as_ptr()).unwrap_or(name);
    let next: unsafe extern "system" fn(*const u16) -> u32 = std::mem::transmute(NEXT_GET_ATTR_W);
    next(ptr)
}

unsafe extern "system" fn hook_get_attr_a(name: *const u8) -> u32 {
    let mapped = transform_a(name);
    let ptr = mapped.as_ref().map(|v| v.as_ptr() as *const u8).unwrap_or(name);
    let next: unsafe extern "system" fn(*const u8) -> u32 = std::mem::transmute(NEXT_GET_ATTR_A);
    next(ptr)
}

unsafe extern "system" fn hook_get_attr_ex_w(
    name: *const u16,
    lvl: i32,
    info: *mut c_void,
) -> BOOL {
    let mapped = transform_w(name);
    let ptr = mapped.as_ref().map(|v| v.as_ptr()).unwrap_or(name);
    let next: unsafe extern "system" fn(*const u16, i32, *mut c_void) -> BOOL =
        std::mem::transmute(NEXT_GET_ATTR_EX_W);
    next(ptr, lvl, info)
}

unsafe extern "system" fn hook_get_attr_ex_a(name: *const u8, lvl: i32, info: *mut c_void) -> BOOL {
    let mapped = transform_a(name);
    let ptr = mapped.as_ref().map(|v| v.as_ptr() as *const u8).unwrap_or(name);
    let next: unsafe extern "system" fn(*const u8, i32, *mut c_void) -> BOOL =
        std::mem::transmute(NEXT_GET_ATTR_EX_A);
    next(ptr, lvl, info)
}

unsafe extern "system" fn hook_set_attr_w(name: *const u16, attr: u32) -> BOOL {
    let mapped = transform_w(name);
    let ptr = mapped.as_ref().map(|v| v.as_ptr()).unwrap_or(name);
    let next: unsafe extern "system" fn(*const u16, u32) -> BOOL =
        std::mem::transmute(NEXT_SET_ATTR_W);
    next(ptr, attr)
}

unsafe extern "system" fn hook_set_attr_a(name: *const u8, attr: u32) -> BOOL {
    let mapped = transform_a(name);
    let ptr = mapped.as_ref().map(|v| v.as_ptr() as *const u8).unwrap_or(name);
    let next: unsafe extern "system" fn(*const u8, u32) -> BOOL =
        std::mem::transmute(NEXT_SET_ATTR_A);
    next(ptr, attr)
}

unsafe extern "system" fn hook_move_file_w(src: *const u16, dst: *const u16) -> BOOL {
    let m1 = transform_w(src);
    let m2 = transform_w(dst);
    let p1 = m1.as_ref().map(|v| v.as_ptr()).unwrap_or(src);
    let p2 = m2.as_ref().map(|v| v.as_ptr()).unwrap_or(dst);
    let next: unsafe extern "system" fn(*const u16, *const u16) -> BOOL =
        std::mem::transmute(NEXT_MOVE_FILE_W);
    next(p1, p2)
}

unsafe extern "system" fn hook_move_file_a(src: *const u8, dst: *const u8) -> BOOL {
    let m1 = transform_a(src);
    let m2 = transform_a(dst);
    let p1 = m1.as_ref().map(|v| v.as_ptr() as *const u8).unwrap_or(src);
    let p2 = m2.as_ref().map(|v| v.as_ptr() as *const u8).unwrap_or(dst);
    let next: unsafe extern "system" fn(*const u8, *const u8) -> BOOL =
        std::mem::transmute(NEXT_MOVE_FILE_A);
    next(p1, p2)
}

unsafe extern "system" fn hook_move_file_ex_w(
    src: *const u16,
    dst: *const u16,
    flags: u32,
) -> BOOL {
    let m1 = transform_w(src);
    let m2 = transform_w(dst);
    let p1 = m1.as_ref().map(|v| v.as_ptr()).unwrap_or(src);
    let p2 = m2.as_ref().map(|v| v.as_ptr()).unwrap_or(dst);
    let next: unsafe extern "system" fn(*const u16, *const u16, u32) -> BOOL =
        std::mem::transmute(NEXT_MOVE_FILE_EX_W);
    next(p1, p2, flags)
}

unsafe extern "system" fn hook_move_file_ex_a(src: *const u8, dst: *const u8, flags: u32) -> BOOL {
    let m1 = transform_a(src);
    let m2 = transform_a(dst);
    let p1 = m1.as_ref().map(|v| v.as_ptr() as *const u8).unwrap_or(src);
    let p2 = m2.as_ref().map(|v| v.as_ptr() as *const u8).unwrap_or(dst);
    let next: unsafe extern "system" fn(*const u8, *const u8, u32) -> BOOL =
        std::mem::transmute(NEXT_MOVE_FILE_EX_A);
    next(p1, p2, flags)
}

unsafe extern "system" fn hook_copy_file_w(src: *const u16, dst: *const u16, fail: BOOL) -> BOOL {
    let m1 = transform_w(src);
    let m2 = transform_w(dst);
    let p1 = m1.as_ref().map(|v| v.as_ptr()).unwrap_or(src);
    let p2 = m2.as_ref().map(|v| v.as_ptr()).unwrap_or(dst);
    let next: unsafe extern "system" fn(*const u16, *const u16, BOOL) -> BOOL =
        std::mem::transmute(NEXT_COPY_FILE_W);
    next(p1, p2, fail)
}

unsafe extern "system" fn hook_copy_file_a(src: *const u8, dst: *const u8, fail: BOOL) -> BOOL {
    let m1 = transform_a(src);
    let m2 = transform_a(dst);
    let p1 = m1.as_ref().map(|v| v.as_ptr() as *const u8).unwrap_or(src);
    let p2 = m2.as_ref().map(|v| v.as_ptr() as *const u8).unwrap_or(dst);
    let next: unsafe extern "system" fn(*const u8, *const u8, BOOL) -> BOOL =
        std::mem::transmute(NEXT_COPY_FILE_A);
    next(p1, p2, fail)
}

fn path_hook_init() {
    // CreateFile belongs to iohook, which applies `path_transform` before opening real files.
    iohook_init();
    INIT.get_or_init(|| unsafe {
        let k32 = to_wide("kernel32.dll");
        let hmod = GetModuleHandleW(k32.as_ptr());
        if !hmod.is_null() {
            macro_rules! res {
                ($slot:ident, $name:literal, $fb:expr) => {
                    $slot = GetProcAddress(hmod, concat!($name, "\0").as_ptr())
                        .map(|f| f as *const c_void)
                        .unwrap_or($fb as *const c_void);
                };
            }
            res!(NEXT_CREATE_DIR_A, "CreateDirectoryA", CreateDirectoryA);
            res!(NEXT_CREATE_DIR_W, "CreateDirectoryW", CreateDirectoryW);
            res!(NEXT_DELETE_FILE_A, "DeleteFileA", DeleteFileA);
            res!(NEXT_DELETE_FILE_W, "DeleteFileW", DeleteFileW);
            res!(NEXT_REMOVE_DIR_A, "RemoveDirectoryA", RemoveDirectoryA);
            res!(NEXT_REMOVE_DIR_W, "RemoveDirectoryW", RemoveDirectoryW);
            res!(NEXT_FIND_FIRST_A, "FindFirstFileA", FindFirstFileA);
            res!(NEXT_FIND_FIRST_W, "FindFirstFileW", FindFirstFileW);
            res!(NEXT_FIND_FIRST_EX_A, "FindFirstFileExA", FindFirstFileExA);
            res!(NEXT_FIND_FIRST_EX_W, "FindFirstFileExW", FindFirstFileExW);
            res!(NEXT_GET_ATTR_A, "GetFileAttributesA", GetFileAttributesA);
            res!(NEXT_GET_ATTR_W, "GetFileAttributesW", GetFileAttributesW);
            res!(NEXT_GET_ATTR_EX_A, "GetFileAttributesExA", GetFileAttributesExA);
            res!(NEXT_GET_ATTR_EX_W, "GetFileAttributesExW", GetFileAttributesExW);
            res!(NEXT_SET_ATTR_A, "SetFileAttributesA", SetFileAttributesA);
            res!(NEXT_SET_ATTR_W, "SetFileAttributesW", SetFileAttributesW);
            res!(NEXT_MOVE_FILE_A, "MoveFileA", MoveFileA);
            res!(NEXT_MOVE_FILE_W, "MoveFileW", MoveFileW);
            res!(NEXT_MOVE_FILE_EX_A, "MoveFileExA", MoveFileExA);
            res!(NEXT_MOVE_FILE_EX_W, "MoveFileExW", MoveFileExW);
            res!(NEXT_COPY_FILE_A, "CopyFileA", CopyFileA);
            res!(NEXT_COPY_FILE_W, "CopyFileW", CopyFileW);
        }
        path_hook_insert_hooks(ptr::null_mut());
    });
}

pub fn path_hook_insert_hooks(target: HMODULE) {
    let syms = [
        HookSymbol::new(
            "CreateDirectoryA",
            hook_create_dir_a as *const c_void,
            Some(std::ptr::addr_of_mut!(NEXT_CREATE_DIR_A)),
        ),
        HookSymbol::new(
            "CreateDirectoryW",
            hook_create_dir_w as *const c_void,
            Some(std::ptr::addr_of_mut!(NEXT_CREATE_DIR_W)),
        ),
        HookSymbol::new(
            "DeleteFileA",
            hook_delete_file_a as *const c_void,
            Some(std::ptr::addr_of_mut!(NEXT_DELETE_FILE_A)),
        ),
        HookSymbol::new(
            "DeleteFileW",
            hook_delete_file_w as *const c_void,
            Some(std::ptr::addr_of_mut!(NEXT_DELETE_FILE_W)),
        ),
        HookSymbol::new(
            "RemoveDirectoryA",
            hook_remove_dir_a as *const c_void,
            Some(std::ptr::addr_of_mut!(NEXT_REMOVE_DIR_A)),
        ),
        HookSymbol::new(
            "RemoveDirectoryW",
            hook_remove_dir_w as *const c_void,
            Some(std::ptr::addr_of_mut!(NEXT_REMOVE_DIR_W)),
        ),
        HookSymbol::new(
            "FindFirstFileA",
            hook_find_first_a as *const c_void,
            Some(std::ptr::addr_of_mut!(NEXT_FIND_FIRST_A)),
        ),
        HookSymbol::new(
            "FindFirstFileW",
            hook_find_first_w as *const c_void,
            Some(std::ptr::addr_of_mut!(NEXT_FIND_FIRST_W)),
        ),
        HookSymbol::new(
            "FindFirstFileExA",
            hook_find_first_ex_a as *const c_void,
            Some(std::ptr::addr_of_mut!(NEXT_FIND_FIRST_EX_A)),
        ),
        HookSymbol::new(
            "FindFirstFileExW",
            hook_find_first_ex_w as *const c_void,
            Some(std::ptr::addr_of_mut!(NEXT_FIND_FIRST_EX_W)),
        ),
        HookSymbol::new(
            "GetFileAttributesA",
            hook_get_attr_a as *const c_void,
            Some(std::ptr::addr_of_mut!(NEXT_GET_ATTR_A)),
        ),
        HookSymbol::new(
            "GetFileAttributesW",
            hook_get_attr_w as *const c_void,
            Some(std::ptr::addr_of_mut!(NEXT_GET_ATTR_W)),
        ),
        HookSymbol::new(
            "GetFileAttributesExA",
            hook_get_attr_ex_a as *const c_void,
            Some(std::ptr::addr_of_mut!(NEXT_GET_ATTR_EX_A)),
        ),
        HookSymbol::new(
            "GetFileAttributesExW",
            hook_get_attr_ex_w as *const c_void,
            Some(std::ptr::addr_of_mut!(NEXT_GET_ATTR_EX_W)),
        ),
        HookSymbol::new(
            "SetFileAttributesA",
            hook_set_attr_a as *const c_void,
            Some(std::ptr::addr_of_mut!(NEXT_SET_ATTR_A)),
        ),
        HookSymbol::new(
            "SetFileAttributesW",
            hook_set_attr_w as *const c_void,
            Some(std::ptr::addr_of_mut!(NEXT_SET_ATTR_W)),
        ),
        HookSymbol::new(
            "MoveFileA",
            hook_move_file_a as *const c_void,
            Some(std::ptr::addr_of_mut!(NEXT_MOVE_FILE_A)),
        ),
        HookSymbol::new(
            "MoveFileW",
            hook_move_file_w as *const c_void,
            Some(std::ptr::addr_of_mut!(NEXT_MOVE_FILE_W)),
        ),
        HookSymbol::new(
            "MoveFileExA",
            hook_move_file_ex_a as *const c_void,
            Some(std::ptr::addr_of_mut!(NEXT_MOVE_FILE_EX_A)),
        ),
        HookSymbol::new(
            "MoveFileExW",
            hook_move_file_ex_w as *const c_void,
            Some(std::ptr::addr_of_mut!(NEXT_MOVE_FILE_EX_W)),
        ),
        HookSymbol::new(
            "CopyFileA",
            hook_copy_file_a as *const c_void,
            Some(std::ptr::addr_of_mut!(NEXT_COPY_FILE_A)),
        ),
        HookSymbol::new(
            "CopyFileW",
            hook_copy_file_w as *const c_void,
            Some(std::ptr::addr_of_mut!(NEXT_COPY_FILE_W)),
        ),
    ];
    unsafe {
        hook_table_apply(target, "kernel32.dll", &syms);
    }
}
