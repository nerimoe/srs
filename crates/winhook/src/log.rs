use std::ffi::CString;
use std::sync::atomic::{AtomicBool, Ordering};
use windows_sys::Win32::System::Diagnostics::Debug::OutputDebugStringA;

static LOG_STDERR: AtomicBool = AtomicBool::new(false);
static LOG_COMMANDS: AtomicBool = AtomicBool::new(false);

pub fn init_logging() {
    if std::env::var_os("SRS_LOG_STDERR").is_some() {
        LOG_STDERR.store(true, Ordering::Relaxed);
    }
    if std::env::var_os("SRS_LOG_COMMANDS").is_some() {
        LOG_COMMANDS.store(true, Ordering::Relaxed);
    }
}

pub fn enable_stderr() {
    LOG_STDERR.store(true, Ordering::Relaxed);
}

/// Whether to log every command the game sends to a device.
pub fn log_commands() -> bool {
    LOG_COMMANDS.load(Ordering::Relaxed)
}

pub fn log_str(msg: &str) {
    if LOG_STDERR.load(Ordering::Relaxed) {
        eprint!("{msg}");
    }
    if let Ok(cstr) = CString::new(msg.replace('\0', "")) {
        unsafe {
            OutputDebugStringA(cstr.as_ptr() as *const u8);
        }
    }
}

#[macro_export]
macro_rules! dprintf {
    ($($arg:tt)*) => {{
        let s = format!($($arg)*);
        $crate::log::log_str(&s);
    }};
}
