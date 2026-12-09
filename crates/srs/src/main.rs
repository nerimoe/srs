#![allow(non_snake_case)]

use std::ffi::c_void;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{
    CloseHandle, DuplicateHandle, GetLastError, DBG_CONTINUE, DBG_EXCEPTION_NOT_HANDLED,
    DUPLICATE_SAME_ACCESS, HANDLE, MAX_PATH, WAIT_OBJECT_0,
};
use windows_sys::Win32::Storage::FileSystem::GetFullPathNameW;
use windows_sys::Win32::System::Diagnostics::Debug::{
    ContinueDebugEvent, DebugActiveProcess, DebugSetProcessKillOnExit, ReadProcessMemory,
    WaitForDebugEvent, WriteProcessMemory, DEBUG_EVENT, EXCEPTION_DEBUG_EVENT,
    EXIT_PROCESS_DEBUG_EVENT, OUTPUT_DEBUG_STRING_EVENT,
};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
    SetInformationJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
    JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
};
use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
use windows_sys::Win32::System::Memory::{
    VirtualAllocEx, VirtualFreeEx, MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_READWRITE,
};
use windows_sys::Win32::System::Threading::{
    CreateProcessW, CreateRemoteThread, GetCurrentProcess, GetExitCodeProcess, GetExitCodeThread,
    ResumeThread, TerminateProcess, WaitForSingleObject, CREATE_NEW_CONSOLE, CREATE_SUSPENDED, INFINITE,
    PROCESS_INFORMATION, STARTUPINFOW,
};

use bus::Bus;
use winhook::dprintf;
use winhook::toml::TomlDoc;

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

/// Job object that terminates all game processes whenever `srs.exe` exits or crashes.
struct JobObject(HANDLE);

impl JobObject {
    fn new() -> Result<Self, String> {
        unsafe {
            let handle = CreateJobObjectW(ptr::null(), ptr::null());
            if handle.is_null() {
                return Err(format!("CreateJobObjectW failed: {}", GetLastError()));
            }
            let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            let ok = SetInformationJobObject(
                handle,
                JobObjectExtendedLimitInformation,
                (&info as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            );
            if ok == 0 {
                let err = GetLastError();
                CloseHandle(handle);
                return Err(format!("SetInformationJobObject failed: {err}"));
            }
            Ok(Self(handle))
        }
    }

    fn assign(&self, hproc: HANDLE) -> Result<(), String> {
        let ok = unsafe { AssignProcessToJobObject(self.0, hproc) };
        if ok == 0 {
            return Err(format!("AssignProcessToJobObject failed: {}", unsafe { GetLastError() }));
        }
        Ok(())
    }
}

impl Drop for JobObject {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { CloseHandle(self.0) };
        }
    }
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

struct ChildProcess {
    hproc: HANDLE,
    hthread: HANDLE,
    debug_thread: Option<JoinHandle<()>>,
}

impl ChildProcess {
    fn spawn(
        cmdline: &str,
        dlls: &[String],
        job: &JobObject,
        debug_mode: bool,
        new_console: bool,
    ) -> Result<Self, String> {
        let mut cmdline_w = to_wide(cmdline);
        unsafe {
            let mut si: STARTUPINFOW = std::mem::zeroed();
            si.cb = std::mem::size_of::<STARTUPINFOW>() as u32;
            let mut pi: PROCESS_INFORMATION = std::mem::zeroed();

            // Always create suspended so job assignment and DLL injection finish before OEP runs.
            let ok = CreateProcessW(
                ptr::null(),
                cmdline_w.as_mut_ptr(),
                ptr::null(),
                ptr::null(),
                if new_console { 0 } else { 1 },
                CREATE_SUSPENDED | if new_console { CREATE_NEW_CONSOLE } else { 0 },
                ptr::null(),
                ptr::null(),
                &si,
                &mut pi,
            );
            if ok == 0 {
                return Err(format!(
                    "CreateProcessW failed (err={}): {}",
                    GetLastError(),
                    cmdline
                ));
            }

            let cleanup = |err: String| -> Result<Self, String> {
                TerminateProcess(pi.hProcess, 1);
                CloseHandle(pi.hThread);
                CloseHandle(pi.hProcess);
                Err(err)
            };

            if let Err(e) = job.assign(pi.hProcess) {
                return cleanup(e);
            }

            for dll in dlls {
                if let Err(e) = inject_dll(pi.hProcess, dll) {
                    return cleanup(e);
                }
            }

            let debug_thread = if debug_mode {
                let mut dup: HANDLE = ptr::null_mut();
                let me = GetCurrentProcess();
                if DuplicateHandle(me, pi.hProcess, me, &mut dup, 0, 0, DUPLICATE_SAME_ACCESS) != 0
                {
                    let pid = pi.dwProcessId;
                    let dup_raw = dup as usize;
                    let (ready_tx, ready_rx) = mpsc::channel();
                    let handle = std::thread::spawn(move || {
                        let hproc = dup_raw as HANDLE;
                        let attached = DebugActiveProcess(pid) != 0;
                        let _ = ready_tx.send(());
                        if attached {
                            run_debug_loop(hproc);
                        }
                        CloseHandle(hproc);
                    });
                    let _ = ready_rx.recv();
                    Some(handle)
                } else {
                    None
                }
            } else {
                None
            };

            ResumeThread(pi.hThread);
            Ok(Self {
                hproc: pi.hProcess,
                hthread: pi.hThread,
                debug_thread,
            })
        }
    }

    fn has_exited(&self) -> bool {
        unsafe { WaitForSingleObject(self.hproc, 0) == WAIT_OBJECT_0 }
    }

    fn wait(mut self) -> u32 {
        unsafe {
            WaitForSingleObject(self.hproc, INFINITE);
            if let Some(t) = self.debug_thread.take() {
                let _ = t.join();
            }
            let mut exit_code: u32 = 0;
            GetExitCodeProcess(self.hproc, &mut exit_code);
            exit_code
        }
    }

    fn terminate(&mut self) {
        unsafe {
            TerminateProcess(self.hproc, 0);
            WaitForSingleObject(self.hproc, 5000);
            if let Some(t) = self.debug_thread.take() {
                let _ = t.join();
            }
        }
    }
}

impl Drop for ChildProcess {
    fn drop(&mut self) {
        unsafe {
            if !self.hthread.is_null() {
                CloseHandle(self.hthread);
            }
            if !self.hproc.is_null() {
                CloseHandle(self.hproc);
            }
        }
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

/// Reports settings that do nothing, most likely because they are misspelled. `idle` are
/// plugins that are there but not running, so nobody reads their settings.
fn warn_unused(doc: &TomlDoc, idle: &[String], host_only: bool) {
    for key in doc.unused_keys() {
        if host_only
            && !key.starts_with("launch.")
            && !key.starts_with("device.")
            && !key.starts_with("plugin.")
        {
            continue;
        }
        let mut parts = key.split('.');
        let unread = match (parts.next(), parts.next(), parts.next()) {
            (Some("plugin"), Some("builtin"), Some(device)) => {
                !doc.get_bool(&format!("device.{device}.enable"), true)
            }
            (Some("plugin"), Some(name), _) => idle.iter().any(|i| i == name),
            _ => false,
        };
        if !unread {
            dprintf!("Config: WARNING: nothing uses '{key}'\n");
        }
    }
}

fn usage() {
    eprintln!("Usage: srs [-d] [-k <dll>]... [<target.exe> [args...]]");
    eprintln!("Starts a game with srs. Settings come from srs.toml in the current directory,");
    eprintln!("plugins from the plugins folder next to srs.exe.");
    eprintln!("Without a target, [launch] in srs.toml specifies daemon and/or game.");
    eprintln!("  -d         Print debug output");
    eprintln!("  -k <dll>   Also load this DLL before the game starts");
}

use plugins::launch;

enum LaunchPlan {
    Single { cmdline: String, hook: bool },
    Pair { daemon: String, game: String, game_hook: bool, game_delay_ms: u64, game_new_console: bool },
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut debug_mode = false;
    let mut extra_dlls: Vec<String> = Vec::new();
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
                extra_dlls.push(args[idx + 1].clone());
                idx += 2;
            }
            "-h" | "--help" => {
                usage();
                return;
            }
            _ => break,
        }
    }

    winhook::log::init_logging();
    if debug_mode {
        winhook::log::enable_stderr();
    }

    // Look for plugins next to srs.exe unless the user overrode SRS_PLUGINS.
    if std::env::var_os("SRS_PLUGINS").is_none() {
        if let Some(dir) = std::env::current_exe().ok().as_deref().and_then(Path::parent) {
            std::env::set_var("SRS_PLUGINS", dir.join("plugins"));
        }
    }

    dprintf!("--- Begin srs startup ---\n");
    let bus: &'static Bus = Box::leak(Box::default());
    let config_path = std::env::var_os("SRS_CONFIG")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("srs.toml"));
    let (doc, launch_session) =
        plugins::bootstrap_launch(bus, &config_path).unwrap_or_else(|reason| {
            eprintln!("srs: launch aborted by plugin: {reason}");
            std::process::exit(1);
        });
    let doc: &'static TomlDoc = Box::leak(Box::new(doc));

    // Always read [launch] so valid keys never trigger unused-setting warnings in CLI mode.
    let cfg_daemon = doc.get_str("launch.daemon", "");
    let cfg_game = doc.get_str("launch.game", "");
    let cfg_game_hook = doc.get_bool("launch.game_hook", true);
    let cfg_game_delay_ms = doc.get_u32("launch.game_delay_ms", 0) as u64;
    let cfg_game_new_console = doc.get_bool("launch.game_new_console", false);

    let plan = if idx < args.len() {
        let cmdline = args[idx..].iter().map(|a| quote_arg(a)).collect::<Vec<_>>().join(" ");
        LaunchPlan::Single { cmdline, hook: true }
    } else {
        let daemon = (!cfg_daemon.trim().is_empty()).then_some(cfg_daemon);
        let game = (!cfg_game.trim().is_empty()).then_some(cfg_game);
        match (daemon, game) {
            (Some(daemon), Some(game)) => LaunchPlan::Pair {
                daemon,
                game,
                game_hook: cfg_game_hook,
                game_delay_ms: cfg_game_delay_ms,
                game_new_console: cfg_game_new_console,
            },
            (Some(daemon), None) => LaunchPlan::Single { cmdline: daemon, hook: true },
            (None, Some(game)) => LaunchPlan::Single { cmdline: game, hook: cfg_game_hook },
            (None, None) => {
                eprintln!("srs: no target given and no [launch] daemon/game set in srs.toml");
                usage();
                std::process::exit(1);
            }
        }
    };

    let game_id = doc.get_str("platform.game_id", "SDEZ");
    devices::register(doc, bus);
    let idle: &'static [String] =
        Box::leak(plugins::load_plugins(launch_session, doc, &game_id).into_boxed_slice());

    let warned = Arc::new(AtomicBool::new(false));
    let (ready_tx, ready_rx) = mpsc::channel::<()>();
    let ready_tx = Mutex::new(ready_tx);
    let on_used_keys = Arc::new(move |keys: Vec<String>| {
        for key in keys {
            doc.mark_used(&key);
        }
        if !warned.swap(true, Ordering::AcqRel) {
            warn_unused(doc, idle, false);
        }
        if let Ok(tx) = ready_tx.lock() {
            let _ = tx.send(());
        }
    });

    let server = bus::ipc::Server::start(bus, Some(on_used_keys)).unwrap_or_else(|e| {
        eprintln!("srs: cannot start IPC server: {e}");
        std::process::exit(1);
    });
    std::env::set_var("SRS_IPC", server.pipe_name());
    dprintf!("---  End  srs startup (game={game_id}) ---\n");

    let any_hooked = match &plan {
        LaunchPlan::Single { hook, .. } => *hook,
        LaunchPlan::Pair { .. } => true,
    };
    if !any_hooked {
        warn_unused(doc, idle, true);
    }

    let hook = if any_hooked {
        Some(extract_hook().unwrap_or_else(|e| {
            eprintln!("srs: {e}");
            std::process::exit(1);
        }))
    } else {
        None
    };

    let job = JobObject::new().unwrap_or_else(|e| {
        eprintln!("srs: {e}");
        std::process::exit(1);
    });

    let make_dlls = |use_hook: bool| {
        let mut dlls = Vec::with_capacity(extra_dlls.len() + 1);
        if use_hook {
            if let Some(ref h) = hook {
                dlls.push(h.clone());
            }
        }
        dlls.extend(extra_dlls.iter().cloned());
        dlls
    };

    let exit_code = match plan {
        LaunchPlan::Single { cmdline, hook: use_hook } => {
            let child = ChildProcess::spawn(&cmdline, &make_dlls(use_hook), &job, debug_mode, false)
                .unwrap_or_else(|e| {
                    eprintln!("srs: {e}");
                    std::process::exit(1);
                });
            launch::emit_process_started(bus, "single", &cmdline);
            let code = child.wait();
            launch::emit_process_exited(bus, "single", code);
            code
        }
        LaunchPlan::Pair { daemon, game, game_hook, game_delay_ms, game_new_console } => {
            let mut daemon_proc = ChildProcess::spawn(&daemon, &make_dlls(true), &job, debug_mode, false)
                .unwrap_or_else(|e| {
                    eprintln!("srs: {e}");
                    std::process::exit(1);
                });
            launch::emit_process_started(bus, "daemon", &daemon);
            // Let the daemon connect and finish hook startup before launching the game.
            let deadline = Instant::now() + Duration::from_secs(10);
            while Instant::now() < deadline {
                if ready_rx.recv_timeout(Duration::from_millis(10)).is_ok()
                    || daemon_proc.has_exited()
                {
                    break;
                }
            }
            if game_delay_ms > 0 && !daemon_proc.has_exited() {
                let wait_until = Instant::now() + Duration::from_millis(game_delay_ms);
                while Instant::now() < wait_until && !daemon_proc.has_exited() {
                    std::thread::sleep(Duration::from_millis(50));
                }
            }
            let game_proc = ChildProcess::spawn(&game, &make_dlls(game_hook), &job, debug_mode, game_new_console)
                .unwrap_or_else(|e| {
                    eprintln!("srs: {e}");
                    daemon_proc.terminate();
                    std::process::exit(1);
                });
            launch::emit_process_started(bus, "game", &game);
            let code = game_proc.wait();
            launch::emit_process_exited(bus, "game", code);
            daemon_proc.terminate();
            launch::emit_process_exited(bus, "daemon", 0);
            code
        }
    };

    drop(server);
    drop(job);
    std::process::exit(exit_code as i32);
}
