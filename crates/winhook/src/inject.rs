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
    FlushInstructionCache, ReadProcessMemory, Wow64GetThreadContext, Wow64SetThreadContext,
    WriteProcessMemory, WOW64_CONTEXT, WOW64_CONTEXT_CONTROL, WOW64_CONTEXT_INTEGER,
};
use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
use windows_sys::Win32::System::Memory::{
    VirtualAllocEx, VirtualFreeEx, VirtualProtectEx, MEM_COMMIT, MEM_RELEASE, MEM_RESERVE,
    PAGE_EXECUTE_READ, PAGE_EXECUTE_READWRITE, PAGE_READONLY, PAGE_READWRITE,
};
use windows_sys::Win32::System::ProcessStatus::{
    K32EnumProcessModulesEx, K32GetModuleBaseNameW, LIST_MODULES_32BIT,
};
use windows_sys::Win32::System::SystemServices::IMAGE_EXPORT_DIRECTORY;
use windows_sys::Win32::System::Threading::{
    CreateRemoteThread, GetExitCodeThread, ResumeThread, SuspendThread, WaitForSingleObject,
    INFINITE,
};

pub use crate::pe::Arch;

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

/// Where the exe of a process is in its memory.
unsafe fn image_base(hproc: HANDLE) -> std::result::Result<usize, String> {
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
    read_remote(hproc, info[1] + 2 * std::mem::size_of::<usize>())
}

/// A program as its file lays it out, for [`fill_image`].
struct Layout {
    /// Where its optional header is in the file.
    optional: usize,
    pe64: bool,
    entry: u32,
    /// Where it asks to be.
    preferred: u64,
    size: usize,
    headers: usize,
    /// Its table of what to change when it is elsewhere: where and how long.
    moves: (usize, usize),
    /// Of each part: where in memory, how long there, where in the file, how long there, and
    /// what it may be used for.
    sections: Vec<(usize, usize, usize, usize, u32)>,
}

fn layout(file: &[u8]) -> Option<Layout> {
    let u16_at = |at: usize| Some(u16::from_le_bytes(file.get(at..at + 2)?.try_into().ok()?));
    let u32_at = |at: usize| Some(u32::from_le_bytes(file.get(at..at + 4)?.try_into().ok()?));
    let u64_at = |at: usize| Some(u64::from_le_bytes(file.get(at..at + 8)?.try_into().ok()?));
    let pe = u32_at(0x3c)? as usize;
    if file.get(..2)? != b"MZ" || file.get(pe..pe + 4)? != b"PE\0\0" {
        return None;
    }
    let optional = pe + 24;
    let pe64 = match u16_at(optional)? {
        0x20b => true,
        0x10b => false,
        _ => return None,
    };
    let preferred = match pe64 {
        true => u64_at(optional + 24)?,
        false => u32_at(optional + 28)?.into(),
    };
    let directories = optional + if pe64 { 112 } else { 96 };
    let first = optional + u16_at(pe + 20)? as usize;
    let section = |n: usize| {
        let at = first + n * 40;
        let part = |field: usize| Some(u32_at(at + field)? as usize);
        Some((part(12)?, part(8)?, part(20)?, part(16)?, u32_at(at + 36)?))
    };
    Some(Layout {
        optional,
        pe64,
        entry: u32_at(optional + 16)?,
        preferred,
        size: u32_at(optional + 56)? as usize,
        headers: u32_at(optional + 60)? as usize,
        moves: (u32_at(directories + 40)? as usize, u32_at(directories + 44)? as usize),
        sections: (0..u16_at(pe + 6)? as usize).map(section).collect::<Option<_>>()?,
    })
}

/// A program as it is in memory at `base`, from its file: each part where it belongs, and what
/// depends on where the program is changed for `base`.
fn image_at(file: &[u8], layout: &Layout, base: u64) -> std::result::Result<Vec<u8>, String> {
    let short = || "the file is shorter than it says".to_string();
    let mut image = vec![0u8; layout.size];
    let headers = layout.headers.min(layout.size);
    image[..headers].copy_from_slice(file.get(..headers).ok_or_else(short)?);
    for &(at, size, raw, raw_size, _) in &layout.sections {
        let len = size.min(raw_size);
        let part = file.get(raw..raw + len).ok_or_else(short)?;
        image.get_mut(at..at + len).ok_or_else(short)?.copy_from_slice(part);
    }
    let delta = base.wrapping_sub(layout.preferred);
    if delta != 0 {
        let (table, len) = layout.moves;
        if len == 0 {
            return Err("it is not where it asks to be, and has no table to move it by".into());
        }
        let mut block = table;
        while block + 8 <= table + len {
            let word = |image: &[u8], at: usize| {
                Some(u32::from_le_bytes(image.get(at..at + 4)?.try_into().ok()?) as usize)
            };
            let (page, size) = (word(&image, block), word(&image, block + 4));
            let (Some(page), Some(size)) = (page, size) else { return Err(short()) };
            if size < 8 {
                break;
            }
            for item in (block + 8..block + size).step_by(2) {
                let Some(entry) = image.get(item..item + 2) else { return Err(short()) };
                let entry = u16::from_le_bytes([entry[0], entry[1]]);
                let at = page + (entry & 0xfff) as usize;
                match entry >> 12 {
                    10 => {
                        let old = image.get(at..at + 8).ok_or_else(short)?;
                        let new = u64::from_le_bytes(old.try_into().unwrap()).wrapping_add(delta);
                        image[at..at + 8].copy_from_slice(&new.to_le_bytes());
                    }
                    3 => {
                        let old = image.get(at..at + 4).ok_or_else(short)?;
                        let new =
                            u32::from_le_bytes(old.try_into().unwrap()).wrapping_add(delta as u32);
                        image[at..at + 4].copy_from_slice(&new.to_le_bytes());
                    }
                    0 => {}
                    kind => return Err(format!("its table has a kind of entry that is {kind}")),
                }
            }
            block += size;
        }
        // As the loader has it of a program that it has moved.
        let at = layout.optional + if layout.pe64 { 24 } else { 28 };
        match layout.pe64 {
            true => image[at..at + 8].copy_from_slice(&base.to_le_bytes()),
            false => image[at..at + 4].copy_from_slice(&(base as u32).to_le_bytes()),
        }
    }
    // No control flow guard: what Windows knows of the valid targets is from the file that the
    // process was made of.
    let at = layout.optional + 70;
    let characteristics = u16::from_le_bytes([image[at], image[at + 1]]) & !0x4000;
    image[at..at + 2].copy_from_slice(&characteristics.to_le_bytes());
    Ok(image)
}

/// Writes `data` into another process and leaves it with `protect`.
unsafe fn write_remote(
    hproc: HANDLE,
    at: usize,
    data: &[u8],
    protect: u32,
) -> std::result::Result<(), String> {
    let mut old = 0;
    if VirtualProtectEx(hproc, at as *const c_void, data.len(), PAGE_READWRITE, &mut old) == 0 {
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
    VirtualProtectEx(hproc, at as *const c_void, data.len(), protect, &mut old);
    if ok == 0 || written != data.len() {
        return Err(format!("WriteProcessMemory at 0x{at:x} failed: {error}"));
    }
    Ok(())
}

#[link(name = "kernel32")]
extern "system" {
    fn GetThreadContext(thread: HANDLE, context: *mut c_void) -> i32;
    fn SetThreadContext(thread: HANDLE, context: *const c_void) -> i32;
}

/// Has the first thread of a process that has not run yet start at `entry`: Windows has it in
/// a register of the thread, from the file that the process was made of.
unsafe fn start_at(hthread: HANDLE, pe64: bool, entry: u64) -> std::result::Result<(), String> {
    if !pe64 {
        let mut context: WOW64_CONTEXT = std::mem::zeroed();
        context.ContextFlags = WOW64_CONTEXT_INTEGER;
        if Wow64GetThreadContext(hthread, &mut context) == 0 {
            return Err(format!("Wow64GetThreadContext failed: {}", GetLastError()));
        }
        context.Eax = entry as u32;
        if Wow64SetThreadContext(hthread, &context) == 0 {
            return Err(format!("Wow64SetThreadContext failed: {}", GetLastError()));
        }
        return Ok(());
    }
    // `CONTEXT` of x64: its flags are at 0x30, `CONTEXT_INTEGER` is 0x100002, and `Rcx`, where
    // the start of the thread is, is at 0x80. It is to be at an address that 16 divides.
    #[cfg(target_pointer_width = "64")]
    {
        #[repr(C, align(16))]
        struct Context([u8; 1232]);
        let mut context = Context([0; 1232]);
        context.0[0x30..0x34].copy_from_slice(&0x0010_0002u32.to_le_bytes());
        if GetThreadContext(hthread, context.0.as_mut_ptr().cast()) == 0 {
            return Err(format!("GetThreadContext failed: {}", GetLastError()));
        }
        context.0[0x80..0x88].copy_from_slice(&entry.to_le_bytes());
        if SetThreadContext(hthread, context.0.as_ptr().cast()) == 0 {
            return Err(format!("SetThreadContext failed: {}", GetLastError()));
        }
        Ok(())
    }
    #[cfg(not(target_pointer_width = "64"))]
    Err("an x64 process is started by an x64 srs".to_string())
}

/// Puts the program of `file` in the place of the program of a process that has not run yet,
/// which is as large and laid out the same: a program that is packed, with what it unpacks to.
/// From then on the process is that of `file`: Windows finds its DLLs and all else in it when
/// the process starts, and it starts where `file` starts.
///
/// # Safety
/// `hproc` and `hthread` are a process that was created suspended and its main thread, with full
/// access, neither of which has run.
pub unsafe fn fill_image(
    hproc: HANDLE,
    hthread: HANDLE,
    file: &[u8],
) -> std::result::Result<(), String> {
    let layout = layout(file).ok_or("it is no program")?;
    let base = image_base(hproc)?;
    let nt = base + read_remote::<u32>(hproc, base + 0x3c)? as usize;
    // `IMAGE_OPTIONAL_HEADER::SizeOfImage`, at the same place in both kinds.
    let room = read_remote::<u32>(hproc, nt + 0x50)? as usize;
    if room < layout.size {
        return Err(format!("it needs {} bytes, and the process has {room}", layout.size));
    }
    let image = image_at(file, &layout, base as u64)?;
    write_remote(hproc, base, &image[..layout.headers.min(layout.size)], PAGE_READONLY)?;
    for &(at, size, _, _, flags) in &layout.sections {
        let (run, write) = (flags & 0x2000_0000 != 0, flags & 0x8000_0000 != 0);
        let protect = match (run, write) {
            (true, true) => PAGE_EXECUTE_READWRITE,
            (true, false) => PAGE_EXECUTE_READ,
            (false, true) => PAGE_READWRITE,
            (false, false) => PAGE_READONLY,
        };
        let end = ((at + size + 0xfff) & !0xfff).min(layout.size);
        write_remote(hproc, base + at, &image[at..end], protect)?;
    }
    FlushInstructionCache(hproc, base as *const c_void, layout.size);
    start_at(hthread, layout.pe64, base as u64 + u64::from(layout.entry))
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

#[cfg(test)]
mod fill_tests {
    use super::*;

    /// A program of two parts for x64 that asks to be at 0x140000000: code at 0x1000 with an
    /// address of its own in it, and at 0x2000 the table that says so.
    fn program(table: bool) -> Vec<u8> {
        let mut file = vec![0u8; 0x230];
        let put = |file: &mut Vec<u8>, at: usize, bytes: &[u8]| {
            file[at..at + bytes.len()].copy_from_slice(bytes)
        };
        put(&mut file, 0, b"MZ");
        put(&mut file, 0x3c, &0x40u32.to_le_bytes());
        put(&mut file, 0x40, b"PE\0\0");
        put(&mut file, 0x46, &2u16.to_le_bytes());
        put(&mut file, 0x54, &0xf0u16.to_le_bytes());
        let optional = 0x58;
        put(&mut file, optional, &0x20bu16.to_le_bytes());
        put(&mut file, optional + 16, &0x1004u32.to_le_bytes());
        put(&mut file, optional + 24, &0x1_4000_0000u64.to_le_bytes());
        put(&mut file, optional + 56, &0x3000u32.to_le_bytes());
        put(&mut file, optional + 60, &0x200u32.to_le_bytes());
        // It may be anywhere, and has a table of where calls may go.
        put(&mut file, optional + 70, &0x4160u16.to_le_bytes());
        if table {
            put(&mut file, optional + 112 + 40, &0x2000u32.to_le_bytes());
            put(&mut file, optional + 112 + 44, &12u32.to_le_bytes());
        }
        for (n, (at, raw, flags)) in
            [(0x1000u32, 0x200u32, 0x6000_0020u32), (0x2000, 0x220, 0x4000_0040)].iter().enumerate()
        {
            let section = optional + 0xf0 + n * 40;
            put(&mut file, section + 8, &0x10u32.to_le_bytes());
            put(&mut file, section + 12, &at.to_le_bytes());
            put(&mut file, section + 16, &0x10u32.to_le_bytes());
            put(&mut file, section + 20, &raw.to_le_bytes());
            put(&mut file, section + 36, &flags.to_le_bytes());
        }
        put(&mut file, 0x208, &0x1_4000_1234u64.to_le_bytes());
        // One page, 0x1000, with one address of 64 bits at 8, and an entry that is none.
        put(&mut file, 0x220, &0x1000u32.to_le_bytes());
        put(&mut file, 0x224, &12u32.to_le_bytes());
        put(&mut file, 0x228, &0xa008u16.to_le_bytes());
        file
    }

    #[test]
    fn a_program_is_laid_out_in_memory_as_its_file_says() {
        let file = program(true);
        let layout = layout(&file).unwrap();
        assert!(layout.pe64 && layout.entry == 0x1004 && layout.size == 0x3000);
        assert_eq!(layout.sections.len(), 2);

        // Where it asks to be, it is as its file has it, part by part.
        let image = image_at(&file, &layout, 0x1_4000_0000).unwrap();
        assert_eq!(image.len(), 0x3000);
        assert_eq!(image[..2], *b"MZ");
        assert_eq!(image[0x1008..0x1010], 0x1_4000_1234u64.to_le_bytes());
        assert_eq!(image[0x2000..0x2004], 0x1000u32.to_le_bytes());
        // Without the control flow guard, which Windows has set up for another file.
        assert_eq!(image[0x58 + 70..0x58 + 72], 0x0160u16.to_le_bytes());

        // Elsewhere, what depends on where it is follows, and it says where it is.
        let image = image_at(&file, &layout, 0x7ff6_0000_0000).unwrap();
        assert_eq!(image[0x1008..0x1010], 0x7ff6_0000_1234u64.to_le_bytes());
        assert_eq!(image[0x58 + 24..0x58 + 32], 0x7ff6_0000_0000u64.to_le_bytes());
    }

    #[test]
    fn a_program_without_its_table_stays_where_it_asks_to_be() {
        let file = program(false);
        let layout = layout(&file).unwrap();
        assert!(image_at(&file, &layout, 0x1_4000_0000).is_ok());
        let moved = image_at(&file, &layout, 0x7ff6_0000_0000).unwrap_err();
        assert_eq!(moved, "it is not where it asks to be, and has no table to move it by");
        assert!(super::layout(b"MZ and no more").is_none());
    }
}
