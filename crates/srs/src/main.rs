#![allow(non_snake_case)]

use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc};

use bus::Bus;
use plugins::{Core, Host};
use winhook::dprintf;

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

/// Processes can only load code from a file, so the hook DLLs inside this exe, one for x64 games
/// and one for x86 games, are written to `%LOCALAPPDATA%\srs` first. Those of other builds are
/// cleaned up.
fn extract_hooks() -> Result<Vec<String>, String> {
    static HOOKS: [(&str, &[u8]); 2] = [
        ("x64", include_bytes!(env!("SRS_HOOK_X64"))),
        ("x86", include_bytes!(env!("SRS_HOOK_X86"))),
    ];

    let base = std::env::var_os("LOCALAPPDATA").map_or_else(std::env::temp_dir, PathBuf::from);
    let dir = base.join("srs");
    let mut paths = Vec::new();
    for (arch, hook) in HOOKS {
        let mut hasher = DefaultHasher::new();
        hook.hash(&mut hasher);
        let path = dir.join(format!("srs_hook-{arch}-{:016x}.dll", hasher.finish()));

        // Never trust a file that merely has the right name.
        if std::fs::read(&path).ok().as_deref() != Some(hook) {
            // Renamed into place, as another srs.exe may be doing the same right now.
            let temp = dir.join(format!("srs_hook-{arch}-{}.tmp", std::process::id()));
            std::fs::create_dir_all(&dir)
                .and_then(|_| std::fs::write(&temp, hook))
                .and_then(|_| std::fs::rename(&temp, &path))
                .or_else(|e| match std::fs::read(&path) {
                    Ok(bytes) if bytes == hook => Ok(()),
                    _ => Err(format!("cannot write {}: {e}", path.display())),
                })?;
        }
        paths.push(path);
    }
    for entry in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with("srs_hook-") && name.ends_with(".dll") && !paths.contains(&entry.path())
        {
            // Fails if a game is still using it.
            let _ = std::fs::remove_file(entry.path());
        }
    }
    Ok(paths.iter().map(|p| p.to_string_lossy().into_owned()).collect())
}

#[cfg(target_arch = "x86_64")]
const TARGET: &str = "x86_64-pc-windows-msvc";
#[cfg(target_arch = "x86")]
const TARGET: &str = "i686-pc-windows-msvc";

/// Removes stale `.old` / `.tmp` leftovers from an earlier self-update.
fn cleanup_old_exe() {
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let (Some(dir), Some(name)) = (exe.parent(), exe.file_name().and_then(|n| n.to_str())) else {
        return;
    };
    let old = format!("{name}.old");
    let old_prefix = format!("{name}.old.");
    let tmp = format!("{name}.tmp");
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        if !entry.file_type().is_ok_and(|t| t.is_file()) {
            continue;
        }
        let file = entry.file_name();
        let file = file.to_string_lossy();
        if file.eq_ignore_ascii_case(&old)
            || file.eq_ignore_ascii_case(&tmp)
            || file.get(..old_prefix.len()).is_some_and(|p| p.eq_ignore_ascii_case(&old_prefix))
        {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

fn usage() {
    eprintln!("Usage: srs [-d] [--setup] [-k <dll>]... [<target.exe> [args...]]");
    eprintln!("       srs --describe | --version | --self-check | --check-plugin <dll>");
    eprintln!("Starts a game with srs. Settings come from srs.toml in the current directory,");
    eprintln!("plugins from the srs_plugins folder next to srs.exe.");
    eprintln!("Without a target, [launch] in srs.toml specifies daemon and/or game.");
    eprintln!("  -d           Print debug output");
    eprintln!("  -k <dll>     Also load this DLL before the game starts");
    eprintln!("  --setup      Start no game, and open the page to set srs up in the browser");
    eprintln!("  -V, --version");
    eprintln!("               Print version and exit");
    eprintln!("  --describe   Start nothing, and print what plugins say: each value on the bus,");
    eprintln!("               and which plugin said it. The first value of a state is the one");
    eprintln!("               that counts, unless it is a list.");
    eprintln!("  --self-check Print build metadata JSON and exit");
    eprintln!("  --check-plugin <dll>");
    eprintln!(
        "               Print the name and version the plugin DLL registers as JSON, without"
    );
    eprintln!("               starting it, and exit");
}

/// What the command line asks for.
struct Args {
    debug: bool,
    describe: bool,
    setup: bool,
    dlls: Vec<String>,
    /// What to start instead of what the config says.
    command: String,
}

fn parse_args() -> Args {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (mut debug, mut describe, mut setup) = (false, false, false);
    let (mut dlls, mut idx) = (Vec::new(), 0);
    while idx < args.len() {
        match args[idx].as_str() {
            "-d" => debug = true,
            "--describe" => describe = true,
            "--setup" => setup = true,
            "-k" => {
                let Some(dll) = args.get(idx + 1) else {
                    eprintln!("srs: -k requires a DLL path");
                    usage();
                    std::process::exit(1);
                };
                dlls.push(dll.clone());
                idx += 1;
            }
            "-h" | "--help" => {
                usage();
                std::process::exit(0);
            }
            "-V" | "--version" => {
                let sha = env!("SRS_GIT_SHA");
                match sha.get(..7) {
                    Some(short) => println!("srs {} ({short})", env!("CARGO_PKG_VERSION")),
                    None => println!("srs {}", env!("CARGO_PKG_VERSION")),
                }
                std::process::exit(0);
            }
            "--self-check" => {
                println!(
                    "{{\"app\":\"srs\",\"version\":\"{}\",\"commit\":\"{}\",\"target\":\"{}\"}}",
                    env!("CARGO_PKG_VERSION").escape_default(),
                    env!("SRS_GIT_SHA").escape_default(),
                    TARGET.escape_default(),
                );
                std::process::exit(0);
            }
            plugins::CHECK_PLUGIN_ARG => {
                let Some(dll) = args.get(idx + 1) else {
                    eprintln!("srs: {} requires a DLL path", plugins::CHECK_PLUGIN_ARG);
                    std::process::exit(1);
                };
                match plugins::describe_plugin(std::path::Path::new(dll)) {
                    Ok(json) => println!("{json}"),
                    Err(e) => fail(e),
                }
                std::process::exit(0);
            }
            _ => break,
        }
        idx += 1;
    }
    let command = args[idx..].iter().map(|a| quote_arg(a)).collect::<Vec<_>>().join(" ");
    Args { debug, describe, setup, dlls, command }
}

fn fail(e: impl std::fmt::Display) -> ! {
    winhook::log::flush();
    eprintln!("srs: {e}");
    std::process::exit(1);
}

#[cfg(windows)]
struct Timing;

#[cfg(windows)]
impl Timing {
    /// Also keeps Windows from treating srs as a background process that may run slowly and
    /// wake late: its console is usually hidden behind the game, which waits for it.
    fn new() -> Self {
        use windows_sys::Win32::System::Threading::{
            GetCurrentProcess, ProcessPowerThrottling, SetProcessInformation,
            PROCESS_POWER_THROTTLING_CURRENT_VERSION, PROCESS_POWER_THROTTLING_EXECUTION_SPEED,
            PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION, PROCESS_POWER_THROTTLING_STATE,
        };
        #[link(name = "winmm")]
        extern "system" {
            fn timeBeginPeriod(period: u32) -> u32;
        }
        let never_throttled = PROCESS_POWER_THROTTLING_STATE {
            Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
            ControlMask: PROCESS_POWER_THROTTLING_EXECUTION_SPEED
                | PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION,
            StateMask: 0,
        };
        unsafe {
            SetProcessInformation(
                GetCurrentProcess(),
                ProcessPowerThrottling,
                (&never_throttled as *const PROCESS_POWER_THROTTLING_STATE).cast(),
                size_of::<PROCESS_POWER_THROTTLING_STATE>() as u32,
            );
            timeBeginPeriod(1);
        }
        Self
    }
}

#[cfg(windows)]
impl Drop for Timing {
    fn drop(&mut self) {
        #[link(name = "winmm")]
        extern "system" {
            fn timeEndPeriod(period: u32) -> u32;
        }
        unsafe { timeEndPeriod(1) };
    }
}

fn main() {
    let args = parse_args();
    let config = std::env::var_os("SRS_CONFIG").map_or_else(|| "srs.toml".into(), PathBuf::from);
    // Next to the config, made anew each time; the processes srs starts add to it.
    let log = config.with_file_name("srs.log");
    if args.describe {
        // What the game said last time stays, and only what is asked for is printed.
        winhook::log::init_logging();
        winhook::log::disable_stderr();
    } else if let Err(e) = winhook::log::start_file(&log) {
        winhook::log::init_logging();
        eprintln!("srs: cannot write {}: {e}", log.display());
    }
    if args.debug {
        winhook::log::enable_stderr();
    }
    // Devices are not to wait for the console or the file.
    winhook::log::write_in_background();
    if !args.describe {
        cleanup_old_exe();
    }

    // Which srs this is comes first: it is what is asked first about any log.
    match env!("SRS_GIT_SHA").get(..7) {
        Some(commit) => {
            dprintf!("--- Begin srs startup: srs {} ({commit}) ---\n", env!("CARGO_PKG_VERSION"))
        }
        None => dprintf!("--- Begin srs startup: srs {} ---\n", env!("CARGO_PKG_VERSION")),
    }
    let bus: &'static Bus = Box::leak(Box::default());
    let (exit_tx, exit) = mpsc::channel::<u32>();
    let host = Host::new(
        bus,
        Core {
            config,
            plugins: std::env::current_exe()
                .ok()
                .as_deref()
                .and_then(Path::parent)
                .map(|dir| dir.join(plugins::core::PLUGINS))
                .unwrap_or_default(),
            version: env!("CARGO_PKG_VERSION").into(),
            commit: env!("SRS_GIT_SHA").into(),
            command: args.command,
            hooks: extract_hooks().unwrap_or_else(|e| fail(e)),
            dlls: args.dlls,
            debug: args.debug,
            describe: args.describe,
            setup: args.setup,
            exit: Some(Arc::new(move |code| _ = exit_tx.send(code))),
        },
    );

    if args.describe {
        host.start();
        // What plugins say when the game connects belongs to it, too.
        host.handshake();
        print!("{}", bus.describe());
        host.stop();
        winhook::log::flush();
        return;
    }

    // Hooks connect here, also those of processes that plugins start, so it comes first.
    #[cfg(windows)]
    let _timing = Timing::new();
    let handshake = bus::ipc::Handshake {
        hello: Arc::new(move || host.handshake()),
        // Hooks get the settings of `srs`, which are for them, and what plugins say of the cabinet.
        config: Arc::new(move || host.hook_settings().to_bytes()),
        used_keys: Arc::new(move |_| host.hook_ready()),
        written: Arc::new(move |path| host.file_written(&path)),
    };
    let server = bus::ipc::Server::start(bus, handshake).unwrap_or_else(|e| {
        fail(format!("cannot start IPC server: {e}"));
    });
    std::env::set_var("SRS_IPC", server.pipe_name());

    host.start();
    dprintf!("---  End  srs startup (game={}) ---\n", host.game_id());
    if args.setup {
        if bus.service("webui").is_none() {
            let log = log.display();
            fail(format!(
                "cannot show the page to set srs up. If srs is running already, its page is there; else [http] or [webui] may be off. See {log}"
            ));
        }
        eprintln!("srs: set srs up in the browser, and close this window when done");
    }

    // Until a plugin, usually `launch`, says that it is over.
    let code = exit.recv().unwrap_or(0);
    drop(server);
    host.stop();
    #[cfg(windows)]
    drop(_timing);
    winhook::log::flush();
    std::process::exit(code as i32);
}
