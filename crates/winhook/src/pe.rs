use std::ffi::{c_void, CStr};
use std::ptr;

use windows_sys::core::HRESULT;
use windows_sys::Win32::Foundation::{GetLastError, E_FAIL, HANDLE, HMODULE, S_OK};
use windows_sys::Win32::System::Diagnostics::Debug::{
    FlushInstructionCache, IMAGE_DIRECTORY_ENTRY_IMPORT,
};
use windows_sys::Win32::System::LibraryLoader::{
    GetModuleHandleA, GetModuleHandleExW, GetModuleHandleW, GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS,
    GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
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

/// Patches the imports from `dll_name` in `target`, or in every module loaded so far if null.
/// Games reach many functions through other DLLs, e.g. `DeviceIoControl` through hid.dll.
pub unsafe fn hook_table_apply(target: HMODULE, dll_name: &str, syms: &[HookSymbol]) -> usize {
    if target.is_null() {
        let modules = other_modules();
        return modules.iter().map(|m| apply_to_module(*m, dll_name, syms)).sum();
    }
    apply_to_module(target, dll_name, syms)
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
            if let Some(sym) = matched.filter(|sym| *iat != sym.patch as usize) {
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
