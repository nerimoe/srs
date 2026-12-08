//! The C interface between host and plugins. Keep in sync with `include/srs_plugin.h`.
//!
//! [`Api`] only ever grows at the end, so plugins keep working with newer hosts.

use std::ffi::{c_char, c_void};

pub type HResult = i32;

pub const ABI_VERSION: u32 = 1;

pub const S_OK: HResult = 0;
pub const S_FALSE: HResult = 1;
pub const E_FAIL: HResult = 0x8000_4005_u32 as i32;
pub const E_NOTIMPL: HResult = 0x8000_4001_u32 as i32;

/// Everything the host hands out (host, interface, export, state, event, device) starts like
/// this. They stay valid for the life of the process and may be used from any thread.
#[repr(C)]
pub struct Handle {
    pub api: *const Api,
}

#[repr(C)]
pub struct CCommand {
    pub struct_size: u32,
    pub unit: u32,
    pub data: *const u8,
    pub len: usize,
    pub out: *mut u8,
    pub out_cap: usize,
    pub out_len: usize,
    pub status: u32,
    pub reply: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct CRawDevice {
    pub struct_size: u32,
    pub ctx: *mut c_void,
    pub on_open: Option<unsafe extern "C" fn(*mut c_void) -> HResult>,
    pub on_close: Option<unsafe extern "C" fn(*mut c_void)>,
    pub on_write: Option<unsafe extern "C" fn(*mut c_void, *const u8, usize) -> HResult>,
    pub on_read: Option<unsafe extern "C" fn(*mut c_void, *mut u8, usize, *mut usize) -> HResult>,
    pub on_ioctl: Option<
        unsafe extern "C" fn(
            *mut c_void,
            u32,
            *const u8,
            usize,
            *mut u8,
            usize,
            *mut usize,
        ) -> HResult,
    >,
}

pub type DataFn = unsafe extern "C" fn(ctx: *mut c_void, data: *const u8, len: usize);
pub type CommandFn = unsafe extern "C" fn(ctx: *mut c_void, cmd: *mut CCommand) -> HResult;

pub type Str = *const c_char;
type H = *mut Handle;

#[repr(C)]
pub struct Api {
    pub struct_size: u32,
    pub abi_version: u32,
    /// Version of srs: major << 24 | minor << 16 | patch.
    pub srs_version: u32,

    pub log: unsafe extern "C" fn(host: H, message: Str),
    pub game_id: unsafe extern "C" fn(host: H) -> Str,
    pub config_bool: unsafe extern "C" fn(host: H, key: Str, default: i32) -> i32,
    pub config_int: unsafe extern "C" fn(host: H, key: Str, default: i64) -> i64,
    pub config_string:
        unsafe extern "C" fn(host: H, key: Str, default: Str, out: *mut c_char, cap: usize) -> usize,

    pub import_interface: unsafe extern "C" fn(host: H, plugin: Str, name: Str) -> H,
    pub get_state: unsafe extern "C" fn(interface: H, name: Str) -> H,
    pub send: unsafe extern "C" fn(interface: H, input: Str, data: *const u8, len: usize) -> HResult,
    pub subscribe:
        unsafe extern "C" fn(interface: H, event: Str, cb: Option<DataFn>, ctx: *mut c_void) -> HResult,

    pub export_interface: unsafe extern "C" fn(host: H, name: Str) -> H,
    pub add_state: unsafe extern "C" fn(export: H, name: Str) -> H,
    pub on_input:
        unsafe extern "C" fn(export: H, name: Str, cb: Option<DataFn>, ctx: *mut c_void) -> HResult,
    pub add_event: unsafe extern "C" fn(export: H, name: Str) -> H,

    pub state_set: unsafe extern "C" fn(state: H, data: *const u8, len: usize),
    pub state_clear: unsafe extern "C" fn(state: H),
    pub state_for_each: unsafe extern "C" fn(state: H, cb: Option<DataFn>, ctx: *mut c_void),
    pub publish: unsafe extern "C" fn(event: H, data: *const u8, len: usize),

    pub get_device: unsafe extern "C" fn(host: H, name: Str) -> H,
    pub on_request:
        unsafe extern "C" fn(device: H, command: Str, cb: Option<CommandFn>, ctx: *mut c_void) -> HResult,
    pub claim_device: unsafe extern "C" fn(device: H, raw: *const CRawDevice) -> HResult,

    pub add_loader:
        unsafe extern "C" fn(host: H, cb: Option<LoaderFn>, ctx: *mut c_void) -> HResult,
}

/// A file in the plugins folder. Only valid during the call.
#[repr(C)]
pub struct CFile {
    pub struct_size: u32,
    /// Absolute, UTF-8.
    pub path: Str,
    /// Functions it exports, if it is a DLL.
    pub exports: *const Str,
    pub export_count: usize,
}

/// A plugin made out of a file. Strings are copied after the call, and mean the same as in
/// [`Info`].
#[repr(C)]
pub struct CFound {
    pub struct_size: u32,
    pub name: Str,
    pub version: Str,
    pub games: Str,
    pub requires: Str,
    pub min_srs: Str,
    /// Called at most once, when it is this plugin's turn to start.
    pub init: Option<unsafe extern "C" fn(ctx: *mut c_void, host: H) -> HResult>,
    pub ctx: *mut c_void,
}

/// `S_OK` if it filled in `found`, `S_FALSE` if it does not know this kind of file.
pub type LoaderFn =
    unsafe extern "C" fn(ctx: *mut c_void, file: *const CFile, found: *mut CFound) -> HResult;

pub type InitFn = unsafe extern "C" fn(host: H) -> HResult;

/// What a plugin says about itself. Lists are separated by spaces; null means empty.
#[repr(C)]
pub struct Info {
    pub struct_size: u32,
    /// `ABI_VERSION` the plugin was built with.
    pub abi_version: u32,
    pub name: Str,
    pub version: Str,
    /// Game IDs it is for. Empty: all.
    pub games: Str,
    /// Plugins that must be running before it.
    pub requires: Str,
    /// Oldest srs it works with, such as `0.2`.
    pub min_srs: Str,
    pub init: Option<InitFn>,
}

// Only points to constants.
unsafe impl Sync for Info {}

pub type InfoFn = unsafe extern "C" fn() -> *const Info;
