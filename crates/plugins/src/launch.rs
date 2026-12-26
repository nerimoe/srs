//! Built-in `launch` plugin: starts the game, with the hook of srs in it, and ends srs when the game
//! ends. Without it, srs only serves whatever is started some other way.
//!
//! What it starts comes from `srs.exe <command>`, or else from `[launch]`: the game, or without one
//! that of the state `game`, after the daemon, or without one what the hook `daemon` says, such as
//! amdaemon as the plugin `amdaemon` has it. Notification states of `launch`:
//! - `launch.process.started`: `"<role>\t<process ID>\t<command line>"`
//! - `launch.process.exited`: `"<role>\t<exit code>"`
//!
//! where the role is `daemon`, `game` or `single`. Its state `programs` says what it starts, once
//! it knows, a line each, `"<role>\t<command line>"`: whoever has to do with the programs that
//! run goes by this, whether `[launch]` names them or plugins found them. It is said as well when
//! srs is only being set up (`srs.exe --setup`), and nothing is started then. States of `launch`,
//! which plugins set and `launch` reads when it starts the processes:
//! - `game`: the game, with its arguments, for when `[launch]` names none, as `auto` finds it.
//! - `game_devices`: the devices that the game opens itself, one ID per line, for a game that
//!   leaves all else to amdaemon: it gets these of srs and nothing more. Not set: all of srs.
//! - `game_args`: more to start the game with, after what `game` says, for when `[launch]` names
//!   no game.
//! - `game_dlls`, `daemon_dlls`: more DLLs to load into the game or the daemon, one path per line,
//!   as `[launch]` has them too. Only those of the kind of the process are loaded.
//!
//! Its hook `daemon` runs when it is about to start the processes: a plugin that knows what to
//! start before the game sets it, as a command line. With `srs.exe --describe` it starts nothing.

use std::ffi::c_void;
use std::ptr;
use std::sync::{mpsc, Arc};
use std::thread::JoinHandle;
use std::time::Duration;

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
    CreateEventW, CreateProcessW, GetCurrentProcess, GetExitCodeProcess,
    QueryFullProcessImageNameW, ResetEvent, ResumeThread, SetEvent, TerminateProcess,
    WaitForMultipleObjects, WaitForSingleObject, CREATE_NEW_CONSOLE, CREATE_SUSPENDED,
    CREATE_UNICODE_ENVIRONMENT, INFINITE, PROCESS_INFORMATION, STARTUPINFOW,
};

use srs_plugin::srs::Srs;
use srs_plugin::{config, Ctx, MergeMode, Plugin, Result, State, Update};
use winhook::dprintf;
use winhook::inject::{fill_image, inject_dll, run_to_entry, Arch};
use winhook::log::OWN_CONSOLE;

config! {
    #[name(en = "Start the game", zh = "启动游戏", ja = "ゲームの起動")]
    #[doc(
        en = "Starts the game when srs starts. A program given on the command line takes precedence.
              When turned off, srs starts nothing and the game has to be started manually.",
        zh = "srs 启动时自动启动游戏。命令行中指定了程序时以命令行为准。
              关闭时 srs 不启动任何程序，需手动启动游戏。",
        ja = "srs の起動時にゲームを起動します。コマンドラインでプログラムを指定した場合はそちらが優先されます。
              オフにすると srs は何も起動しません。ゲームは手動で起動します。",
    )]
    pub struct Settings {
        #[name(en = "amdaemon", zh = "amdaemon", ja = "amdaemon")]
        #[doc(
            en = "The program started before the game. Empty: the amdaemon found by [amdaemon], or only the game if it has no amdaemon.",
            zh = "在游戏之前启动的程序。留空则启动 [amdaemon] 找到的 amdaemon；游戏没有 amdaemon 时只启动游戏。",
            ja = "ゲームより先に起動するプログラム。空欄なら [amdaemon] が見つけた amdaemon を起動し、amdaemon のないゲームではゲームのみを起動します。",
        )]
        #[advanced]
        daemon: String = "",
        #[name(en = "Game", zh = "游戏", ja = "ゲーム")]
        #[doc(
            en = "The game executable, optionally with arguments. Empty: the game srs finds. srs exits when the game exits.",
            zh = "游戏程序，可带参数。留空则启动 srs 找到的游戏。游戏退出时 srs 随之退出。",
            ja = "ゲームの実行ファイル。引数も指定できます。空欄なら srs が見つけたゲームを起動します。ゲームが終了すると srs も終了します。",
        )]
        game: String = "",
        #[name(en = "Wait before the game", zh = "游戏延迟启动", ja = "ゲーム起動までの待ち時間")]
        #[doc(
            en = "Milliseconds to wait after amdaemon is ready.",
            zh = "amdaemon 就绪后再等待的毫秒数。",
            ja = "amdaemon の準備完了後に待機するミリ秒数。",
        )]
        game_delay_ms: u32 = 2000,
        #[name(en = "Window for the game's output", zh = "游戏输出单独开窗口", ja = "ゲームの出力を別ウィンドウに")]
        #[doc(
            en = "Shows the game's output in a separate console window.",
            zh = "在单独的控制台窗口中显示游戏的输出。",
            ja = "ゲームの出力を別のコンソールウィンドウに表示します。",
        )]
        game_new_console: bool = true,
        #[name(en = "Game process without srs", zh = "游戏本体不带 srs", ja = "ゲーム本体に srs を入れない")]
        #[doc(
            en = "Keeps srs out of the process of the game itself; amdaemon is not affected. The devices that the game opens itself are then the real ones, and a game whose process opens every device, such as CHUNITHM, does not run.
                  When turned off, the game decides what its process gets of srs: only its light boards for maimai and ONGEKI, everything for CHUNITHM.",
            zh = "srs 不进入游戏本体的进程，amdaemon 不受影响。此时游戏本体自己打开的设备访问的是真实硬件；所有设备都由游戏本体打开的游戏（例如中二节奏）无法运行。
                  关闭时，游戏本体得到 srs 的哪些部分由游戏决定：舞萌和音击只有灯板，中二节奏是全部。",
            ja = "ゲーム本体のプロセスに srs を入れません。amdaemon には影響しません。このときゲーム本体が自分で開くデバイスは実機になり、すべてのデバイスをゲーム本体が開くゲーム（CHUNITHM など）は動きません。
                  オフのときは、ゲーム本体が srs のどの部分を受け取るかをゲームが決めます。maimai とオンゲキは LED ボードのみ、CHUNITHM はすべてです。",
        )]
        game_without_srs: bool = false,
        #[name(en = "DLLs for the game", zh = "注入游戏的 DLL", ja = "ゲームに読み込む DLL")]
        #[doc(
            en = "Additional DLLs injected into the game, such as mods. Plugins can add more. Only DLLs matching the game's architecture (x64 or x86) are injected.",
            zh = "额外注入游戏程序的 DLL，例如 mod。插件也可以添加。只注入与游戏位数（x64 或 x86）一致的 DLL。",
            ja = "ゲームに追加で読み込む DLL（mod など）。プラグインも追加できます。ゲームと同じアーキテクチャ（x64 または x86）の DLL のみ読み込まれます。",
        )]
        #[advanced]
        game_dlls: Vec<String> = [] as [&str; 0],
        #[name(en = "DLLs for amdaemon", zh = "注入 amdaemon 的 DLL", ja = "amdaemon に読み込む DLL")]
        #[advanced]
        daemon_dlls: Vec<String> = [] as [&str; 0],
    }
}

/// Something to wait for, which whoever knows of it sets: an event of Windows, so that it can be
/// waited for together with a process.
struct Signal(HANDLE);

// A handle of an event may be used from any thread.
unsafe impl Send for Signal {}
unsafe impl Sync for Signal {}

impl Signal {
    /// Not set, and set until it is reset.
    fn new() -> Self {
        Self(unsafe { CreateEventW(ptr::null(), 1, 0, ptr::null()) })
    }

    fn set(&self) {
        unsafe { SetEvent(self.0) };
    }

    fn reset(&self) {
        unsafe { ResetEvent(self.0) };
    }
}

impl Drop for Signal {
    fn drop(&mut self) {
        unsafe { CloseHandle(self.0) };
    }
}

/// Waits until one of `handles` is set, or a process among them has ended, for up to `timeout`:
/// which one it is, the first of them if several are. `None` if none is in that time.
fn wait_any(handles: &[HANDLE], timeout: Duration) -> Option<usize> {
    let millis = u32::try_from(timeout.as_millis()).unwrap_or(INFINITE);
    let which =
        unsafe { WaitForMultipleObjects(handles.len() as u32, handles.as_ptr(), 0, millis) };
    let index = which.wrapping_sub(WAIT_OBJECT_0) as usize;
    (index < handles.len()).then_some(index)
}

/// What to start.
#[derive(Clone, PartialEq)]
enum Plan {
    Single { command: String, hook: Hooked, role: Role },
    Pair { daemon: String, game: String, game_hook: Hooked, delay: Duration, new_console: bool },
}

/// What of srs a process gets.
#[derive(Clone, PartialEq)]
enum Hooked {
    All,
    /// Only these devices, see `game_devices`. None of them: nothing.
    Devices(Vec<String>),
}

/// What plugins say, see the states of `launch`.
struct Said {
    daemon: String,
    game: String,
    game_args: String,
    game_hook: Hooked,
}

impl Plan {
    /// What it starts, for the state `programs`.
    fn programs(&self) -> String {
        match self {
            Plan::Single { command, .. } => format!("single\t{command}\n"),
            Plan::Pair { daemon, game, .. } => format!("daemon\t{daemon}\ngame\t{game}\n"),
        }
    }

    fn new(command: String, settings: &Settings, said: Said) -> Option<Self> {
        if !command.is_empty() {
            return Some(Plan::Single { command, hook: Hooked::All, role: Role::Game });
        }
        let game_hook = match settings.game_without_srs {
            true => Hooked::Devices(Vec::new()),
            false => said.game_hook,
        };
        let daemon = match settings.daemon.trim() {
            "" => said.daemon.trim().to_string(),
            daemon => daemon.to_string(),
        };
        let game = match settings.game.trim() {
            // What plugins add is for the game that was found, and no game by itself.
            "" => match said.game.trim() {
                "" => String::new(),
                found => format!("{found} {}", said.game_args.trim()).trim().to_string(),
            },
            game => game.to_string(),
        };
        match (daemon.is_empty(), game.is_empty()) {
            (false, false) => Some(Plan::Pair {
                daemon,
                game,
                game_hook,
                delay: Duration::from_millis(settings.game_delay_ms.into()),
                new_console: settings.game_new_console,
            }),
            (false, true) => {
                Some(Plan::Single { command: daemon, hook: Hooked::All, role: Role::Daemon })
            }
            (true, false) => {
                Some(Plan::Single { command: game, hook: game_hook, role: Role::Game })
            }
            (true, true) => None,
        }
    }
}

pub struct Launch {
    /// Ends every process when the plugin stops, or when srs does in whichever way.
    _job: Option<Job>,
    /// What it starts, said for as long as the plugin runs.
    _programs: State,
}

impl Plugin for Launch {
    const NAME: &'static str = "launch";
    const CATEGORY: srs_plugin::Category = srs_sega::category::GAME;
    const PROVIDES: &'static [&'static str] = &["launch"];
    type Config = Settings;
    type Uses = Srs;

    fn start(ctx: Ctx, settings: Settings, srs: Srs) -> Result<Self> {
        let svc = ctx.provide("launch")?;
        let states = (
            svc.state("launch.process.started", MergeMode::Latest)?,
            svc.state("launch.process.exited", MergeMode::Latest)?,
        );
        let programs = svc.state("programs", MergeMode::Latest)?;
        // Nothing, until it knows: it says so from the start, not only once its thread gets to it.
        programs.set(&[]);
        let command = srs.command()?;
        // Not every game has amdaemon, so `launch` does not wait for it.
        let daemon = svc.hook("daemon")?;
        let game = svc.state("game", MergeMode::Highest)?;
        let game_args = svc.state("game_args", MergeMode::Highest)?;
        let game_devices = svc.state("game_devices", MergeMode::Highest)?;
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
        if srs.describing()? {
            return Ok(Self { _job: Some(job), _programs: programs });
        }
        let setting_up = srs.setting_up()?;
        // What the thread below waits for, next to the processes themselves: nothing is asked
        // again and again.
        let (ready, stopping) = (Arc::new(Signal::new()), Arc::new(Signal::new()));
        let told = ready.clone();
        srs.on_hook_ready(move || told.set())?;
        let told = stopping.clone();
        ctx.on_stop(move || told.set());
        let says = programs.clone();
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
                game_args: game_args.value(|g| g.map(text).unwrap_or_default()),
                game_hook: game_devices.value(|ids| match ids {
                    None => Hooked::All,
                    Some(ids) => Hooked::Devices(text(ids).lines().map(String::from).collect()),
                }),
            };
            let plan = Plan::new(command, &settings, said);
            says.set(plan.as_ref().map(Plan::programs).unwrap_or_default().as_bytes());
            if setting_up {
                return;
            }
            let Some(plan) = plan else {
                dprintf!("Launch: nothing to start, set 'game' in [launch]\n");
                return;
            };
            let code = processes.run(&plan, &stopping, &ready, &states);
            if let Some(code) = code {
                let _ = srs.exit(code);
            }
        })?;
        Ok(Self { _job: Some(job), _programs: programs })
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
    fn dlls(
        &self,
        arch: Arch,
        hook: &Hooked,
        role: Role,
    ) -> std::result::Result<Vec<String>, String> {
        let mut dlls = Vec::new();
        if *hook != Hooked::Devices(Vec::new()) {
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

    fn spawn(&self, command: &str, hook: &Hooked, role: Role, new_console: bool) -> Option<Child> {
        let dlls = |arch| self.dlls(arch, hook, role);
        // The hook learns from its process what it is there for.
        let mut vars: Vec<(String, String)> = Vec::new();
        if new_console {
            vars.push((OWN_CONSOLE.into(), "1".into()));
        }
        if let Hooked::Devices(ids) = hook {
            vars.push((winhook::HOOK_DEVICES.into(), ids.join(",")));
        }
        match Child::spawn(command, dlls, self.job as HANDLE, self.debug, new_console, &vars) {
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
        stopping: &Signal,
        ready: &Signal,
        (started, exited): &(State, State),
    ) -> Option<u32> {
        let tell = |state: &State, role: &str, what: &str| {
            if state.has_subscribers() {
                state.set(format!("{role}\t{what}").as_bytes());
            }
        };
        match plan {
            Plan::Single { command, hook, role } => {
                let Some(child) = self.spawn(command, hook, *role, false) else {
                    return Some(1);
                };
                tell(started, "single", &format!("{}\t{command}", child.pid));
                let code = child.wait(stopping)?;
                tell(exited, "single", &code.to_string());
                Some(code)
            }
            Plan::Pair { daemon, game, game_hook, delay, new_console } => {
                ready.reset();
                let Some(mut daemon_process) =
                    self.spawn(daemon, &Hooked::All, Role::Daemon, false)
                else {
                    return Some(1);
                };
                tell(started, "daemon", &format!("{}\t{daemon}", daemon_process.pid));
                // Let the daemon connect and finish starting the hook before the game comes, and
                // then as long as the settings say. Not if it has ended by then.
                let (daemon_ended, stop) = (daemon_process.hproc, stopping.0);
                let mut waited = wait_any(&[stop, daemon_ended, ready.0], Duration::from_secs(10));
                if waited == Some(2) {
                    waited = wait_any(&[stop, daemon_ended], *delay);
                }
                if waited == Some(0) {
                    return None;
                }
                let Some(game_process) = self.spawn(game, game_hook, Role::Game, *new_console)
                else {
                    daemon_process.terminate();
                    return Some(1);
                };
                tell(started, "game", &format!("{}\t{game}", game_process.pid));
                let code = game_process.wait(stopping)?;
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

/// What the program of a process unpacks to, if its file is packed: a whole program, as a file
/// of it would be, see [`crate::unpack`]. None for a program that is not packed.
fn unpacked(hproc: HANDLE) -> Option<std::result::Result<Vec<u8>, String>> {
    let mut name = [0u16; 1024];
    let mut len = name.len() as u32;
    if unsafe { QueryFullProcessImageNameW(hproc, 0, name.as_mut_ptr(), &mut len) } == 0 {
        return None;
    }
    let path = String::from_utf16_lossy(&name[..len as usize]);
    let name = path.rsplit('\\').next().unwrap_or_default();
    let started = std::time::Instant::now();
    match crate::unpack::program(std::fs::read(&path).ok()?) {
        Ok((_, false)) => None,
        Ok((image, true)) => {
            let took = started.elapsed().as_millis();
            dprintf!("Launch: {name} is packed, and runs as what it unpacks to ({took} ms)\n");
            Some(Ok(image))
        }
        Err(e) => Some(Err(format!("{name} is packed, and cannot be unpacked: {e}"))),
    }
}

struct Child {
    /// The ID of the process, for whoever wants to find it or its windows.
    pid: u32,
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
        vars: &[(String, String)],
    ) -> std::result::Result<Self, String> {
        let mut cmdline_w = to_wide(cmdline);
        unsafe {
            let mut si: STARTUPINFOW = std::mem::zeroed();
            si.cb = std::mem::size_of::<STARTUPINFOW>() as u32;
            let mut pi: PROCESS_INFORMATION = std::mem::zeroed();

            // Always create suspended so job assignment and DLL injection finish before OEP runs.
            // Windows only gives programs of the console a console of their own, so the hook makes
            // one for others, which most games are.
            let environment = (!vars.is_empty()).then(|| {
                let mut block: Vec<u16> = Vec::new();
                let more = vars.iter().map(|(key, value)| (key.into(), value.into()));
                for (key, value) in std::env::vars_os().chain(more) {
                    let entry = format!("{}={}", key.to_string_lossy(), value.to_string_lossy());
                    block.extend(entry.encode_utf16().chain([0]));
                }
                block.push(0);
                block
            });
            let flags = CREATE_SUSPENDED
                | if new_console { CREATE_NEW_CONSOLE } else { 0 }
                | if environment.is_some() { CREATE_UNICODE_ENVIRONMENT } else { 0 };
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

            // A program that is packed runs as what it unpacks to, from its first instruction.
            if let Some(image) = unpacked(pi.hProcess) {
                let filled = image.and_then(|image| fill_image(pi.hProcess, pi.hThread, &image));
                if let Err(e) = filled {
                    return cleanup(format!("cannot start {cmdline}: {e}"));
                }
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
            Ok(Self { pid: pi.dwProcessId, hproc: pi.hProcess, hthread: pi.hThread, debug_thread })
        }
    }

    /// The exit code, or `None` if the plugin has to stop first.
    fn wait(mut self, stopping: &Signal) -> Option<u32> {
        if wait_any(&[stopping.0, self.hproc], Duration::MAX) != Some(1) {
            return None;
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_plan_says_what_it_starts_a_line_for_each_program() {
        let (hook, role) = (Hooked::All, Role::Game);
        let single = Plan::Single { command: "game.exe -x".into(), hook, role };
        assert_eq!(single.programs(), "single\tgame.exe -x\n");
        let pair = Plan::Pair {
            daemon: "\"C:\\a b\\amdaemon.exe\" -c one.json".into(),
            game: "game.exe".into(),
            game_hook: Hooked::Devices(Vec::new()),
            delay: Duration::ZERO,
            new_console: false,
        };
        assert_eq!(
            pair.programs(),
            "daemon\t\"C:\\a b\\amdaemon.exe\" -c one.json\ngame\tgame.exe\n"
        );
    }
}
