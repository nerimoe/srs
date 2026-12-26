use std::collections::BTreeSet;
use std::ffi::{c_void, CStr};
use std::ptr;
use std::sync::{Mutex, Once};

use windows_sys::core::HRESULT;
use windows_sys::Win32::Foundation::{GetLastError, E_FAIL, HANDLE, HMODULE, S_OK};
use windows_sys::Win32::System::Diagnostics::Debug::{
    FlushInstructionCache, IMAGE_DIRECTORY_ENTRY_IMPORT,
};
use windows_sys::Win32::System::LibraryLoader::{
    GetModuleHandleA, GetModuleHandleExW, GetModuleHandleW, GetProcAddress,
    GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS, GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
};
use windows_sys::Win32::System::Memory::{VirtualProtect, PAGE_EXECUTE_READWRITE};
use windows_sys::Win32::System::ProcessStatus::K32EnumProcessModules;
use windows_sys::Win32::System::SystemServices::{
    IMAGE_DOS_HEADER, IMAGE_DOS_SIGNATURE, IMAGE_IMPORT_BY_NAME, IMAGE_IMPORT_DESCRIPTOR,
    IMAGE_NT_SIGNATURE,
};
use windows_sys::Win32::System::Threading::GetCurrentProcess;

use crate::iobuf::hr_from_win32;

/// The headers of modules of this process, which are as wide as its pointers.
#[cfg(target_pointer_width = "64")]
pub type NtHeaders = windows_sys::Win32::System::Diagnostics::Debug::IMAGE_NT_HEADERS64;
#[cfg(target_pointer_width = "32")]
pub type NtHeaders = windows_sys::Win32::System::Diagnostics::Debug::IMAGE_NT_HEADERS32;

/// Descriptor for a single IAT hook symbol.
#[derive(Clone, Copy)]
pub struct HookSymbol {
    pub name: &'static str,
    pub ordinal: u16,
    pub patch: *const c_void,
    pub link: Option<*mut *const c_void>,
}

unsafe impl Sync for HookSymbol {}
unsafe impl Send for HookSymbol {}

impl HookSymbol {
    pub const fn new(
        name: &'static str,
        patch: *const c_void,
        link: Option<*mut *const c_void>,
    ) -> Self {
        Self { name, ordinal: 0, patch, link }
    }

    pub const fn with_ordinal(
        name: &'static str,
        ordinal: u16,
        patch: *const c_void,
        link: Option<*mut *const c_void>,
    ) -> Self {
        Self { name, ordinal, patch, link }
    }
}

/// Safely patches read-only/executable memory in-process using `VirtualProtect`.
pub unsafe fn pe_patch(target: *mut u8, data: &[u8]) -> HRESULT {
    if target.is_null() || data.is_empty() {
        return E_FAIL;
    }

    let mut old_protect: u32 = 0;
    if VirtualProtect(target as *const c_void, data.len(), PAGE_EXECUTE_READWRITE, &mut old_protect)
        == 0
    {
        return hr_from_win32(GetLastError());
    }

    ptr::copy_nonoverlapping(data.as_ptr(), target, data.len());
    FlushInstructionCache(GetCurrentProcess(), target as *const c_void, data.len());

    let mut _discard: u32 = 0;
    VirtualProtect(target as *const c_void, data.len(), old_protect, &mut _discard);

    S_OK
}

/// Returns the base address and NT headers of `target`, or of the host EXE if null.
pub unsafe fn get_nt_headers(target: HMODULE) -> Option<(*const u8, *const NtHeaders)> {
    let hmod = if target.is_null() { GetModuleHandleW(ptr::null()) } else { target };
    if hmod.is_null() {
        return None;
    }

    let base = hmod as *const u8;
    let dos = &*(base as *const IMAGE_DOS_HEADER);
    if dos.e_magic != IMAGE_DOS_SIGNATURE {
        return None;
    }

    let nt = base.offset(dos.e_lfanew as isize) as *const NtHeaders;
    if (*nt).Signature != IMAGE_NT_SIGNATURE {
        return None;
    }

    Some((base, nt))
}

/// Every module loaded right now, except our own: the hooks rely on calling the real functions.
unsafe fn other_modules() -> Vec<HMODULE> {
    let process = GetCurrentProcess();
    let mut modules: Vec<HMODULE> = vec![ptr::null_mut(); 256];
    loop {
        let size = std::mem::size_of_val(&modules[..]) as u32;
        let mut needed = 0;
        if K32EnumProcessModules(process, modules.as_mut_ptr(), size, &mut needed) == 0 {
            // At least the host EXE, as that is what matters most.
            return vec![GetModuleHandleW(ptr::null())];
        }
        modules.resize(needed as usize / std::mem::size_of::<HMODULE>(), ptr::null_mut());
        if needed <= size {
            break;
        }
    }
    let mut own = ptr::null_mut();
    GetModuleHandleExW(
        GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
        other_modules as *const u16,
        &mut own,
    );
    modules.retain(|m| *m != own);
    modules
}

/// Every function that srs has put into import tables.
static OURS: Mutex<BTreeSet<usize>> = Mutex::new(BTreeSet::new());

/// Whether what an import table has for a function, `value`, was put there by somebody else:
/// it is neither the function that the DLL `import_name` has under that name (`entry` of the
/// table of names, in the module at `base`), nor one of srs. Such an entry is left to them. They
/// were there first, as the loader of BepInEx is in a game made with Unity, and they go on to the
/// function by their own import table, which has the hooks of srs: so both work. Taking the entry
/// from them would leave them out for good.
unsafe fn theirs(import_name: *const u8, base: *const u8, entry: usize, value: usize) -> bool {
    if OURS.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).contains(&value) {
        return false;
    }
    let dll = GetModuleHandleA(import_name);
    if dll.is_null() {
        return false;
    }
    let is_ordinal = entry & (1 << (usize::BITS - 1)) != 0;
    let name = match is_ordinal {
        true => (entry & 0xFFFF) as *const u8,
        false => ptr::addr_of!((*(base.add(entry) as *const IMAGE_IMPORT_BY_NAME)).Name).cast(),
    };
    let Some(real) = GetProcAddress(dll, name) else {
        return false;
    };
    if real as usize == value {
        return false;
    }
    // Said once for each function of theirs.
    static SAID: Mutex<BTreeSet<usize>> = Mutex::new(BTreeSet::new());
    if SAID.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).insert(value) {
        let what = match is_ordinal {
            true => format!("#{}", entry & 0xFFFF),
            false => CStr::from_ptr(name.cast()).to_string_lossy().into_owned(),
        };
        let mut by = ptr::null_mut();
        let flags =
            GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT;
        GetModuleHandleExW(flags, value as *const u16, &mut by);
        let by = crate::procaddr::module_basename_lower(by).unwrap_or_else(|| "a program".into());
        crate::dprintf!("Hooks: {what} is hooked by {by} already: it goes on to srs from there\n");
    }
    true
}

/// Whether an import from `import_name` should get the hooks meant for `dll_name`. System DLLs
/// import kernel32 functions through API sets. Kernel32 itself must not be patched that way, as
/// the real functions would end up in our hooks again.
fn import_matches(import_name: &str, dll_name: &str, is_kernel32: bool) -> bool {
    const API_SET: &str = "api-ms-win-core-";
    import_name.eq_ignore_ascii_case(dll_name)
        || dll_name.eq_ignore_ascii_case("kernel32.dll")
            && !is_kernel32
            && import_name
                .get(..API_SET.len())
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case(API_SET))
}

/// The hooks that are for every module, for the modules that come later.
static FOR_ALL: Mutex<Vec<(String, Vec<HookSymbol>)>> = Mutex::new(Vec::new());

/// What the loader tells of a DLL, to those who asked with `LdrRegisterDllNotification`.
#[repr(C)]
struct DllNotification {
    flags: u32,
    full_name: *const c_void,
    base_name: *const c_void,
    base: HMODULE,
    size: u32,
}

const DLL_LOADED: u32 = 1;

// ntdll exports it under its plain name, also for x86.
#[cfg_attr(
    target_arch = "x86",
    link(name = "ntdll", kind = "raw-dylib", import_name_type = "undecorated")
)]
#[cfg_attr(not(target_arch = "x86"), link(name = "ntdll", kind = "raw-dylib"))]
extern "system" {
    fn LdrRegisterDllNotification(
        flags: u32,
        told: unsafe extern "system" fn(u32, *const DllNotification, *const c_void),
        context: *const c_void,
        cookie: *mut *mut c_void,
    ) -> i32;
}

/// The loader calls this for each DLL when its imports are resolved and before any of its code
/// runs, so the DLL never calls past the hooks.
unsafe extern "system" fn dll_loaded(reason: u32, dll: *const DllNotification, _: *const c_void) {
    if reason != DLL_LOADED {
        return;
    }
    let tables = FOR_ALL.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    apply_all((*dll).base, &tables);
}

/// Patches the imports from `dll_name` in `target`, or in every module if null: those loaded so
/// far, and each that is loaded later, e.g. the DLLs of a game made with Unity.
/// Games reach many functions through other DLLs, e.g. `DeviceIoControl` through hid.dll.
pub unsafe fn hook_table_apply(target: HMODULE, dll_name: &str, syms: &[HookSymbol]) -> usize {
    OURS.lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .extend(syms.iter().map(|sym| sym.patch as usize));
    if target.is_null() {
        // Kept before the modules are listed: one that is loaded meanwhile gets them either way.
        {
            let mut tables = FOR_ALL.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let same = |a: &HookSymbol, b: &HookSymbol| a.name == b.name && a.patch == b.patch;
            let kept = tables.iter().any(|(name, kept)| {
                name == dll_name
                    && kept.len() == syms.len()
                    && kept.iter().zip(syms).all(|(a, b)| same(a, b))
            });
            if !kept {
                tables.push((dll_name.to_string(), syms.to_vec()));
            }
        }
        static ASKED: Once = Once::new();
        ASKED.call_once(|| {
            let mut cookie = ptr::null_mut();
            LdrRegisterDllNotification(0, dll_loaded, ptr::null(), &mut cookie);
        });
        let modules = other_modules();
        return modules.iter().map(|m| apply_to_module(*m, dll_name, syms)).sum();
    }
    apply_to_module(target, dll_name, syms)
}

/// Patches the imports of `target` with all of `tables` at once, to the same end as
/// [`apply_to_module`] with one after the other, but with few calls of the system: some games
/// load and unload a DLL many times a second (CHUNITHM does it 90 times with d3dcompiler_43.dll).
unsafe fn apply_all(target: HMODULE, tables: &[(String, Vec<HookSymbol>)]) {
    let Some((base, nt)) = get_nt_headers(target) else {
        return;
    };
    let import_dir = (*nt).OptionalHeader.DataDirectory[IMAGE_DIRECTORY_ENTRY_IMPORT as usize];
    if import_dir.VirtualAddress == 0 || import_dir.Size == 0 {
        return;
    }
    let is_kernel32 = target == GetModuleHandleA(c"kernel32.dll".as_ptr().cast());

    // Where to write what.
    let mut patches: Vec<(*mut usize, usize)> = Vec::new();
    let mut desc = base.add(import_dir.VirtualAddress as usize) as *const IMAGE_IMPORT_DESCRIPTOR;
    while (*desc).Name != 0 {
        let import = &*desc;
        desc = desc.add(1);
        let names = import.Anonymous.OriginalFirstThunk;
        if names == 0 || import.FirstThunk == 0 {
            continue;
        }
        let import_name = CStr::from_ptr(base.add(import.Name as usize).cast()).to_string_lossy();
        let wanted: Vec<&[HookSymbol]> = tables
            .iter()
            .filter(|(dll_name, _)| import_matches(&import_name, dll_name, is_kernel32))
            .map(|(_, syms)| syms.as_slice())
            .collect();
        if wanted.is_empty() {
            continue;
        }
        let mut ilt = base.add(names as usize) as *const usize;
        let mut iat = base.add(import.FirstThunk as usize) as *mut usize;
        while *ilt != 0 {
            let entry = *ilt;
            let is_ordinal = entry & (1 << (usize::BITS - 1)) != 0;
            let name = (!is_ordinal).then(|| {
                let by_name = base.add(entry) as *const IMAGE_IMPORT_BY_NAME;
                CStr::from_ptr(ptr::addr_of!((*by_name).Name).cast()).to_bytes()
            });
            // Each table after the other, so that a later hook goes on to an earlier one.
            let mut value = *iat;
            let mut asked = None;
            for sym in wanted.iter().flat_map(|syms| syms.iter()) {
                let matched = match name {
                    Some(name) => name == sym.name.as_bytes(),
                    None => sym.ordinal != 0 && sym.ordinal == entry as u16,
                };
                if matched && value != sym.patch as usize {
                    let import_name = base.add(import.Name as usize);
                    if *asked.get_or_insert_with(|| theirs(import_name, base, entry, *iat)) {
                        break;
                    }
                    if let Some(link) = sym.link.filter(|link| (**link).is_null()) {
                        *link = value as *const c_void;
                    }
                    value = sym.patch as usize;
                }
            }
            if value != *iat {
                patches.push((iat, value));
            }
            ilt = ilt.add(1);
            iat = iat.add(1);
        }
    }

    // Written in one go: the entries of a module lie together.
    let (Some(first), Some(last)) =
        (patches.iter().map(|p| p.0).min(), patches.iter().map(|p| p.0).max())
    else {
        return;
    };
    let len = last as usize - first as usize + std::mem::size_of::<usize>();
    let mut old_protect = 0;
    if VirtualProtect(first.cast(), len, PAGE_EXECUTE_READWRITE, &mut old_protect) == 0 {
        return;
    }
    for (iat, value) in patches {
        *iat = value;
    }
    VirtualProtect(first.cast(), len, old_protect, &mut old_protect);
}

unsafe fn apply_to_module(target: HMODULE, dll_name: &str, syms: &[HookSymbol]) -> usize {
    let Some((base, nt)) = get_nt_headers(target) else {
        return 0;
    };
    let import_dir = (*nt).OptionalHeader.DataDirectory[IMAGE_DIRECTORY_ENTRY_IMPORT as usize];
    if import_dir.VirtualAddress == 0 || import_dir.Size == 0 {
        return 0;
    }
    let is_kernel32 = target == GetModuleHandleA(c"kernel32.dll".as_ptr().cast());

    let mut patched_count = 0;
    let mut desc = base.add(import_dir.VirtualAddress as usize) as *const IMAGE_IMPORT_DESCRIPTOR;
    while (*desc).Name != 0 {
        let import = &*desc;
        desc = desc.add(1);

        let import_name = CStr::from_ptr(base.add(import.Name as usize).cast()).to_string_lossy();
        let names = import.Anonymous.OriginalFirstThunk;
        // Without the name table there is no telling which function is which.
        if names == 0
            || import.FirstThunk == 0
            || !import_matches(&import_name, dll_name, is_kernel32)
        {
            continue;
        }

        let mut ilt = base.add(names as usize) as *const usize;
        let mut iat = base.add(import.FirstThunk as usize) as *mut usize;
        while *ilt != 0 {
            let entry = *ilt;
            let is_ordinal = entry & (1 << (usize::BITS - 1)) != 0;
            let matched = syms.iter().find(|sym| {
                if is_ordinal {
                    sym.ordinal != 0 && sym.ordinal == entry as u16
                } else {
                    let by_name = base.add(entry) as *const IMAGE_IMPORT_BY_NAME;
                    let name = CStr::from_ptr(ptr::addr_of!((*by_name).Name).cast());
                    name.to_bytes() == sym.name.as_bytes()
                }
            });
            let matched = matched.filter(|sym| *iat != sym.patch as usize);
            let name = base.add(import.Name as usize);
            if let Some(sym) = matched.filter(|_| !theirs(name, base, entry, *iat)) {
                if let Some(link) = sym.link {
                    if (*link).is_null() {
                        *link = *iat as *const c_void;
                    }
                }
                if pe_patch(iat as *mut u8, &(sym.patch as usize).to_ne_bytes()) == S_OK {
                    patched_count += 1;
                }
            }
            ilt = ilt.add(1);
            iat = iat.add(1);
        }
    }
    patched_count
}

/// What kind of code a process or DLL runs. srs runs the hook in both, e.g. in the x64 amdaemon
/// and the x86 game of CHUNITHM.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Arch {
    X64,
    X86,
}

impl std::fmt::Display for Arch {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str(match self {
            Arch::X64 => "x64",
            Arch::X86 => "x86",
        })
    }
}

impl Arch {
    /// That of this process.
    #[cfg(target_pointer_width = "64")]
    pub const NATIVE: Arch = Arch::X64;
    #[cfg(target_pointer_width = "32")]
    pub const NATIVE: Arch = Arch::X86;

    fn of_machine(machine: u16) -> Option<Arch> {
        match machine {
            0x8664 => Some(Arch::X64),
            0x014c => Some(Arch::X86),
            _ => None,
        }
    }

    /// From the headers of the file, `None` if it can't be read.
    pub fn of_dll(path: impl AsRef<std::path::Path>) -> Option<Arch> {
        use std::io::{Read, Seek, SeekFrom};
        let mut file = std::fs::File::open(path).ok()?;
        let mut dos = [0u8; 64];
        file.read_exact(&mut dos).ok()?;
        let nt = u32::from_le_bytes(dos[60..64].try_into().ok()?);
        let mut head = [0u8; 6];
        file.seek(SeekFrom::Start(nt.into())).ok()?;
        file.read_exact(&mut head).ok()?;
        if head[..4] != *b"PE\0\0" {
            return None;
        }
        Self::of_machine(u16::from_le_bytes([head[4], head[5]]))
    }

    /// For a process of srs.exe, which is x64.
    pub fn of_process(hproc: HANDLE) -> Arch {
        use windows_sys::Win32::System::Threading::IsWow64Process;
        let mut wow64 = 0;
        if unsafe { IsWow64Process(hproc, &mut wow64) } != 0 && wow64 != 0 {
            return Arch::X86;
        }
        Arch::NATIVE
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Where `module` has the function `name` in its import table.
    unsafe fn slot(module: HMODULE, name: &str) -> Option<*mut usize> {
        let (base, nt) = get_nt_headers(module)?;
        let dir = (*nt).OptionalHeader.DataDirectory[IMAGE_DIRECTORY_ENTRY_IMPORT as usize];
        let mut desc = base.add(dir.VirtualAddress as usize) as *const IMAGE_IMPORT_DESCRIPTOR;
        while (*desc).Name != 0 {
            let import = &*desc;
            desc = desc.add(1);
            let mut ilt = base.add(import.Anonymous.OriginalFirstThunk as usize) as *const usize;
            let mut iat = base.add(import.FirstThunk as usize) as *mut usize;
            while *ilt != 0 {
                if *ilt & (1 << (usize::BITS - 1)) == 0 {
                    let by_name = base.add(*ilt) as *const IMAGE_IMPORT_BY_NAME;
                    let found = CStr::from_ptr(ptr::addr_of!((*by_name).Name).cast());
                    if found.to_bytes() == name.as_bytes() {
                        return Some(iat);
                    }
                }
                (ilt, iat) = (ilt.add(1), iat.add(1));
            }
        }
        None
    }

    #[test]
    fn an_entry_that_somebody_else_has_hooked_is_left_to_them() {
        use windows_sys::Win32::System::LibraryLoader::LoadLibraryA;
        // As `CloseHandle` is called: whoever calls it while it is in its place, such as a
        // thread of the DLL itself, gets its stack back as it expects, in an x86 process too.
        type Closes = extern "system" fn(*mut c_void) -> i32;
        extern "system" fn theirs_is(_: *mut c_void) -> i32 {
            1
        }
        extern "system" fn first(_: *mut c_void) -> i32 {
            1
        }
        extern "system" fn second(_: *mut c_void) -> i32 {
            1
        }
        unsafe {
            let dlls = [c"version.dll", c"winhttp.dll", c"dbghelp.dll", c"setupapi.dll"];
            let found = dlls.iter().find_map(|dll| {
                let module = LoadLibraryA(dll.as_ptr().cast());
                Some((module, slot(module, "CloseHandle")?))
            });
            let (module, at) = found.expect("one of them closes handles");
            let real = *at;
            let hook =
                |patch: Closes| [HookSymbol::new("CloseHandle", patch as *const c_void, None)];
            let put = |value: usize| pe_patch(at as *mut u8, &value.to_ne_bytes());

            // Somebody was there first: it stays theirs, also for every table that comes.
            put(theirs_is as usize);
            assert_eq!(hook_table_apply(module, "kernel32.dll", &hook(first)), 0);
            apply_all(module, &[("kernel32.dll".to_string(), hook(first).to_vec())]);
            assert_eq!(*at, theirs_is as usize);

            // As the loader left it, it gets the hook, and a later hook of srs goes over it.
            put(real);
            assert_eq!(hook_table_apply(module, "kernel32.dll", &hook(first)), 1);
            assert_eq!(*at, first as usize);
            assert_eq!(hook_table_apply(module, "kernel32.dll", &hook(second)), 1);
            assert_eq!(*at, second as usize);
            put(real);
            apply_all(module, &[("kernel32.dll".to_string(), hook(first).to_vec())]);
            assert_eq!(*at, first as usize);
            put(real);
        }
    }

    #[test]
    fn api_sets_count_as_kernel32_except_in_kernel32() {
        let file_set = "api-ms-win-core-file-l1-1-0.dll";
        assert!(import_matches("KERNEL32.dll", "kernel32.dll", false));
        assert!(import_matches(file_set, "kernel32.dll", false));
        assert!(!import_matches(file_set, "kernel32.dll", true));
        assert!(!import_matches(file_set, "advapi32.dll", false));
        assert!(!import_matches("ntdll.dll", "kernel32.dll", false));
    }
}
