use std::ffi::{c_void, CStr};
use std::ptr;
use std::sync::{Mutex, OnceLock};

use windows_sys::Win32::Foundation::{
    ERROR_FILE_NOT_FOUND, ERROR_MORE_DATA, ERROR_NO_MORE_ITEMS, ERROR_SUCCESS, HMODULE,
};
use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
use windows_sys::Win32::System::Registry::{
    RegCloseKey, RegCreateKeyExA, RegCreateKeyExW, RegEnumValueA, RegEnumValueW, RegOpenKeyExA,
    RegOpenKeyExW, RegQueryValueExA, RegQueryValueExW, RegSetValueExA, RegSetValueExW, HKEY,
    HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, REG_BINARY, REG_DWORD, REG_SZ,
};

use crate::pe::{hook_table_apply, HookSymbol};
use crate::procaddr::proc_addr_table_push;

#[derive(Clone)]
pub enum RegValueData {
    Dword(u32),
    WideStr(String),
    Binary(Vec<u8>),
}

pub type RegReadFn = Box<dyn Fn() -> RegValueData + Send + Sync>;
pub type RegWriteFn = Box<dyn Fn(&[u8]) + Send + Sync>;

pub struct RegValueEntry {
    pub name: String,
    pub val_type: u32,
    pub reader: Option<RegReadFn>,
    pub writer: Option<RegWriteFn>,
}

impl RegValueEntry {
    pub fn dword(name: impl Into<String>, val: u32) -> Self {
        Self {
            name: name.into(),
            val_type: REG_DWORD,
            reader: Some(Box::new(move || RegValueData::Dword(val))),
            writer: None,
        }
    }

    pub fn sz(name: impl Into<String>, val: impl Into<String>) -> Self {
        let s = val.into();
        Self {
            name: name.into(),
            val_type: REG_SZ,
            reader: Some(Box::new(move || RegValueData::WideStr(s.clone()))),
            writer: None,
        }
    }

    pub fn binary(name: impl Into<String>, val: Vec<u8>) -> Self {
        Self {
            name: name.into(),
            val_type: REG_BINARY,
            reader: Some(Box::new(move || RegValueData::Binary(val.clone()))),
            writer: None,
        }
    }

    pub fn dynamic(
        name: impl Into<String>,
        val_type: u32,
        reader: Option<RegReadFn>,
        writer: Option<RegWriteFn>,
    ) -> Self {
        Self { name: name.into(), val_type, reader, writer }
    }
}

struct VirtualKey {
    root: isize,
    subkey_lower: String,
    values: Vec<RegValueEntry>,
    /// Of a tree, see [`reg_hook_push_tree`]: what the game writes to it is kept.
    kept: bool,
}

struct OpenVirtualHandle {
    handle: isize,
    key_index: usize,
}

struct RegState {
    keys: Vec<VirtualKey>,
    /// Keys under which every key is the game's own to make, see [`reg_hook_push_tree`].
    trees: Vec<(isize, String)>,
    open_handles: Vec<OpenVirtualHandle>,
    next_handle: isize,
}

static STATE: OnceLock<Mutex<RegState>> = OnceLock::new();
static INIT: OnceLock<()> = OnceLock::new();

static mut NEXT_REG_OPEN_A: *const c_void = ptr::null();
static mut NEXT_REG_OPEN_W: *const c_void = ptr::null();
static mut NEXT_REG_CREATE_A: *const c_void = ptr::null();
static mut NEXT_REG_CREATE_W: *const c_void = ptr::null();
static mut NEXT_REG_QUERY_A: *const c_void = ptr::null();
static mut NEXT_REG_QUERY_W: *const c_void = ptr::null();
static mut NEXT_REG_SET_A: *const c_void = ptr::null();
static mut NEXT_REG_SET_W: *const c_void = ptr::null();
static mut NEXT_REG_ENUM_A: *const c_void = ptr::null();
static mut NEXT_REG_ENUM_W: *const c_void = ptr::null();
static mut NEXT_REG_CLOSE: *const c_void = ptr::null();

fn state() -> &'static Mutex<RegState> {
    STATE.get_or_init(|| {
        Mutex::new(RegState {
            keys: Vec::new(),
            trees: Vec::new(),
            open_handles: Vec::new(),
            next_handle: 0x7E00_0001,
        })
    })
}

pub fn reg_hook_push_key(root: HKEY, subkey: &str, values: Vec<RegValueEntry>) {
    reg_hook_init();
    let subkey_lower = subkey.trim_matches('\\').to_ascii_lowercase();
    if let Ok(mut st) = state().lock() {
        if let Some(existing) =
            st.keys.iter_mut().find(|k| k.root == root as isize && k.subkey_lower == subkey_lower)
        {
            existing.values.extend(values);
        } else {
            st.keys.push(VirtualKey { root: root as isize, subkey_lower, values, kept: false });
        }
    }
}

/// Makes `subkey` and all below it the game's own: it can make any key there and set any value,
/// and reads back what it has set, until it ends. Nothing of it is in the registry of Windows.
/// For keys that a program makes for itself and that Windows would only let an administrator
/// make.
pub fn reg_hook_push_tree(root: HKEY, subkey: &str) {
    reg_hook_init();
    let tree = (root as isize, subkey.trim_matches('\\').to_ascii_lowercase());
    if let Ok(mut st) = state().lock() {
        if !st.trees.contains(&tree) {
            st.trees.push(tree);
        }
    }
}

/// A value of the virtual registry as one line of text, which is how srs.exe tells of them:
/// `<root>\<key>\<name> <kind> <data>`, such as `HKLM\SYSTEM\SEGA\SystemProperty\keychip\region
/// dword 1`. The root is `HKLM` or `HKCU`. In the path, `%20` is a space and `%25` a `%`. The
/// kinds: `dword` with a number (`0x` for hex), `sz` with the text up to the end of the line,
/// `binary` with hex digits, and `void` for a text value that is listed but cannot be read.
/// `<root>\<key>\* tree` is no value: it makes the key and all below it the game's own, see
/// [`reg_hook_push_tree`].
pub fn parse_line(line: &str) -> Result<(HKEY, String, RegValueEntry), String> {
    let line = line.trim_start();
    let (path, rest) = line.split_once(' ').unwrap_or((line, ""));
    let path = path.replace("%20", " ").replace("%25", "%");
    let (root, path) = path.split_once('\\').ok_or("there is no key")?;
    let root = match root.to_ascii_uppercase().as_str() {
        "HKLM" => HKEY_LOCAL_MACHINE,
        "HKCU" => HKEY_CURRENT_USER,
        other => return Err(format!("'{other}' is neither HKLM nor HKCU")),
    };
    let (key, name) = path.rsplit_once('\\').ok_or("there is no value name")?;
    let (kind, data) = rest.split_once(' ').unwrap_or((rest, ""));
    let entry = match kind {
        "dword" => {
            let data = data.trim();
            let number = match data.strip_prefix("0x") {
                Some(hex) => u32::from_str_radix(hex, 16),
                None => data.parse(),
            };
            RegValueEntry::dword(name, number.map_err(|_| format!("'{data}' is not a number"))?)
        }
        "sz" => RegValueEntry::sz(name, data),
        "binary" => {
            let data = data.trim();
            let byte =
                |at: usize| data.get(at..at + 2).and_then(|b| u8::from_str_radix(b, 16).ok());
            let bytes: Option<Vec<u8>> = (0..data.len()).step_by(2).map(byte).collect();
            RegValueEntry::binary(name, bytes.ok_or_else(|| format!("'{data}' is not hex"))?)
        }
        "void" => RegValueEntry::dynamic(name, REG_SZ, None, None),
        other => return Err(format!("'{other}' is not a kind of value")),
    };
    Ok((root, key.to_string(), entry))
}

/// Adds the value that `line` describes, see [`parse_line`].
pub fn reg_hook_push_line(line: &str) -> Result<(), String> {
    if let Some(path) = line.trim().strip_suffix(" tree") {
        let (root, key, _) = parse_line(&format!("{path} void"))?;
        reg_hook_push_tree(root, &key);
        return Ok(());
    }
    let (root, key, entry) = parse_line(line)?;
    reg_hook_push_key(root, &key, vec![entry]);
    Ok(())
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

fn try_open_virtual(root: HKEY, subkey: &str) -> Option<HKEY> {
    let norm = subkey.trim_matches('\\').to_ascii_lowercase();
    let mut st = state().lock().ok()?;
    let known = st.keys.iter().position(|k| k.root == root as isize && k.subkey_lower == norm);
    let idx = match known {
        Some(idx) => idx,
        // A key of a tree is there once it is asked for.
        None => {
            let under = |(of, tree): &(isize, String)| {
                let below = norm.strip_prefix(tree.as_str());
                *of == root as isize
                    && below.is_some_and(|rest| rest.is_empty() || rest.starts_with('\\'))
            };
            st.trees.iter().find(|tree| under(tree))?;
            let key =
                VirtualKey { root: root as isize, subkey_lower: norm, values: vec![], kept: true };
            st.keys.push(key);
            st.keys.len() - 1
        }
    };
    let handle = st.next_handle;
    st.next_handle += 1;
    st.open_handles.push(OpenVirtualHandle { handle, key_index: idx });
    Some(handle as HKEY)
}

unsafe fn write_value_out(
    data: &RegValueData,
    wide: bool,
    out_type: *mut u32,
    out_bytes: *mut u8,
    out_len: *mut u32,
) -> u32 {
    let (ty, raw): (u32, Vec<u8>) = match data {
        RegValueData::Dword(v) => (REG_DWORD, v.to_le_bytes().to_vec()),
        RegValueData::Binary(b) => (REG_BINARY, b.clone()),
        RegValueData::WideStr(s) => {
            if wide {
                let mut v = Vec::with_capacity((s.len() + 1) * 2);
                for u in s.encode_utf16().chain(std::iter::once(0)) {
                    v.extend_from_slice(&u.to_le_bytes());
                }
                (REG_SZ, v)
            } else {
                let mut v = s.as_bytes().to_vec();
                v.push(0);
                (REG_SZ, v)
            }
        }
    };

    if !out_type.is_null() {
        *out_type = ty;
    }
    if out_len.is_null() {
        return ERROR_SUCCESS;
    }

    let required = raw.len() as u32;
    if out_bytes.is_null() {
        *out_len = required;
        return ERROR_SUCCESS;
    }
    if *out_len < required {
        *out_len = required;
        return ERROR_MORE_DATA;
    }
    ptr::copy_nonoverlapping(raw.as_ptr(), out_bytes, raw.len());
    *out_len = required;
    ERROR_SUCCESS
}

unsafe extern "system" fn hook_reg_open_w(
    hkey: HKEY,
    subkey: *const u16,
    opts: u32,
    sam: u32,
    out_key: *mut HKEY,
) -> u32 {
    if !subkey.is_null() && !out_key.is_null() {
        let name = wstr_to_string(subkey);
        if let Some(vh) = try_open_virtual(hkey, &name) {
            *out_key = vh;
            return ERROR_SUCCESS;
        }
    }
    let next: unsafe extern "system" fn(HKEY, *const u16, u32, u32, *mut HKEY) -> u32 =
        std::mem::transmute(NEXT_REG_OPEN_W);
    next(hkey, subkey, opts, sam, out_key)
}

unsafe extern "system" fn hook_reg_open_a(
    hkey: HKEY,
    subkey: *const u8,
    opts: u32,
    sam: u32,
    out_key: *mut HKEY,
) -> u32 {
    if !subkey.is_null() && !out_key.is_null() {
        let name = CStr::from_ptr(subkey as *const i8).to_string_lossy();
        if let Some(vh) = try_open_virtual(hkey, &name) {
            *out_key = vh;
            return ERROR_SUCCESS;
        }
    }
    let next: unsafe extern "system" fn(HKEY, *const u8, u32, u32, *mut HKEY) -> u32 =
        std::mem::transmute(NEXT_REG_OPEN_A);
    next(hkey, subkey, opts, sam, out_key)
}

unsafe extern "system" fn hook_reg_create_w(
    hkey: HKEY,
    subkey: *const u16,
    reserved: u32,
    class: *const u16,
    opts: u32,
    sam: u32,
    sec: *const c_void,
    out_key: *mut HKEY,
    disp: *mut u32,
) -> u32 {
    if !subkey.is_null() && !out_key.is_null() {
        let name = wstr_to_string(subkey);
        if let Some(vh) = try_open_virtual(hkey, &name) {
            *out_key = vh;
            if !disp.is_null() {
                *disp = 2; // REG_OPENED_EXISTING_KEY
            }
            return ERROR_SUCCESS;
        }
    }
    let next: unsafe extern "system" fn(
        HKEY,
        *const u16,
        u32,
        *const u16,
        u32,
        u32,
        *const c_void,
        *mut HKEY,
        *mut u32,
    ) -> u32 = std::mem::transmute(NEXT_REG_CREATE_W);
    let result = next(hkey, subkey, reserved, class, opts, sam, sec, out_key, disp);
    if result != ERROR_SUCCESS && !subkey.is_null() {
        refused(hkey, &wstr_to_string(subkey), result);
    }
    result
}

/// Says that Windows did not let the game make a key, which games take badly: amdaemon goes on
/// with an error of its own and then takes no coins. It is mostly a key under
/// `HKEY_LOCAL_MACHINE`, which needs srs to be run as administrator.
fn refused(root: HKEY, subkey: &str, error: u32) {
    let root = match root {
        HKEY_LOCAL_MACHINE => "HKEY_LOCAL_MACHINE".to_string(),
        HKEY_CURRENT_USER => "HKEY_CURRENT_USER".to_string(),
        other => format!("{other:p}"),
    };
    crate::dprintf!("Registry: the game cannot make {root}\\{subkey}: Windows error {error}\n");
}

unsafe extern "system" fn hook_reg_create_a(
    hkey: HKEY,
    subkey: *const u8,
    reserved: u32,
    class: *const u8,
    opts: u32,
    sam: u32,
    sec: *const c_void,
    out_key: *mut HKEY,
    disp: *mut u32,
) -> u32 {
    if !subkey.is_null() && !out_key.is_null() {
        let name = CStr::from_ptr(subkey as *const i8).to_string_lossy();
        if let Some(vh) = try_open_virtual(hkey, &name) {
            *out_key = vh;
            if !disp.is_null() {
                *disp = 2;
            }
            return ERROR_SUCCESS;
        }
    }
    let next: unsafe extern "system" fn(
        HKEY,
        *const u8,
        u32,
        *const u8,
        u32,
        u32,
        *const c_void,
        *mut HKEY,
        *mut u32,
    ) -> u32 = std::mem::transmute(NEXT_REG_CREATE_A);
    next(hkey, subkey, reserved, class, opts, sam, sec, out_key, disp)
}

fn query_virtual(hkey: HKEY, val_name: &str) -> Option<Result<RegValueData, u32>> {
    let st = state().lock().ok()?;
    let open = st.open_handles.iter().find(|h| h.handle == hkey as isize)?;
    let key = &st.keys[open.key_index];
    if let Some(val) = key.values.iter().find(|v| v.name.eq_ignore_ascii_case(val_name)) {
        if let Some(reader) = &val.reader {
            Some(Ok(reader()))
        } else {
            Some(Err(ERROR_FILE_NOT_FOUND))
        }
    } else {
        Some(Err(ERROR_FILE_NOT_FOUND))
    }
}

unsafe extern "system" fn hook_reg_query_w(
    hkey: HKEY,
    val_name: *const u16,
    reserved: *const u32,
    ty: *mut u32,
    data: *mut u8,
    len: *mut u32,
) -> u32 {
    let name = wstr_to_string(val_name);
    if let Some(res) = query_virtual(hkey, &name) {
        return match res {
            Ok(v) => write_value_out(&v, true, ty, data, len),
            Err(e) => e,
        };
    }
    let next: unsafe extern "system" fn(
        HKEY,
        *const u16,
        *const u32,
        *mut u32,
        *mut u8,
        *mut u32,
    ) -> u32 = std::mem::transmute(NEXT_REG_QUERY_W);
    next(hkey, val_name, reserved, ty, data, len)
}

unsafe extern "system" fn hook_reg_query_a(
    hkey: HKEY,
    val_name: *const u8,
    reserved: *const u32,
    ty: *mut u32,
    data: *mut u8,
    len: *mut u32,
) -> u32 {
    let name = if val_name.is_null() {
        String::new()
    } else {
        CStr::from_ptr(val_name as *const i8).to_string_lossy().into_owned()
    };
    if let Some(res) = query_virtual(hkey, &name) {
        return match res {
            Ok(v) => write_value_out(&v, false, ty, data, len),
            Err(e) => e,
        };
    }
    let next: unsafe extern "system" fn(
        HKEY,
        *const u8,
        *const u32,
        *mut u32,
        *mut u8,
        *mut u32,
    ) -> u32 = std::mem::transmute(NEXT_REG_QUERY_A);
    next(hkey, val_name, reserved, ty, data, len)
}

/// What the game sets in a key that is made up: handed to whoever takes it, kept in a key of a
/// tree, and else let go of. False for a key that is not made up.
fn write_virtual(hkey: HKEY, name: &str, ty: u32, data: &[u8], wide: bool) -> bool {
    let Ok(mut st) = state().lock() else { return false };
    let open = st.open_handles.iter().find(|h| h.handle == hkey as isize);
    let Some(index) = open.map(|open| open.key_index) else { return false };
    let key = &mut st.keys[index];
    let at = key.values.iter().position(|v| v.name.eq_ignore_ascii_case(name));
    if let Some(writer) = at.and_then(|at| key.values[at].writer.as_ref()) {
        writer(data);
        return true;
    }
    if !key.kept {
        return true;
    }
    let text = || match wide {
        true => {
            let units: Vec<u16> =
                data.as_chunks::<2>().0.iter().map(|pair| u16::from_le_bytes(*pair)).collect();
            String::from_utf16_lossy(units.split(|&unit| unit == 0).next().unwrap_or_default())
        }
        false => String::from_utf8_lossy(data.split(|&byte| byte == 0).next().unwrap_or_default())
            .into_owned(),
    };
    let value = match ty {
        REG_DWORD if data.len() >= 4 => {
            RegValueData::Dword(u32::from_le_bytes([data[0], data[1], data[2], data[3]]))
        }
        REG_SZ => RegValueData::WideStr(text()),
        _ => RegValueData::Binary(data.to_vec()),
    };
    let entry = RegValueEntry::dynamic(name, ty, Some(Box::new(move || value.clone())), None);
    match at {
        Some(at) => key.values[at] = entry,
        None => key.values.push(entry),
    }
    true
}

unsafe extern "system" fn hook_reg_set_w(
    hkey: HKEY,
    val_name: *const u16,
    reserved: u32,
    ty: u32,
    data: *const u8,
    len: u32,
) -> u32 {
    let slice: &[u8] = match data.is_null() {
        true => &[],
        false => std::slice::from_raw_parts(data, len as usize),
    };
    let name = if val_name.is_null() { String::new() } else { wstr_to_string(val_name) };
    let is_virtual = write_virtual(hkey, &name, ty, slice, true);

    if is_virtual {
        return ERROR_SUCCESS;
    }

    let next: unsafe extern "system" fn(HKEY, *const u16, u32, u32, *const u8, u32) -> u32 =
        std::mem::transmute(NEXT_REG_SET_W);
    next(hkey, val_name, reserved, ty, data, len)
}

unsafe extern "system" fn hook_reg_set_a(
    hkey: HKEY,
    val_name: *const u8,
    reserved: u32,
    ty: u32,
    data: *const u8,
    len: u32,
) -> u32 {
    let slice: &[u8] = match data.is_null() {
        true => &[],
        false => std::slice::from_raw_parts(data, len as usize),
    };
    let name = match val_name.is_null() {
        true => String::new(),
        false => CStr::from_ptr(val_name as *const i8).to_string_lossy().into_owned(),
    };
    let is_virtual = write_virtual(hkey, &name, ty, slice, false);

    if is_virtual {
        return ERROR_SUCCESS;
    }

    let next: unsafe extern "system" fn(HKEY, *const u8, u32, u32, *const u8, u32) -> u32 =
        std::mem::transmute(NEXT_REG_SET_A);
    next(hkey, val_name, reserved, ty, data, len)
}

unsafe extern "system" fn hook_reg_enum_w(
    hkey: HKEY,
    index: u32,
    val_name: *mut u16,
    val_name_len: *mut u32,
    reserved: *const u32,
    ty: *mut u32,
    data: *mut u8,
    len: *mut u32,
) -> u32 {
    let found = state().lock().ok().and_then(|st| {
        let open = st.open_handles.iter().find(|h| h.handle == hkey as isize)?;
        let key = &st.keys[open.key_index];
        match key.values.get(index as usize) {
            Some(v) => {
                let d = v.reader.as_ref().map(|r| r());
                Some(Ok((v.name.clone(), v.val_type, d)))
            }
            None => Some(Err(ERROR_NO_MORE_ITEMS)),
        }
    });

    if let Some(res) = found {
        return match res {
            Err(e) => e,
            Ok((name, vty, vdata)) => {
                let w: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
                if !val_name_len.is_null() {
                    if *val_name_len < w.len() as u32 {
                        *val_name_len = w.len() as u32;
                        return ERROR_MORE_DATA;
                    }
                    if !val_name.is_null() {
                        ptr::copy_nonoverlapping(w.as_ptr(), val_name, w.len());
                    }
                    *val_name_len = (w.len() - 1) as u32;
                }
                if let Some(vd) = vdata {
                    write_value_out(&vd, true, ty, data, len)
                } else {
                    if !ty.is_null() {
                        *ty = vty;
                    }
                    if !len.is_null() {
                        *len = 0;
                    }
                    ERROR_SUCCESS
                }
            }
        };
    }

    let next: unsafe extern "system" fn(
        HKEY,
        u32,
        *mut u16,
        *mut u32,
        *const u32,
        *mut u32,
        *mut u8,
        *mut u32,
    ) -> u32 = std::mem::transmute(NEXT_REG_ENUM_W);
    next(hkey, index, val_name, val_name_len, reserved, ty, data, len)
}

unsafe extern "system" fn hook_reg_enum_a(
    hkey: HKEY,
    index: u32,
    val_name: *mut u8,
    val_name_len: *mut u32,
    reserved: *const u32,
    ty: *mut u32,
    data: *mut u8,
    len: *mut u32,
) -> u32 {
    let found = state().lock().ok().and_then(|st| {
        let open = st.open_handles.iter().find(|h| h.handle == hkey as isize)?;
        let key = &st.keys[open.key_index];
        match key.values.get(index as usize) {
            Some(v) => {
                let d = v.reader.as_ref().map(|r| r());
                Some(Ok((v.name.clone(), v.val_type, d)))
            }
            None => Some(Err(ERROR_NO_MORE_ITEMS)),
        }
    });

    if let Some(res) = found {
        return match res {
            Err(e) => e,
            Ok((name, vty, vdata)) => {
                let mut b = name.into_bytes();
                b.push(0);
                if !val_name_len.is_null() {
                    if *val_name_len < b.len() as u32 {
                        *val_name_len = b.len() as u32;
                        return ERROR_MORE_DATA;
                    }
                    if !val_name.is_null() {
                        ptr::copy_nonoverlapping(b.as_ptr(), val_name, b.len());
                    }
                    *val_name_len = (b.len() - 1) as u32;
                }
                if let Some(vd) = vdata {
                    write_value_out(&vd, false, ty, data, len)
                } else {
                    if !ty.is_null() {
                        *ty = vty;
                    }
                    if !len.is_null() {
                        *len = 0;
                    }
                    ERROR_SUCCESS
                }
            }
        };
    }

    let next: unsafe extern "system" fn(
        HKEY,
        u32,
        *mut u8,
        *mut u32,
        *const u32,
        *mut u32,
        *mut u8,
        *mut u32,
    ) -> u32 = std::mem::transmute(NEXT_REG_ENUM_A);
    next(hkey, index, val_name, val_name_len, reserved, ty, data, len)
}

unsafe extern "system" fn hook_reg_close(hkey: HKEY) -> u32 {
    let removed = state()
        .lock()
        .ok()
        .map(|mut st| {
            let before = st.open_handles.len();
            st.open_handles.retain(|h| h.handle != hkey as isize);
            st.open_handles.len() != before
        })
        .unwrap_or(false);

    if removed {
        return ERROR_SUCCESS;
    }

    let next: unsafe extern "system" fn(HKEY) -> u32 = std::mem::transmute(NEXT_REG_CLOSE);
    next(hkey)
}

fn reg_hook_init() {
    INIT.get_or_init(|| unsafe {
        let adv: Vec<u16> = "advapi32.dll\0".encode_utf16().collect();
        let hmod = GetModuleHandleW(adv.as_ptr());
        if !hmod.is_null() {
            macro_rules! res {
                ($slot:ident, $name:literal, $fb:expr) => {
                    $slot = GetProcAddress(hmod, concat!($name, "\0").as_ptr())
                        .map(|f| f as *const c_void)
                        .unwrap_or($fb as *const c_void);
                };
            }
            res!(NEXT_REG_OPEN_A, "RegOpenKeyExA", RegOpenKeyExA);
            res!(NEXT_REG_OPEN_W, "RegOpenKeyExW", RegOpenKeyExW);
            res!(NEXT_REG_CREATE_A, "RegCreateKeyExA", RegCreateKeyExA);
            res!(NEXT_REG_CREATE_W, "RegCreateKeyExW", RegCreateKeyExW);
            res!(NEXT_REG_QUERY_A, "RegQueryValueExA", RegQueryValueExA);
            res!(NEXT_REG_QUERY_W, "RegQueryValueExW", RegQueryValueExW);
            res!(NEXT_REG_SET_A, "RegSetValueExA", RegSetValueExA);
            res!(NEXT_REG_SET_W, "RegSetValueExW", RegSetValueExW);
            res!(NEXT_REG_ENUM_A, "RegEnumValueA", RegEnumValueA);
            res!(NEXT_REG_ENUM_W, "RegEnumValueW", RegEnumValueW);
            res!(NEXT_REG_CLOSE, "RegCloseKey", RegCloseKey);
        }
        reg_hook_insert_hooks(ptr::null_mut());
        // Code that looks the functions up at run time.
        proc_addr_table_push(ptr::null_mut(), "advapi32.dll", &hook_symbols());
    });
}

fn hook_symbols() -> [HookSymbol; 11] {
    [
        HookSymbol::new(
            "RegOpenKeyExA",
            hook_reg_open_a as *const c_void,
            Some(std::ptr::addr_of_mut!(NEXT_REG_OPEN_A)),
        ),
        HookSymbol::new(
            "RegOpenKeyExW",
            hook_reg_open_w as *const c_void,
            Some(std::ptr::addr_of_mut!(NEXT_REG_OPEN_W)),
        ),
        HookSymbol::new(
            "RegCreateKeyExA",
            hook_reg_create_a as *const c_void,
            Some(std::ptr::addr_of_mut!(NEXT_REG_CREATE_A)),
        ),
        HookSymbol::new(
            "RegCreateKeyExW",
            hook_reg_create_w as *const c_void,
            Some(std::ptr::addr_of_mut!(NEXT_REG_CREATE_W)),
        ),
        HookSymbol::new(
            "RegQueryValueExA",
            hook_reg_query_a as *const c_void,
            Some(std::ptr::addr_of_mut!(NEXT_REG_QUERY_A)),
        ),
        HookSymbol::new(
            "RegQueryValueExW",
            hook_reg_query_w as *const c_void,
            Some(std::ptr::addr_of_mut!(NEXT_REG_QUERY_W)),
        ),
        HookSymbol::new(
            "RegSetValueExA",
            hook_reg_set_a as *const c_void,
            Some(std::ptr::addr_of_mut!(NEXT_REG_SET_A)),
        ),
        HookSymbol::new(
            "RegSetValueExW",
            hook_reg_set_w as *const c_void,
            Some(std::ptr::addr_of_mut!(NEXT_REG_SET_W)),
        ),
        HookSymbol::new(
            "RegEnumValueA",
            hook_reg_enum_a as *const c_void,
            Some(std::ptr::addr_of_mut!(NEXT_REG_ENUM_A)),
        ),
        HookSymbol::new(
            "RegEnumValueW",
            hook_reg_enum_w as *const c_void,
            Some(std::ptr::addr_of_mut!(NEXT_REG_ENUM_W)),
        ),
        HookSymbol::new(
            "RegCloseKey",
            hook_reg_close as *const c_void,
            Some(std::ptr::addr_of_mut!(NEXT_REG_CLOSE)),
        ),
    ]
}

/// Hooks `target`, or every loaded module if null.
pub fn reg_hook_insert_hooks(target: HMODULE) {
    unsafe {
        hook_table_apply(target, "advapi32.dll", &hook_symbols());
    }
}
