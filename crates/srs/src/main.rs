#![allow(non_snake_case)]

use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};

use bus::Bus;
use plugins::{Host, Kernel};
use winhook::dprintf;
use winhook::toml::TomlDoc;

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

/// Reports settings of `[srs.*]` that do nothing, most likely because they are misspelled. Those of
/// plugins have been checked before.
fn warn_unused(doc: &TomlDoc) {
    for key in doc.unused_keys().into_iter().filter(|key| key.starts_with("srs.")) {
        dprintf!("Config: WARNING: nothing uses '{key}'\n");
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

/// What the command line asks for.
struct Args {
    debug: bool,
    dlls: Vec<String>,
    /// What to start instead of what the config says.
    command: String,
}

fn parse_args() -> Args {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (mut debug, mut dlls, mut idx) = (false, Vec::new(), 0);
    while idx < args.len() {
        match args[idx].as_str() {
            "-d" => debug = true,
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
            _ => break,
        }
        idx += 1;
    }
    let command = args[idx..].iter().map(|a| quote_arg(a)).collect::<Vec<_>>().join(" ");
    Args { debug, dlls, command }
}

fn fail(e: impl std::fmt::Display) -> ! {
    eprintln!("srs: {e}");
    std::process::exit(1);
}

fn main() {
    let args = parse_args();
    winhook::log::init_logging();
    if args.debug {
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
    let (exit_tx, exit) = mpsc::channel::<u32>();
    let host = Host::new(
        bus,
        Kernel {
            config: std::env::var_os("SRS_CONFIG").map_or_else(|| "srs.toml".into(), PathBuf::from),
            command: args.command,
            hook: extract_hook().unwrap_or_else(|e| fail(e)),
            dlls: args.dlls,
            debug: args.debug,
            exit: Some(Arc::new(move |code| _ = exit_tx.send(code))),
        },
    );

    // Hooks connect here, also those of processes that plugins start, so it comes first.
    let warned = AtomicBool::new(false);
    let on_used_keys = Arc::new(move |keys: Vec<String>| {
        let doc = host.doc();
        for key in keys {
            doc.mark_used(&format!("srs.{key}"));
        }
        if !warned.swap(true, Ordering::AcqRel) {
            warn_unused(&doc);
        }
        plugins::kernel::hook_ready(bus);
    });
    // Hooks get `[srs.*]`, which is for them.
    let config = Arc::new(move || host.doc().table("srs").to_bytes());
    let server = bus::ipc::Server::start(bus, config, Some(on_used_keys)).unwrap_or_else(|e| {
        fail(format!("cannot start IPC server: {e}"));
    });
    std::env::set_var("SRS_IPC", server.pipe_name());

    host.start();
    dprintf!("---  End  srs startup (game={}) ---\n", host.game_id());

    // Until a plugin, usually `launch`, says that it is over.
    let code = exit.recv().unwrap_or(0);
    drop(server);
    host.stop();
    std::process::exit(code as i32);
}
