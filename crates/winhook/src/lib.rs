#![allow(non_snake_case, non_camel_case_types)]
// Functions that install hooks take an `HMODULE`: a loaded module, or null for all of them.
#![allow(clippy::not_unsafe_ptr_arg_deref)]

/// The name of the variable by which a process learns that its hook is only there for some
/// devices: their IDs, separated by commas. Such a process gets these of srs and nothing more.
pub const HOOK_DEVICES: &str = "SRS_HOOK_DEVICES";

pub mod ansi;
pub mod connect;
pub mod dll;
pub mod dns;
pub mod functions;
/// srs.exe is x64, and starts x64 and x86 processes.
#[cfg(target_pointer_width = "64")]
pub mod inject;
pub mod iobuf;
pub mod iohook;
pub mod log;
pub mod patch;
pub mod path;
pub mod pe;
pub mod procaddr;
pub mod process;
pub mod reg;
pub mod serial;
pub mod setupapi;
pub mod toml;
pub mod watch;

pub use iobuf::{hr_from_win32, hr_to_win32, ConstIoBuf, IoBuf};
pub use pe::{hook_table_apply, pe_patch, HookSymbol};
pub use process::{process_hijack_startup, ProcessEntryFn};
