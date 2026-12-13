//! What srs says, from srs.exe and from the hook in each game process: on the console, which the
//! processes that srs starts share, and in one file, `SRS_LOG_FILE`, which srs.exe makes anew each
//! time and the others add to. Lines in the file say when and which process.
//!
//! - `SRS_LOG_STDERR=0`: not on the console.
//! - `SRS_LOG_COMMANDS=1`: also every command the game sends to a device.

use std::fs::File;
use std::io::Write;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

use windows_sys::Win32::System::SystemInformation::GetLocalTime;

/// The variable that names the file, for processes that srs starts.
pub const FILE_VAR: &str = "SRS_LOG_FILE";

static LOG_STDERR: AtomicBool = AtomicBool::new(true);
static LOG_COMMANDS: AtomicBool = AtomicBool::new(false);
static FILE: Mutex<Option<File>> = Mutex::new(None);
/// Whether the next text starts a line, which then gets a time and the process in the file.
static LINE_START: AtomicBool = AtomicBool::new(true);

fn flag(var: &str) -> Option<bool> {
    std::env::var(var).ok().map(|v| v != "0")
}

/// Reads the variables, and opens the file to add to, if there is one.
pub fn init_logging() {
    if let Some(on) = flag("SRS_LOG_STDERR") {
        LOG_STDERR.store(on, Ordering::Relaxed);
    }
    if let Some(on) = flag("SRS_LOG_COMMANDS") {
        LOG_COMMANDS.store(on, Ordering::Relaxed);
    }
    if let Some(path) = std::env::var_os(FILE_VAR) {
        let file = std::fs::OpenOptions::new().append(true).create(true).open(path);
        *FILE.lock().unwrap() = file.ok();
    }
}

/// For srs.exe: starts `path` anew, and has the processes it starts add to it.
pub fn start_file(path: &Path) -> std::io::Result<()> {
    File::create(path)?;
    std::env::set_var(FILE_VAR, path);
    init_logging();
    Ok(())
}

pub fn enable_stderr() {
    LOG_STDERR.store(true, Ordering::Relaxed);
}

/// Whether to log every command the game sends to a device.
pub fn log_commands() -> bool {
    LOG_COMMANDS.load(Ordering::Relaxed)
}

/// `[12:34:56.789 amdaemon] `
fn line_prefix() -> String {
    let now = unsafe {
        let mut now = std::mem::zeroed();
        GetLocalTime(&mut now);
        now
    };
    let exe = std::env::current_exe().ok();
    let name = exe.as_deref().and_then(Path::file_stem).unwrap_or_default().to_string_lossy();
    format!(
        "[{:02}:{:02}:{:02}.{:03} {name}] ",
        now.wHour, now.wMinute, now.wSecond, now.wMilliseconds
    )
}

pub fn log_str(msg: &str) {
    if LOG_STDERR.load(Ordering::Relaxed) {
        eprint!("{msg}");
    }
    let mut file = FILE.lock().unwrap();
    let Some(file) = file.as_mut() else { return };
    let mut text = String::with_capacity(msg.len() + 32);
    for line in msg.split_inclusive('\n') {
        if LINE_START.load(Ordering::Relaxed) {
            text.push_str(&line_prefix());
        }
        text.push_str(line);
        LINE_START.store(line.ends_with('\n'), Ordering::Relaxed);
    }
    // One write, so that lines of processes do not mix.
    let _ = file.write_all(text.as_bytes());
}

#[macro_export]
macro_rules! dprintf {
    ($($arg:tt)*) => {{
        let s = format!($($arg)*);
        $crate::log::log_str(&s);
    }};
}
