//! Loading DLLs into a process that srs starts, x64 or x86 alike.

use std::ffi::c_void;
use std::path::PathBuf;
use std::ptr;
use std::time::{Duration, Instant};

use windows_sys::Wdk::System::Threading::{NtQueryInformationProcess, ProcessBasicInformation};
use windows_sys::Win32::Foundation::{
    CloseHandle, GetLastError, HANDLE, HMODULE, MAX_PATH, WAIT_OBJECT_0,
};
use windows_sys::Win32::Storage::FileSystem::GetFullPathNameW;
use windows_sys::Win32::System::Diagnostics::Debug::{
    FlushInstructionCache, ReadProcessMemory, Wow64GetThreadContext, WriteProcessMemory,
    WOW64_CONTEXT, WOW64_CONTEXT_CONTROL,
};
use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
use windows_sys::Win32::System::Memory::{
    VirtualAllocEx, VirtualFreeEx, VirtualProtectEx, MEM_COMMIT, MEM_RELEASE, MEM_RESERVE,
    PAGE_EXECUTE_READWRITE, PAGE_READWRITE,
};
use windows_sys::Win32::System::ProcessStatus::{
    K32EnumProcessModulesEx, K32GetModuleBaseNameW, LIST_MODULES_32BIT,
};
use windows_sys::Win32::System::SystemServices::IMAGE_EXPORT_DIRECTORY;
use windows_sys::Win32::System::Threading::{
    CreateRemoteThread, GetExitCodeThread, IsWow64Process, ResumeThread, SuspendThread,
    WaitForSingleObject, INFINITE,
};

fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn full_path_wide(path: &str) -> std::result::Result<Vec<u16>, String> {
    let w = to_wide(path);
    let mut out = vec![0u16; MAX_PATH as usize * 2];
    let len = unsafe {
        GetFullPathNameW(w.as_ptr(), out.len() as u32, out.as_mut_ptr(), ptr::null_mut())
    };
    if len == 0 || len as usize >= out.len() {
        return Err(format!("Failed to resolve full path for '{path}'"));
    }
    out.truncate(len as usize + 1);
    Ok(out)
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
    /// That of srs.exe, which this module is for.
    pub const NATIVE: Arch = Arch::X64;

    fn of_machine(machine: u16) -> Option<Arch> {
        match machine {
            0x8664 => Some(Arch::X64),
            0x014c => Some(Arch::X86),
            _ => None,
        }
    }

    /// From the headers of the file, `None` if it can't be read.
    pub fn of_dll(path: &str) -> Option<Arch> {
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

    pub fn of_process(hproc: HANDLE) -> Arch {
        let mut wow64 = 0;
        if unsafe { IsWow64Process(hproc, &mut wow64) } != 0 && wow64 != 0 {
            return Arch::X86;
        }
        Arch::NATIVE
    }
}

/// Reads a `T` from another process.
unsafe fn read_remote<T: Copy>(hproc: HANDLE, at: usize) -> std::result::Result<T, String> {
    let mut value = std::mem::MaybeUninit::<T>::uninit();
    let size = std::mem::size_of::<T>();
    let mut read = 0usize;
    let ok =
        ReadProcessMemory(hproc, at as *const c_void, value.as_mut_ptr().cast(), size, &mut read);
    if ok == 0 || read != size {
        return Err(format!("ReadProcessMemory at 0x{at:x} failed: {}", GetLastError()));
    }
    Ok(value.assume_init())
}

/// Writes `data` over code of another process.
unsafe fn patch_remote(hproc: HANDLE, at: usize, data: &[u8]) -> std::result::Result<(), String> {
    let mut old = 0;
    if VirtualProtectEx(hproc, at as *const c_void, data.len(), PAGE_EXECUTE_READWRITE, &mut old)
        == 0
    {
        return Err(format!("VirtualProtectEx at 0x{at:x} failed: {}", GetLastError()));
    }
    let mut written = 0usize;
    let ok = WriteProcessMemory(
        hproc,
        at as *const c_void,
        data.as_ptr().cast(),
        data.len(),
        &mut written,
    );
    let error = GetLastError();
    VirtualProtectEx(hproc, at as *const c_void, data.len(), old, &mut old);
    FlushInstructionCache(hproc, at as *const c_void, data.len());
    if ok == 0 || written != data.len() {
        return Err(format!("WriteProcessMemory at 0x{at:x} failed: {error}"));
    }
    Ok(())
}

/// Where the exe of a process that hasn't run yet starts.
unsafe fn entry_point(hproc: HANDLE) -> std::result::Result<usize, String> {
    // `PROCESS_BASIC_INFORMATION`, whose second field is the address of the PEB.
    let mut info = [0usize; 6];
    let size = std::mem::size_of_val(&info) as u32;
    let status = NtQueryInformationProcess(
        hproc,
        ProcessBasicInformation,
        info.as_mut_ptr().cast(),
        size,
        ptr::null_mut(),
    );
    if status < 0 {
        return Err(format!("NtQueryInformationProcess failed: 0x{status:08x}"));
    }
    // `PEB::ImageBaseAddress`, of the PEB of our own kind.
    let base: usize = read_remote(hproc, info[1] + 2 * std::mem::size_of::<usize>())?;
    let nt = base + read_remote::<u32>(hproc, base + 0x3c)? as usize;
    // `IMAGE_OPTIONAL_HEADER::AddressOfEntryPoint`, at the same place in both kinds.
    let rva: u32 = read_remote(hproc, nt + 0x28)?;
    Ok(base + rva as usize)
}

/// Lets a new x86 process run up to its entry point and stops it there. A new process has nothing
/// but ntdll, and the hook needs the kernel32 of its kind, which only x86 code loads.
///
/// # Safety
/// `hproc` and `hthread` are a process that was created suspended and its main thread, with full
/// access. The thread stays suspended at the entry point.
pub unsafe fn run_to_entry(hproc: HANDLE, hthread: HANDLE) -> std::result::Result<(), String> {
    const SPIN: [u8; 2] = [0xEB, 0xFE]; // jmp $
    let entry = entry_point(hproc)?;
    let saved: [u8; 2] = read_remote(hproc, entry)?;
    patch_remote(hproc, entry, &SPIN)?;
    ResumeThread(hthread);

    let deadline = Instant::now() + Duration::from_secs(30);
    let result = loop {
        std::thread::sleep(Duration::from_millis(1));
        SuspendThread(hthread);
        let mut context: WOW64_CONTEXT = std::mem::zeroed();
        context.ContextFlags = WOW64_CONTEXT_CONTROL;
        if Wow64GetThreadContext(hthread, &mut context) != 0 && context.Eip as usize == entry {
            break Ok(());
        }
        if WaitForSingleObject(hproc, 0) == WAIT_OBJECT_0 {
            break Err("it ended before it started".to_string());
        }
        if Instant::now() > deadline {
            break Err("it did not get to its entry point within 30 seconds".to_string());
        }
        ResumeThread(hthread);
    };
    // Stopped either way, and back the way it was.
    patch_remote(hproc, entry, &saved)?;
    result
}

/// `LoadLibraryW` of an x86 process, from the export table of its kernel32.
unsafe fn load_library_x86(hproc: HANDLE) -> std::result::Result<usize, String> {
    let mut modules = [ptr::null_mut(); 512];
    let mut needed = 0;
    let size = std::mem::size_of_val(&modules) as u32;
    if K32EnumProcessModulesEx(hproc, modules.as_mut_ptr(), size, &mut needed, LIST_MODULES_32BIT)
        == 0
    {
        return Err(format!("EnumProcessModulesEx failed: {}", GetLastError()));
    }
    let count = (needed as usize / std::mem::size_of::<HMODULE>()).min(modules.len());
    let kernel32 = modules[..count]
        .iter()
        .find(|&&module| {
            let mut name = [0u16; 64];
            let len = K32GetModuleBaseNameW(hproc, module, name.as_mut_ptr(), name.len() as u32);
            String::from_utf16_lossy(&name[..len as usize]).eq_ignore_ascii_case("kernel32.dll")
        })
        .ok_or("the game has no kernel32.dll")?;
    let base = *kernel32 as usize;

    let nt = base + read_remote::<u32>(hproc, base + 0x3c)? as usize;
    // `IMAGE_OPTIONAL_HEADER32::DataDirectory[IMAGE_DIRECTORY_ENTRY_EXPORT]`.
    let exports = base + read_remote::<u32>(hproc, nt + 0x78)? as usize;
    let dir: IMAGE_EXPORT_DIRECTORY = read_remote(hproc, exports)?;
    let name_at = |i: usize| read_remote::<u32>(hproc, base + dir.AddressOfNames as usize + i * 4);
    for i in 0..dir.NumberOfNames as usize {
        let name: [u8; 13] = read_remote(hproc, base + name_at(i)? as usize)?;
        if &name == b"LoadLibraryW\0" {
            let ordinal: u16 =
                read_remote(hproc, base + dir.AddressOfNameOrdinals as usize + i * 2)?;
            let at = base + dir.AddressOfFunctions as usize + ordinal as usize * 4;
            return Ok(base + read_remote::<u32>(hproc, at)? as usize);
        }
    }
    Err("the kernel32.dll of the game has no LoadLibraryW".to_string())
}

/// Loads `dll_path` into the process, which is of `arch`, and waits until it is loaded.
///
/// # Safety
/// `hproc` is a process with full access. An x86 one has gotten to its entry point, see
/// [`run_to_entry`].
pub unsafe fn inject_dll(
    hproc: HANDLE,
    arch: Arch,
    dll_path: &str,
) -> std::result::Result<(), String> {
    let full_w = full_path_wide(dll_path)?;
    if !PathBuf::from(String::from_utf16_lossy(&full_w[..full_w.len() - 1])).exists() {
        return Err(format!("DLL does not exist: {dll_path}"));
    }

    let load_lib = if arch == Arch::NATIVE {
        let k32 = to_wide("kernel32.dll");
        let hk32 = GetModuleHandleW(k32.as_ptr());
        if hk32.is_null() {
            return Err(format!("GetModuleHandleW(kernel32.dll) failed: {}", GetLastError()));
        }
        GetProcAddress(hk32, c"LoadLibraryW".as_ptr().cast())
            .ok_or_else(|| "GetProcAddress(LoadLibraryW) failed".to_string())? as usize
    } else {
        load_library_x86(hproc)?
    };

    let byte_len = full_w.len() * 2;
    let remote_mem =
        VirtualAllocEx(hproc, ptr::null(), byte_len, MEM_COMMIT | MEM_RESERVE, PAGE_READWRITE);
    if remote_mem.is_null() {
        return Err(format!("VirtualAllocEx failed: {}", GetLastError()));
    }

    let mut written = 0usize;
    let ok = WriteProcessMemory(
        hproc,
        remote_mem,
        full_w.as_ptr() as *const c_void,
        byte_len,
        &mut written,
    );
    if ok == 0 {
        VirtualFreeEx(hproc, remote_mem, 0, MEM_RELEASE);
        return Err(format!("WriteProcessMemory failed: {}", GetLastError()));
    }

    // In an x86 process, the thread runs x86 code from there.
    let start_routine =
        std::mem::transmute::<usize, unsafe extern "system" fn(*mut c_void) -> u32>(load_lib);
    let hthread = CreateRemoteThread(
        hproc,
        ptr::null(),
        0,
        Some(start_routine),
        remote_mem,
        0,
        ptr::null_mut(),
    );
    if hthread.is_null() {
        VirtualFreeEx(hproc, remote_mem, 0, MEM_RELEASE);
        return Err(format!("CreateRemoteThread failed: {}", GetLastError()));
    }

    let wait_res = WaitForSingleObject(hthread, INFINITE);
    let mut exit_code: u32 = 0;
    GetExitCodeThread(hthread, &mut exit_code);
    CloseHandle(hthread);
    VirtualFreeEx(hproc, remote_mem, 0, MEM_RELEASE);

    if wait_res != WAIT_OBJECT_0 || exit_code == 0 {
        return Err(format!(
            "Remote LoadLibraryW('{dll_path}') failed (wait={wait_res}, exit=0x{exit_code:x})"
        ));
    }

    Ok(())
}
