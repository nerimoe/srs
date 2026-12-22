//! Built-in `launch` plugin: starts the game, with the hook of srs in it, and ends srs when the game
//! ends. Without it, srs only serves whatever is started some other way.
//!
//! What it starts comes from `srs.exe <command>`, or else from `[launch]`: the game, or without one
//! that of the state `game`, after the daemon, or without one what the hook `daemon` says, such as
//! amdaemon as the plugin `amdaemon` has it. Notification states of `launch`:
//! - `launch.process.started`: `"<role>\t<command line>"`
//! - `launch.process.exited`: `"<role>\t<exit code>"`
//!
//! where the role is `daemon`, `game` or `single`. States of `launch`, which plugins set and
//! `launch` reads when it starts the processes:
//! - `game`: the game, with its arguments, for when `[launch]` names none, as `auto` finds it.
//! - `game_hook`: `[0]` if only amdaemon needs srs, as the game leaves its devices to it.
//! - `game_dlls`, `daemon_dlls`: more DLLs to load into the game or the daemon, one path per line,
//!   as `[launch]` has them too. Only those of the kind of the process are loaded.
//!
//! Its hook `daemon` runs when it is about to start the processes: a plugin that knows what to
//! start before the game sets it, as a command line. With `srs.exe --describe` it starts nothing.

use std::ffi::c_void;
use std::ptr;
use std::sync::mpsc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{
    CloseHandle, DuplicateHandle, GetLastError, DBG_CONTINUE, DBG_EXCEPTION_NOT_HANDLED,
    DUPLICATE_SAME_ACCESS, HANDLE, WAIT_OBJECT_0,
};
use windows_sys::Win32::System::Diagnostics::Debug::{
    ContinueDebugEvent, DebugActiveProcess, DebugSetProcessKillOnExit, ReadProcessMemory,
    WaitForDebugEvent, DEBUG_EVENT, EXCEPTION_DEBUG_EVENT, EXIT_PROCESS_DEBUG_EVENT,
    OUTPUT_DEBUG_STRING_EVENT,
};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
    SetInformationJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
    JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
};
use windows_sys::Win32::System::Threading::{
    CreateProcessW, GetCurrentProcess, GetExitCodeProcess, ResumeThread, TerminateProcess,
    WaitForSingleObject, CREATE_NEW_CONSOLE, CREATE_SUSPENDED, CREATE_UNICODE_ENVIRONMENT,
    INFINITE, PROCESS_INFORMATION, STARTUPINFOW,
};

use srs_plugin::srs::Srs;
use srs_plugin::{config, Ctx, MergeMode, Plugin, Result, State, Stop, Update};
use winhook::dprintf;
use winhook::inject::{inject_dll, run_to_entry, Arch};
use winhook::log::OWN_CONSOLE;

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
            en = "Started first, in place of amdaemon as [amdaemon] has it. Empty: that one, or the game alone for games without amdaemon.",
            zh = "先启动的程序，填了就代替按 [amdaemon] 启动的 amdaemon。留空则启动那个；没有 amdaemon 的游戏只启动游戏本身。",
            ja = "最初に起動するもので、書けば [amdaemon] のとおりの amdaemon の代わりになります。空欄ならそれを、amdaemon のないゲームならゲームだけを起動します。",
        )]
        #[advanced]
        daemon: String = "",
        #[name(en = "Game", zh = "游戏", ja = "ゲーム")]
        #[doc(
            en = "The game itself, with its arguments. When it is closed, so is srs. Empty: the one that srs finds.",
            zh = "游戏本体，可以带参数。游戏关闭时 srs 也会退出。留空则启动 srs 找到的那个。",
            ja = "ゲーム本体で、引数も書けます。ゲームを閉じると srs も終了します。空欄なら srs が見つけたものを起動します。",
        )]
        game: String = "",
        #[name(en = "Wait before the game", zh = "游戏延迟启动", ja = "ゲーム起動までの待ち時間")]
        #[doc(
            en = "Milliseconds to wait after amdaemon is ready.",
            zh = "amdaemon 准备好之后再等待的毫秒数。",
            ja = "amdaemon の準備ができてから待つミリ秒数。",
        )]
        game_delay_ms: u32 = 2000,
        #[name(en = "Window for the game's output", zh = "游戏输出单独开窗口", ja = "ゲームの出力を別ウィンドウに")]
        #[doc(
            en = "Shows what the game writes in a console window of its own.",
            zh = "把游戏输出的文字显示在单独的控制台窗口里。",
            ja = "ゲームが出力する文字を専用のコンソールウィンドウに表示します。",
        )]
        game_new_console: bool = true,
        #[name(en = "DLLs for the game", zh = "注入游戏的 DLL", ja = "ゲームに読み込む DLL")]
        #[doc(
            en = "Also loaded into the game, such as mods. Plugins may add theirs. Only those of the kind of the game (x64 or x86) are loaded.",
            zh = "额外注入游戏本体的 DLL，比如各种 mod。插件也可以往里加。只会注入和游戏位数（x64 或 x86）一致的。",
            ja = "ゲーム本体に追加で読み込む DLL。mod など。プラグインも追加できます。ゲームと同じ種類（x64 か x86）のものだけが読み込まれます。",
        )]
        #[advanced]
        game_dlls: Vec<String> = [] as [&str; 0],
        #[name(en = "DLLs for amdaemon", zh = "注入 amdaemon 的 DLL", ja = "amdaemon に読み込む DLL")]
        #[advanced]
        daemon_dlls: Vec<String> = [] as [&str; 0],
    }
}

/// What to start.
#[derive(Clone, PartialEq)]
enum Plan {
    Single { command: String, hook: bool, role: Role },
    Pair { daemon: String, game: String, game_hook: bool, delay: Duration, new_console: bool },
}

/// What plugins say, see the states of `launch`.
struct Said {
    daemon: String,
    game: String,
    game_hook: bool,
}

impl Plan {
    fn new(command: String, settings: &Settings, said: Said) -> Option<Self> {
        if !command.is_empty() {
            return Some(Plan::Single { command, hook: true, role: Role::Game });
        }
        let daemon = match settings.daemon.trim() {
            "" => said.daemon.trim().to_string(),
            daemon => daemon.to_string(),
        };
        let game = match settings.game.trim() {
            "" => said.game.trim().to_string(),
            game => game.to_string(),
        };
        match (daemon.is_empty(), game.is_empty()) {
            (false, false) => Some(Plan::Pair {
                daemon,
                game,
                game_hook: said.game_hook,
                delay: Duration::from_millis(settings.game_delay_ms.into()),
                new_console: settings.game_new_console,
            }),
            (false, true) => Some(Plan::Single { command: daemon, hook: true, role: Role::Daemon }),
            (true, false) => {
                Some(Plan::Single { command: game, hook: said.game_hook, role: Role::Game })
            }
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
        let states = (
            svc.state("launch.process.started", MergeMode::Latest)?,
            svc.state("launch.process.exited", MergeMode::Latest)?,
        );
        let command = srs.command()?;
        // Not every game has amdaemon, so `launch` does not wait for it.
        let daemon = svc.hook("daemon")?;
        let (game, game_hook) =
            (svc.state("game", MergeMode::Highest)?, svc.state("game_hook", MergeMode::Highest)?);
        let job = Job::new()?;
        let added = [
            svc.state("daemon_dlls", MergeMode::Highest)?,
            svc.state("game_dlls", MergeMode::Highest)?,
        ];
        let mut processes = Processes {
            job: job.0 as usize,
            hooks: srs.hooks()?,
            dlls: srs.dlls()?,
            roles: [settings.daemon_dlls.clone(), settings.game_dlls.clone()],
            debug: srs.debug()?,
        };
        if srs.describing()? || srs.setting_up()? {
            return Ok(Self { _job: Some(job) });
        }
        let (ready_tx, ready) = mpsc::channel();
        srs.on_hook_ready(move || _ = ready_tx.send(()))?;
        ctx.spawn("processes", move |stop| {
            // The game should find everything in place.
            ctx.wait_for_changes(Duration::from_secs(30));
            if stop.is_set() {
                return;
            }
            // What plugins have added by now.
            for (role, state) in processes.roles.iter_mut().zip(added) {
                state.sources(|s| {
                    role.extend(String::from_utf8_lossy(s.data).lines().map(String::from));
                });
            }
            let said = Said {
                daemon: text(&daemon.run(&[]).1),
                game: game.value(|g| g.map(text).unwrap_or_default()),
                game_hook: game_hook.value(|on| on.is_none_or(|b| b.first() != Some(&0))),
            };
            let Some(plan) = Plan::new(command, &settings, said) else {
                dprintf!("Launch: nothing to start, set 'game' in [launch]\n");
                return;
            };
            let code = processes.run(&plan, &stop, &ready, &states);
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

/// What a process is to srs.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Role {
    Daemon = 0,
    Game = 1,
}

struct Processes {
    job: usize,
    /// One for each kind of process.
    hooks: Vec<String>,
    /// From the command line, for every process.
    dlls: Vec<String>,
    /// For the processes of each [`Role`].
    roles: [Vec<String>; 2],
    debug: bool,
}

impl Processes {
    /// The DLLs for a process of `arch`: the hook of that kind, then those from the command line
    /// and those for its role, of that kind.
    fn dlls(&self, arch: Arch, hook: bool, role: Role) -> std::result::Result<Vec<String>, String> {
        let mut dlls = Vec::new();
        if hook {
            let found = self.hooks.iter().find(|dll| Arch::of_dll(dll) == Some(arch));
            dlls.push(found.cloned().ok_or_else(|| format!("srs has no hook for {arch} games"))?);
        }
        for dll in self.dlls.iter().chain(&self.roles[role as usize]) {
            match Arch::of_dll(dll) {
                Some(kind) if kind != arch => {
                    dprintf!("Launch: not loading {dll}, which is {kind}, into a {arch} game\n")
                }
                _ => dlls.push(dll.clone()),
            }
        }
        Ok(dlls)
    }

    fn spawn(&self, command: &str, hook: bool, role: Role, new_console: bool) -> Option<Child> {
        let dlls = |arch| self.dlls(arch, hook, role);
        match Child::spawn(command, dlls, self.job as HANDLE, self.debug, new_console) {
            Ok(child) => Some(child),
            Err(e) => {
                dprintf!("Launch: {e}\n");
                // Shown even without -d: nothing starts, and srs ends.
                if !self.debug {
                    eprintln!("srs: cannot start {command}: {e}");
                }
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
        (started, exited): &(State, State),
    ) -> Option<u32> {
        let tell = |state: &State, role: &str, what: &str| {
            if state.has_subscribers() {
                state.set(format!("{role}\t{what}").as_bytes());
            }
        };
        match plan {
            Plan::Single { command, hook, role } => {
                let Some(child) = self.spawn(command, *hook, *role, false) else {
                    return Some(1);
                };
                tell(started, "single", command);
                let code = child.wait(stop)?;
                tell(exited, "single", &code.to_string());
                Some(code)
            }
            Plan::Pair { daemon, game, game_hook, delay, new_console } => {
                let Some(mut daemon_process) = self.spawn(daemon, true, Role::Daemon, false) else {
                    return Some(1);
                };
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
                let Some(game_process) = self.spawn(game, *game_hook, Role::Game, *new_console)
                else {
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

fn text(data: &[u8]) -> String {
    String::from_utf8_lossy(data).into_owned()
}

fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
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
                            winhook::log::log_str(s.trim_end_matches('\0'));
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
                            winhook::log::log_str(s.trim_end_matches('\0'));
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
            // Windows only gives programs of the console a console of their own, so the hook makes
            // one for others, which most games are.
            let environment = new_console.then(|| {
                let mut block: Vec<u16> = Vec::new();
                let vars = std::env::vars_os().chain([(OWN_CONSOLE.into(), "1".into())]);
                for (key, value) in vars {
                    let entry = format!("{}={}", key.to_string_lossy(), value.to_string_lossy());
                    block.extend(entry.encode_utf16().chain([0]));
                }
                block.push(0);
                block
            });
            let flags = CREATE_SUSPENDED
                | if new_console { CREATE_NEW_CONSOLE | CREATE_UNICODE_ENVIRONMENT } else { 0 };
            let ok = CreateProcessW(
                ptr::null(),
                cmdline_w.as_mut_ptr(),
                ptr::null(),
                ptr::null(),
                if new_console { 0 } else { 1 },
                flags,
                environment.as_ref().map_or(ptr::null(), |block| block.as_ptr().cast()),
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
