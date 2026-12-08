#![allow(non_snake_case)]

use std::ffi::c_void;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::{Path, PathBuf};
use std::ptr;

use windows_sys::Win32::Foundation::{
    CloseHandle, GetLastError, DBG_CONTINUE, DBG_EXCEPTION_NOT_HANDLED, HANDLE, MAX_PATH,
    WAIT_OBJECT_0,
};
use windows_sys::Win32::Storage::FileSystem::GetFullPathNameW;
use windows_sys::Win32::System::Diagnostics::Debug::{
    ContinueDebugEvent, DebugSetProcessKillOnExit, ReadProcessMemory, WaitForDebugEvent,
    DEBUG_EVENT, EXCEPTION_DEBUG_EVENT, EXIT_PROCESS_DEBUG_EVENT, OUTPUT_DEBUG_STRING_EVENT,
};
use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
use windows_sys::Win32::System::Memory::{
    VirtualAllocEx, VirtualFreeEx, MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_READWRITE,
};
use windows_sys::Win32::System::Threading::{
    CreateProcessW, CreateRemoteThread, GetExitCodeProcess, GetExitCodeThread, ResumeThread,
    TerminateProcess, WaitForSingleObject, CREATE_SUSPENDED, DEBUG_ONLY_THIS_PROCESS, INFINITE,
    PROCESS_INFORMATION, STARTUPINFOW,
};

fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn full_path_wide(path: &str) -> Result<Vec<u16>, String> {
    let w = to_wide(path);
    let mut out = vec![0u16; MAX_PATH as usize * 2];
    let len = unsafe { GetFullPathNameW(w.as_ptr(), out.len() as u32, out.as_mut_ptr(), ptr::null_mut()) };
    if len == 0 || len as usize >= out.len() {
        return Err(format!("Failed to resolve full path for '{path}'"));
    }
    out.truncate(len as usize + 1);
    Ok(out)
}

fn quote_arg(arg: &str) -> String {
    if !arg.is_empty() && !arg.contains([' ', '\t', '"']) {
        return arg.to_string();
    }
    let mut out = String::from("\"");
    let mut backslashes = 0usize;
    for ch in arg.chars() {
        match ch {
            '\\' => backslashes += 1,
            '"' => {
                for _ in 0..(backslashes * 2 + 1) {
                    out.push('\\');
                }
                out.push('"');
                backslashes = 0;
            }
            _ => {
                for _ in 0..backslashes {
                    out.push('\\');
                }
                backslashes = 0;
                out.push(ch);
            }
        }
    }
    for _ in 0..(backslashes * 2) {
        out.push('\\');
    }
    out.push('"');
    out
}

unsafe fn inject_dll(hproc: HANDLE, dll_path: &str) -> Result<(), String> {
    let full_w = full_path_wide(dll_path)?;
    if !PathBuf::from(String::from_utf16_lossy(&full_w[..full_w.len() - 1])).exists() {
        return Err(format!("DLL does not exist: {dll_path}"));
    }

    let k32 = to_wide("kernel32.dll");
    let hk32 = GetModuleHandleW(k32.as_ptr());
    if hk32.is_null() {
        return Err(format!("GetModuleHandleW(kernel32.dll) failed: {}", GetLastError()));
    }
    let load_lib = GetProcAddress(hk32, b"LoadLibraryW\0".as_ptr())
        .ok_or_else(|| "GetProcAddress(LoadLibraryW) failed".to_string())?;

    let byte_len = full_w.len() * 2;
    let remote_mem = VirtualAllocEx(
        hproc,
        ptr::null(),
        byte_len,
        MEM_COMMIT | MEM_RESERVE,
        PAGE_READWRITE,
    );
    if remote_mem.is_null() {
        return Err(format!("VirtualAllocEx failed: {}", GetLastError()));
    }

    let mut written = 0usize;
    let ok = windows_sys::Win32::System::Diagnostics::Debug::WriteProcessMemory(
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

    let start_routine: unsafe extern "system" fn(*mut c_void) -> u32 =
        std::mem::transmute(load_lib);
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

unsafe fn run_debug_loop(hproc: HANDLE) {
    DebugSetProcessKillOnExit(0);
    let mut evt: DEBUG_EVENT = std::mem::zeroed();

    loop {
        if WaitForDebugEvent(&mut evt, INFINITE) == 0 {
            break;
        }
        let mut status = DBG_CONTINUE;

        match evt.dwDebugEventCode {
            OUTPUT_DEBUG_STRING_EVENT => {
                let info = evt.u.DebugString;
                let len = info.nDebugStringLength as usize;
                if len > 0 && !info.lpDebugStringData.is_null() {
                    if info.fUnicode != 0 {
                        let mut buf = vec![0u16; len];
                        let mut read = 0usize;
                        if ReadProcessMemory(
                            hproc,
                            info.lpDebugStringData as *const c_void,
                            buf.as_mut_ptr() as *mut c_void,
                            len * 2,
                            &mut read,
                        ) != 0
                        {
                            let n = (read / 2).min(len);
                            let s = String::from_utf16_lossy(&buf[..n]);
                            print!("{}", s.trim_end_matches('\0'));
                        }
                    } else {
                        let mut buf = vec![0u8; len];
                        let mut read = 0usize;
                        if ReadProcessMemory(
                            hproc,
                            info.lpDebugStringData as *const c_void,
                            buf.as_mut_ptr() as *mut c_void,
                            len,
                            &mut read,
                        ) != 0
                        {
                            let s = String::from_utf8_lossy(&buf[..read]);
                            print!("{}", s.trim_end_matches('\0'));
                        }
                    }
                }
            }
            EXCEPTION_DEBUG_EVENT => {
                let code = evt.u.Exception.ExceptionRecord.ExceptionCode;
                // Breakpoint / single-step initial loader breakpoint gets handled;
                // forward other exceptions to target's own SEH handlers.
                if code != 0x80000003u32 as i32 && code != 0x4000001fu32 as i32 {
                    status = DBG_EXCEPTION_NOT_HANDLED;
                }
            }
            EXIT_PROCESS_DEBUG_EVENT => {
                ContinueDebugEvent(evt.dwProcessId, evt.dwThreadId, status);
                break;
            }
            _ => {}
        }

        ContinueDebugEvent(evt.dwProcessId, evt.dwThreadId, status);
    }
}

/// Processes can only load code from a file, so the hook DLL inside this exe is written to
/// `%LOCALAPPDATA%\srs` first. Files of older versions are cleaned up.
fn extract_hook() -> Result<String, String> {
    static HOOK: &[u8] = include_bytes!(env!("SRS_HOOK_DLL"));

    let base = std::env::var_os("LOCALAPPDATA").map_or_else(std::env::temp_dir, PathBuf::from);
    let dir = base.join("srs");
    let mut hasher = DefaultHasher::new();
    HOOK.hash(&mut hasher);
    let path = dir.join(format!("srs_hook-{:016x}.dll", hasher.finish()));

    // Never trust a file that merely has the right name.
    if std::fs::read(&path).ok().as_deref() != Some(HOOK) {
        // Renamed into place, as another srs.exe may be doing the same right now.
        let temp = dir.join(format!("srs_hook-{}.tmp", std::process::id()));
        std::fs::create_dir_all(&dir)
            .and_then(|_| std::fs::write(&temp, HOOK))
            .and_then(|_| std::fs::rename(&temp, &path))
            .or_else(|e| match std::fs::read(&path) {
                Ok(bytes) if bytes == HOOK => Ok(()),
                _ => Err(format!("cannot write {}: {e}", path.display())),
            })?;
    }
    for entry in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with("srs_hook-") && name.ends_with(".dll") && entry.path() != path {
            // Fails if a game is still using it.
            let _ = std::fs::remove_file(entry.path());
        }
    }
    Ok(path.to_string_lossy().into_owned())
}

fn usage() {
    eprintln!("Usage: srs [-d] [-k <dll>]... <target.exe> [args...]");
    eprintln!("Starts a game with srs. Settings come from srs.toml in the current directory,");
    eprintln!("plugins from the plugins folder next to srs.exe.");
    eprintln!("  -d         Print the debug output of the game");
    eprintln!("  -k <dll>   Also load this DLL before the game starts");
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut debug_mode = false;
    let mut dlls: Vec<String> = Vec::new();
    let mut idx = 0usize;

    while idx < args.len() {
        match args[idx].as_str() {
            "-d" => {
                debug_mode = true;
                idx += 1;
            }
            "-k" => {
                if idx + 1 >= args.len() {
                    eprintln!("srs: -k requires a DLL path");
                    usage();
                    std::process::exit(1);
                }
                dlls.push(args[idx + 1].clone());
                idx += 2;
            }
            "-h" | "--help" => {
                usage();
                return;
            }
            _ => break,
        }
    }

    if idx >= args.len() {
        usage();
        std::process::exit(1);
    }

    let hook = extract_hook().unwrap_or_else(|e| {
        eprintln!("srs: {e}");
        std::process::exit(1);
    });
    dlls.insert(0, hook);
    // The hook DLL is somewhere else, so tell it where to look for plugins.
    if std::env::var_os("SRS_PLUGINS").is_none() {
        if let Some(dir) = std::env::current_exe().ok().as_deref().and_then(Path::parent) {
            std::env::set_var("SRS_PLUGINS", dir.join("plugins"));
        }
    }

    let cmdline = args[idx..]
        .iter()
        .map(|a| quote_arg(a))
        .collect::<Vec<_>>()
        .join(" ");
    let mut cmdline_w = to_wide(&cmdline);

    unsafe {
        let mut si: STARTUPINFOW = std::mem::zeroed();
        si.cb = std::mem::size_of::<STARTUPINFOW>() as u32;
        let mut pi: PROCESS_INFORMATION = std::mem::zeroed();

        // Always create suspended first so DLL injection completes before OEP runs.
        // If -d is requested, attach as debugger via DEBUG_ONLY_THIS_PROCESS after or during creation.
        // Note: With DEBUG_ONLY_THIS_PROCESS, CreateRemoteThread runs after we pump events,
        // so we create suspended WITHOUT debug first, inject cleanly, then optionally attach debugger!
        let ok = CreateProcessW(
            ptr::null(),
            cmdline_w.as_mut_ptr(),
            ptr::null(),
            ptr::null(),
            1,
            CREATE_SUSPENDED,
            ptr::null(),
            ptr::null(),
            &si,
            &mut pi,
        );
        if ok == 0 {
            eprintln!(
                "srs: CreateProcessW failed (err={}): {}",
                GetLastError(),
                cmdline
            );
            std::process::exit(1);
        }

        for dll in &dlls {
            if let Err(e) = inject_dll(pi.hProcess, dll) {
                eprintln!("srs: {e}");
                TerminateProcess(pi.hProcess, 1);
                CloseHandle(pi.hThread);
                CloseHandle(pi.hProcess);
                std::process::exit(1);
            }
        }

        if debug_mode {
            let _ = windows_sys::Win32::System::Diagnostics::Debug::DebugActiveProcess(
                pi.dwProcessId,
            );
            let _ = DEBUG_ONLY_THIS_PROCESS;
        }

        ResumeThread(pi.hThread);

        if debug_mode {
            run_debug_loop(pi.hProcess);
        } else {
            WaitForSingleObject(pi.hProcess, INFINITE);
        }

        let mut exit_code: u32 = 0;
        GetExitCodeProcess(pi.hProcess, &mut exit_code);
        CloseHandle(pi.hThread);
        CloseHandle(pi.hProcess);
        std::process::exit(exit_code as i32);
    }
}
