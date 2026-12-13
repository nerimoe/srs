//! Built-in `launch` plugin: starts the game, with the hook of srs in it, and ends srs when the game
//! ends. Without it, srs only serves whatever is started some other way.
//!
//! What it starts comes from `srs.exe <command>`, or else from `[launch]`. Events of `launch`:
//! - `launch.process.started`: `"<role>\t<command line>"`
//! - `launch.process.exited`: `"<role>\t<exit code>"`
//!
//! where the role is `daemon`, `game` or `single`.

use std::ffi::c_void;
use std::path::PathBuf;
use std::ptr;
use std::sync::mpsc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use windows_sys::Wdk::System::Threading::{NtQueryInformationProcess, ProcessBasicInformation};
use windows_sys::Win32::Foundation::{
    CloseHandle, DuplicateHandle, GetLastError, DBG_CONTINUE, DBG_EXCEPTION_NOT_HANDLED,
    DUPLICATE_SAME_ACCESS, HANDLE, HMODULE, MAX_PATH, WAIT_OBJECT_0,
};
use windows_sys::Win32::Storage::FileSystem::GetFullPathNameW;
use windows_sys::Win32::System::Diagnostics::Debug::{
    ContinueDebugEvent, DebugActiveProcess, DebugSetProcessKillOnExit, FlushInstructionCache,
    ReadProcessMemory, WaitForDebugEvent, Wow64GetThreadContext, WriteProcessMemory, DEBUG_EVENT,
    EXCEPTION_DEBUG_EVENT, EXIT_PROCESS_DEBUG_EVENT, OUTPUT_DEBUG_STRING_EVENT, WOW64_CONTEXT,
    WOW64_CONTEXT_CONTROL,
};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
    SetInformationJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
    JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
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
    CreateProcessW, CreateRemoteThread, GetCurrentProcess, GetExitCodeProcess, GetExitCodeThread,
    IsWow64Process, ResumeThread, SuspendThread, TerminateProcess, WaitForSingleObject,
    CREATE_NEW_CONSOLE, CREATE_SUSPENDED, INFINITE, PROCESS_INFORMATION, STARTUPINFOW,
};

use srs_plugin::builtin::Srs;
use srs_plugin::{config, Ctx, Event, Plugin, Result, Stop, Update};
use winhook::dprintf;

config! {
    #[name(en = "Start the game", zh = "启动游戏", ja = "ゲームの起動")]
    #[doc(
        en = "Starts the game when srs runs. What is given on the command line of srs.exe comes first.
              enable = false: srs starts nothing, and you start the game yourself.",
        zh = "运行 srs 时自动启动游戏。如果在 srs.exe 的命令行里指定了要启动的程序，则以命令行为准。
              enable = false 时 srs 什么也不启动，需要你自己启动游戏。",
        ja = "srs の実行時にゲームを起動します。srs.exe のコマンドラインで指定した場合はそちらが優先です。
              enable = false なら srs は何も起動しないので、ゲームは自分で起動します。",
    )]
    pub struct Settings {
        #[name(en = "amdaemon", zh = "amdaemon", ja = "amdaemon")]
        #[doc(
            en = "Started first, usually amdaemon. Empty for the game alone.",
            zh = "先启动的程序，通常是 amdaemon。留空则只启动游戏。",
            ja = "最初に起動するもの。普通は amdaemon。空欄ならゲームだけを起動します。",
        )]
        daemon: String = "",
        #[name(en = "Game", zh = "游戏", ja = "ゲーム")]
        #[doc(
            en = "The game itself. When it is closed, so is srs.",
            zh = "游戏本体。游戏关闭时 srs 也会退出。",
            ja = "ゲーム本体。ゲームを閉じると srs も終了します。",
        )]
        game: String = "",
        #[name(en = "srs in the game, too", zh = "游戏本体也加载 srs", ja = "ゲーム本体にも srs を")]
        #[doc(
            en = "Off: only amdaemon gets srs, which is how maimai DX and others talk to their devices.",
            zh = "关闭时只有 amdaemon 加载 srs。maimai DX 等游戏就是由 amdaemon 和设备通信的。",
            ja = "オフなら srs を読み込むのは amdaemon だけです。maimai DX などは amdaemon がデバイスとやり取りします。",
        )]
        #[advanced]
        game_hook: bool = true,
        #[name(en = "Wait before the game", zh = "游戏延迟启动", ja = "ゲーム起動までの待ち時間")]
        #[doc(
            en = "Milliseconds to wait after amdaemon is ready.",
            zh = "amdaemon 准备好之后再等待的毫秒数。",
            ja = "amdaemon の準備ができてから待つミリ秒数。",
        )]
        game_delay_ms: u32 = 0,
        #[name(en = "Window for the game's output", zh = "游戏输出单独开窗口", ja = "ゲームの出力を別ウィンドウに")]
        #[doc(
            en = "Shows what the game writes in a console window of its own.",
            zh = "把游戏输出的文字显示在单独的控制台窗口里。",
            ja = "ゲームが出力する文字を専用のコンソールウィンドウに表示します。",
        )]
        game_new_console: bool = false,
    }
}

/// What to start.
#[derive(Clone, PartialEq)]
enum Plan {
    Single { command: String, hook: bool },
    Pair { daemon: String, game: String, game_hook: bool, delay: Duration, new_console: bool },
}

impl Plan {
    fn new(command: String, settings: &Settings) -> Option<Self> {
        if !command.is_empty() {
            return Some(Plan::Single { command, hook: true });
        }
        let daemon = settings.daemon.trim().to_string();
        let game = settings.game.trim().to_string();
        match (daemon.is_empty(), game.is_empty()) {
            (false, false) => Some(Plan::Pair {
                daemon,
                game,
                game_hook: settings.game_hook,
                delay: Duration::from_millis(settings.game_delay_ms.into()),
                new_console: settings.game_new_console,
            }),
            (false, true) => Some(Plan::Single { command: daemon, hook: true }),
            (true, false) => Some(Plan::Single { command: game, hook: settings.game_hook }),
            (true, true) => None,
        }
    }
}

pub struct Launch {
    /// Ends every process when the plugin stops, or when srs does in whichever way.
    _job: Option<Job>,
}

impl Plugin for Launch {
    const NAME: &'static str = "launch";
    const PROVIDES: &'static [&'static str] = &["launch"];
    type Config = Settings;
    type Uses = Srs;

    fn start(ctx: Ctx, settings: Settings, srs: Srs) -> Result<Self> {
        let svc = ctx.provide("launch")?;
        let events = (svc.event("launch.process.started")?, svc.event("launch.process.exited")?);
        let Some(plan) = Plan::new(srs.command()?, &settings) else {
            dprintf!("Launch: nothing to start, set 'game' in [launch]\n");
            return Ok(Self { _job: None });
        };
        let job = Job::new()?;
        let processes = Processes {
            job: job.0 as usize,
            hooks: srs.hooks()?,
            dlls: srs.dlls()?,
            debug: srs.debug()?,
        };
        let (ready_tx, ready) = mpsc::channel();
        srs.on_hook_ready(move || _ = ready_tx.send(()))?;
        ctx.spawn("processes", move |stop| {
            // The game should find everything in place.
            ctx.wait_for_changes(Duration::from_secs(30));
            if stop.is_set() {
                return;
            }
            let code = processes.run(&plan, &stop, &ready, &events);
            if let Some(code) = code {
                let _ = srs.exit(code);
            }
        })?;
        Ok(Self { _job: Some(job) })
    }

    fn update(&mut self, _: Ctx, _: Settings) -> Result<Update> {
        if self._job.is_some() {
            dprintf!("Launch: new settings apply the next time srs starts\n");
            return Ok(Update::Applied);
        }
        Ok(Update::Restart)
    }
}

struct Processes {
    job: usize,
    /// One for each kind of process.
    hooks: Vec<String>,
    dlls: Vec<String>,
    debug: bool,
}

impl Processes {
    /// The DLLs for a process of `arch`: the hook of that kind, and those from the command line
    /// that are of that kind.
    fn dlls(&self, arch: Arch, hook: bool) -> std::result::Result<Vec<String>, String> {
        let mut dlls = Vec::new();
        if hook {
            let found = self.hooks.iter().find(|dll| Arch::of_dll(dll) == Some(arch));
            dlls.push(found.cloned().ok_or_else(|| format!("srs has no hook for {arch} games"))?);
        }
        for dll in &self.dlls {
            match Arch::of_dll(dll) {
                Some(kind) if kind != arch => {
                    dprintf!("Launch: not loading {dll}, which is {kind}, into a {arch} game\n")
                }
                _ => dlls.push(dll.clone()),
            }
        }
        Ok(dlls)
    }

    fn spawn(&self, command: &str, hook: bool, new_console: bool) -> Option<Child> {
        let dlls = |arch| self.dlls(arch, hook);
        match Child::spawn(command, dlls, self.job as HANDLE, self.debug, new_console) {
            Ok(child) => Some(child),
            Err(e) => {
                dprintf!("Launch: {e}\n");
                None
            }
        }
    }

    /// Runs `plan` until the game ends, and returns its exit code. `None` if the plugin stops first.
    fn run(
        &self,
        plan: &Plan,
        stop: &Stop,
        ready: &mpsc::Receiver<()>,
        (started, exited): &(Event, Event),
    ) -> Option<u32> {
        let tell = |event: &Event, role: &str, what: &str| {
            if event.has_subscribers() {
                event.publish(format!("{role}\t{what}").as_bytes());
            }
        };
        match plan {
            Plan::Single { command, hook } => {
                let Some(child) = self.spawn(command, *hook, false) else {
                    return Some(1);
                };
                tell(started, "single", command);
                let code = child.wait(stop)?;
                tell(exited, "single", &code.to_string());
                Some(code)
            }
            Plan::Pair { daemon, game, game_hook, delay, new_console } => {
                let mut daemon_process = self.spawn(daemon, true, false)?;
                tell(started, "daemon", daemon);
                // Let the daemon connect and finish starting the hook before the game comes.
                let deadline = Instant::now() + Duration::from_secs(10);
                while Instant::now() < deadline && !daemon_process.has_exited() {
                    if stop.is_set() {
                        return None;
                    }
                    if ready.recv_timeout(Duration::from_millis(10)).is_ok() {
                        break;
                    }
                }
                let until = Instant::now() + *delay;
                while Instant::now() < until && !daemon_process.has_exited() {
                    if !stop.sleep(Duration::from_millis(50)) {
                        return None;
                    }
                }
                let Some(game_process) = self.spawn(game, *game_hook, *new_console) else {
                    daemon_process.terminate();
                    return Some(1);
                };
                tell(started, "game", game);
                let code = game_process.wait(stop)?;
                tell(exited, "game", &code.to_string());
                daemon_process.terminate();
                tell(exited, "daemon", "0");
                Some(code)
            }
        }
    }
}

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

fn err<T>(what: String) -> Result<T> {
    Err(std::io::Error::other(what).into())
}

/// Job object that terminates all processes in it once it is closed, also if srs crashes.
struct Job(HANDLE);

// A handle may be used by any thread.
unsafe impl Send for Job {}

impl Job {
    fn new() -> Result<Self> {
        unsafe {
            let handle = CreateJobObjectW(ptr::null(), ptr::null());
            if handle.is_null() {
                return err(format!("CreateJobObjectW failed: {}", GetLastError()));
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
                let error = GetLastError();
                CloseHandle(handle);
                return err(format!("SetInformationJobObject failed: {error}"));
            }
            Ok(Self(handle))
        }
    }
}

impl Drop for Job {
    fn drop(&mut self) {
        unsafe { CloseHandle(self.0) };
    }
}

/// What kind of code a process or DLL runs. srs runs the hook in both, e.g. in the x64 amdaemon
/// and the x86 game of CHUNITHM.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Arch {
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
    #[cfg(target_pointer_width = "64")]
    const NATIVE: Arch = Arch::X64;
    #[cfg(target_pointer_width = "32")]
    const NATIVE: Arch = Arch::X86;

    fn of_machine(machine: u16) -> Option<Arch> {
        match machine {
            0x8664 => Some(Arch::X64),
            0x014c => Some(Arch::X86),
            _ => None,
        }
    }

    /// From the headers of the file, `None` if it can't be read.
    fn of_dll(path: &str) -> Option<Arch> {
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

    fn of_process(hproc: HANDLE) -> Arch {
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
#[cfg(target_pointer_width = "64")]
unsafe fn run_to_entry(hproc: HANDLE, hthread: HANDLE) -> std::result::Result<(), String> {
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

#[cfg(target_pointer_width = "32")]
unsafe fn run_to_entry(_: HANDLE, _: HANDLE) -> std::result::Result<(), String> {
    Err("this srs.exe is x86, and can only start x86 games".to_string())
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

unsafe fn inject_dll(hproc: HANDLE, arch: Arch, dll_path: &str) -> std::result::Result<(), String> {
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

/// Prints what the process says through `OutputDebugString`.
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

struct Child {
    hproc: HANDLE,
    hthread: HANDLE,
    debug_thread: Option<JoinHandle<()>>,
}

impl Child {
    fn spawn(
        cmdline: &str,
        dlls: impl FnOnce(Arch) -> std::result::Result<Vec<String>, String>,
        job: HANDLE,
        debug_mode: bool,
        new_console: bool,
    ) -> std::result::Result<Self, String> {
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
                return Err(format!("CreateProcessW failed (err={}): {}", GetLastError(), cmdline));
            }

            let cleanup = |err: String| -> std::result::Result<Self, String> {
                TerminateProcess(pi.hProcess, 1);
                CloseHandle(pi.hThread);
                CloseHandle(pi.hProcess);
                Err(err)
            };

            if AssignProcessToJobObject(job, pi.hProcess) == 0 {
                return cleanup(format!("AssignProcessToJobObject failed: {}", GetLastError()));
            }

            let arch = Arch::of_process(pi.hProcess);
            let dlls = match dlls(arch) {
                Ok(dlls) => dlls,
                Err(e) => return cleanup(e),
            };
            if arch != Arch::NATIVE && !dlls.is_empty() {
                if let Err(e) = run_to_entry(pi.hProcess, pi.hThread) {
                    return cleanup(format!("cannot start {cmdline}: {e}"));
                }
            }
            for dll in &dlls {
                if let Err(e) = inject_dll(pi.hProcess, arch, dll) {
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
            Ok(Self { hproc: pi.hProcess, hthread: pi.hThread, debug_thread })
        }
    }

    fn has_exited(&self) -> bool {
        unsafe { WaitForSingleObject(self.hproc, 0) == WAIT_OBJECT_0 }
    }

    /// The exit code, or `None` if the plugin has to stop first.
    fn wait(mut self, stop: &Stop) -> Option<u32> {
        while unsafe { WaitForSingleObject(self.hproc, 50) } != WAIT_OBJECT_0 {
            if stop.is_set() {
                return None;
            }
        }
        if let Some(t) = self.debug_thread.take() {
            let _ = t.join();
        }
        let mut exit_code: u32 = 0;
        unsafe { GetExitCodeProcess(self.hproc, &mut exit_code) };
        Some(exit_code)
    }

    fn terminate(&mut self) {
        unsafe {
            TerminateProcess(self.hproc, 0);
            WaitForSingleObject(self.hproc, 5000);
        }
        if let Some(t) = self.debug_thread.take() {
            let _ = t.join();
        }
    }
}

impl Drop for Child {
    fn drop(&mut self) {
        unsafe {
            CloseHandle(self.hthread);
            CloseHandle(self.hproc);
        }
    }
}
