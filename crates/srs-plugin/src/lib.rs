//! Write srs plugins in Rust. A plugin is a `cdylib`:
//!
//! ```no_run
//! use srs_plugin::{builtin::Nfc, plugin, Handled, Host, Result};
//!
//! plugin! {
//!     name: "example",
//!     init: init,
//! }
//!
//! fn init(host: Host) -> Result<()> {
//!     // [plugin.example] in srs.toml
//!     let port = host.config().string("port", "COM5");
//!
//!     // Use what another plugin offers
//!     let nfc = host.plugin("builtin").import::<Nfc>()?;
//!     nfc.on_led_changed(|r, g, b| println!("{r} {g} {b}"))?;
//!     std::thread::spawn(move || {
//!         println!("waiting for cards on {port}");
//!         nfc.set_card(None);
//!     });
//!
//!     // Be the hardware
//!     host.device("nfc")?.on_request("get_hw_version", |cmd| {
//!         cmd.reply(b"837-15396");
//!         Handled
//!     })
//! }
//! # fn main() {}
//! ```
//!
//! The game waits for `init` and for command handlers, so keep them short. Subscribers and
//! inputs run on a thread of the plugin's own.

pub mod abi;
pub mod builtin;

use std::ffi::{c_char, c_void, CStr, CString};
use std::fmt::Display;
use std::path::Path;
use std::sync::Mutex;

use abi::{Api, CCommand, CFile, CFound, CRawDevice, HResult, Handle};

/// Why a plugin cannot start. Anything that is an error converts into it.
#[derive(Debug)]
pub struct Error(pub String);

pub type Result<T> = std::result::Result<T, Error>;

impl<E: std::error::Error> From<E> for Error {
    fn from(e: E) -> Self {
        Self(e.to_string())
    }
}

fn err<T>(what: impl Display) -> Result<T> {
    Err(Error(what.to_string()))
}

fn c_str(text: &str) -> CString {
    CString::new(text.replace('\0', "")).unwrap_or_default()
}

/// Something the host gave us.
#[derive(Clone, Copy)]
struct H(*mut Handle);
unsafe impl Send for H {}
unsafe impl Sync for H {}

impl H {
    fn api(&self) -> &'static Api {
        unsafe { &*(*self.0).api }
    }

    fn check(handle: *mut Handle, what: impl Display) -> Result<Self> {
        match handle.is_null() {
            true => err(format!("{what} is not available")),
            false => Ok(Self(handle)),
        }
    }
}

unsafe fn slice<'a>(data: *const u8, len: usize) -> &'a [u8] {
    match len {
        0 => &[],
        _ => std::slice::from_raw_parts(data, len),
    }
}

/// Registered callbacks live as long as the process.
fn leak<F>(f: F) -> *mut c_void {
    Box::into_raw(Box::new(f)).cast()
}

unsafe extern "C" fn call_data<F: Fn(&[u8])>(ctx: *mut c_void, data: *const u8, len: usize) {
    (*(ctx as *const F))(slice(data, len))
}

/// The plugin's view of srs.
#[derive(Clone, Copy)]
pub struct Host(H);

impl Host {
    /// # Safety
    /// `host` must be what `srs_plugin_init` was called with.
    pub unsafe fn from_raw(host: *mut Handle) -> Self {
        Self(H(host))
    }

    pub fn log(&self, message: impl Display) {
        let message = c_str(&message.to_string());
        unsafe { (self.0.api().log)(self.0 .0, message.as_ptr()) }
    }

    /// Version of srs, to work around its bugs. To find out whether a feature exists, just try
    /// to use it.
    pub fn version(&self) -> (u32, u32, u32) {
        let version = self.0.api().srs_version;
        (version >> 24, version >> 16 & 0xFF, version & 0xFFFF)
    }

    /// `platform.game_id` from the config, e.g. `SDEZ`.
    pub fn game_id(&self) -> &'static str {
        let id = unsafe { CStr::from_ptr((self.0.api().game_id)(self.0 .0)) };
        id.to_str().unwrap_or_default()
    }

    /// This plugin's `[plugin.<name>]`. Read it in `init`: keys nobody has read by then are
    /// reported to the user as mistakes.
    pub fn config(&self) -> Config {
        Config {
            host: *self,
            prefix: String::new(),
        }
    }

    /// Another plugin, to use its interfaces. It must come before this one in the config.
    pub fn plugin(&self, name: &str) -> PluginRef {
        PluginRef {
            host: *self,
            name: name.to_string(),
        }
    }

    /// Offers an interface to other plugins.
    pub fn export(&self, name: &str) -> Result<Export> {
        let c_name = c_str(name);
        let handle = unsafe { (self.0.api().export_interface)(self.0 .0, c_name.as_ptr()) };
        H::check(handle, format!("export '{name}'")).map(Export)
    }

    /// A device the game talks to, such as `nfc`, or an unused port such as `com5`.
    pub fn device(&self, name: &str) -> Result<Device> {
        let c_name = c_str(name);
        let handle = unsafe { (self.0.api().get_device)(self.0 .0, c_name.as_ptr()) };
        H::check(handle, format!("device '{name}'")).map(Device)
    }

    /// Teaches srs to load another kind of plugin, such as scripts. `f` is asked about every file
    /// in the plugins folder that is not a plugin itself, and returns a plugin for those it knows.
    /// Each becomes a plugin like any other. Call this in `init`.
    pub fn add_loader<F>(&self, f: F) -> Result<()>
    where
        F: Fn(&File) -> Option<Plugin> + Send + Sync + 'static,
    {
        unsafe extern "C" fn call<F: Fn(&File) -> Option<Plugin>>(
            ctx: *mut c_void,
            file: *const CFile,
            found: *mut CFound,
        ) -> HResult {
            match (*(ctx as *const F))(&File(&*file)) {
                Some(plugin) => {
                    plugin.write_to(&mut *found);
                    abi::S_OK
                }
                None => abi::S_FALSE,
            }
        }
        match unsafe { (self.0.api().add_loader)(self.0 .0, Some(call::<F>), leak(f)) } {
            hr if hr < 0 => err("cannot add a loader"),
            _ => Ok(()),
        }
    }
}

/// A file in the plugins folder.
pub struct File<'a>(&'a CFile);

impl File<'_> {
    pub fn path(&self) -> &Path {
        Path::new(unsafe { CStr::from_ptr(self.0.path) }.to_str().unwrap_or_default())
    }

    /// File name without extension, the usual name for a plugin.
    pub fn stem(&self) -> String {
        self.path().file_stem().unwrap_or_default().to_string_lossy().into_owned()
    }

    /// Whether it is a DLL that exports this function. The DLL is not loaded for that.
    pub fn has_export(&self, name: &str) -> bool {
        (0..self.0.export_count).any(|i| unsafe {
            CStr::from_ptr(*self.0.exports.add(i)).to_bytes() == name.as_bytes()
        })
    }
}

type Init = Box<dyn FnOnce(Host) -> Result<()> + Send>;

/// A plugin made by a loader. The fields mean the same as in [`plugin!`].
pub struct Plugin {
    pub name: String,
    pub version: String,
    pub games: Vec<String>,
    pub requires: Vec<String>,
    pub min_srs: String,
    init: Init,
}

impl Plugin {
    /// `init` runs when it is this plugin's turn, and never if it is disabled or not for this
    /// game. So load the file in there.
    pub fn new(
        name: impl Into<String>,
        init: impl FnOnce(Host) -> Result<()> + Send + 'static,
    ) -> Self {
        Self {
            name: name.into(),
            version: String::new(),
            games: Vec::new(),
            requires: Vec::new(),
            min_srs: String::new(),
            init: Box::new(init),
        }
    }

    fn write_to(self, found: &mut CFound) {
        unsafe extern "C" fn start(ctx: *mut c_void, host: *mut Handle) -> HResult {
            match (*(ctx as *const Mutex<Option<Init>>)).lock().unwrap().take() {
                Some(init) => run_init(host, init),
                None => abi::E_FAIL,
            }
        }
        let text = |s: &str| c_str(s).into_raw() as *const c_char;
        found.name = text(&self.name);
        found.version = text(&self.version);
        found.games = text(&self.games.join(" "));
        found.requires = text(&self.requires.join(" "));
        found.min_srs = text(&self.min_srs);
        found.init = Some(start);
        found.ctx = leak(Mutex::new(Some(self.init)));
    }
}

#[derive(Clone)]
pub struct Config {
    host: Host,
    prefix: String,
}

impl Config {
    /// `[plugin.<name>.<section>]`
    pub fn section(&self, name: &str) -> Self {
        Self {
            host: self.host,
            prefix: format!("{}{name}.", self.prefix),
        }
    }

    fn key(&self, key: &str) -> CString {
        c_str(&format!("{}{key}", self.prefix))
    }

    pub fn bool(&self, key: &str, default: bool) -> bool {
        let H(host) = self.host.0;
        let key = self.key(key);
        unsafe { (self.host.0.api().config_bool)(host, key.as_ptr(), default as i32) != 0 }
    }

    pub fn int(&self, key: &str, default: i64) -> i64 {
        let H(host) = self.host.0;
        let key = self.key(key);
        unsafe { (self.host.0.api().config_int)(host, key.as_ptr(), default) }
    }

    pub fn string(&self, key: &str, default: &str) -> String {
        let H(host) = self.host.0;
        let (key, default) = (self.key(key), c_str(default));
        let get = |out: *mut c_char, cap| unsafe {
            (self.host.0.api().config_string)(host, key.as_ptr(), default.as_ptr(), out, cap)
        };
        let len = get(std::ptr::null_mut(), 0);
        let mut buf = vec![0u8; len + 1];
        get(buf.as_mut_ptr().cast(), buf.len());
        buf.truncate(len);
        String::from_utf8_lossy(&buf).into_owned()
    }
}

pub struct PluginRef {
    host: Host,
    name: String,
}

/// A typed interface. Plugin authors can publish one for their own plugin.
pub trait Import: Sized {
    const INTERFACE: &'static str;
    fn new(interface: Interface) -> Result<Self>;
}

impl PluginRef {
    pub fn interface(&self, name: &str) -> Result<Interface> {
        let (H(host), plugin, c_name) = (self.host.0, c_str(&self.name), c_str(name));
        let import = self.host.0.api().import_interface;
        let handle = unsafe { import(host, plugin.as_ptr(), c_name.as_ptr()) };
        H::check(handle, format!("interface '{}.{name}'", self.name)).map(Interface)
    }

    pub fn import<T: Import>(&self) -> Result<T> {
        T::new(self.interface(T::INTERFACE)?)
    }
}

/// An interface of another plugin.
#[derive(Clone, Copy)]
pub struct Interface(H);

impl Interface {
    pub fn state(&self, name: &str) -> Result<State> {
        let c_name = c_str(name);
        let handle = unsafe { (self.0.api().get_state)(self.0 .0, c_name.as_ptr()) };
        H::check(handle, format!("'{name}'")).map(State)
    }

    /// Sends a message to one of its inputs, without waiting for it to arrive.
    pub fn send(&self, input: &str, data: &[u8]) -> Result<()> {
        let name = c_str(input);
        let send = self.0.api().send;
        match unsafe { send(self.0 .0, name.as_ptr(), data.as_ptr(), data.len()) } {
            hr if hr < 0 => err(format!("input '{input}' does not exist")),
            _ => Ok(()),
        }
    }

    /// Listens to an event. This cannot affect the game or other plugins.
    pub fn subscribe<F: Fn(&[u8]) + Send + Sync + 'static>(&self, event: &str, f: F) -> Result<()> {
        let name = c_str(event);
        let subscribe = self.0.api().subscribe;
        match unsafe { subscribe(self.0 .0, name.as_ptr(), Some(call_data::<F>), leak(f)) } {
            hr if hr < 0 => err(format!("event '{event}' does not exist")),
            _ => Ok(()),
        }
    }
}

/// An interface this plugin offers.
#[derive(Clone, Copy)]
pub struct Export(H);

impl Export {
    /// Something others set and this plugin reads.
    pub fn state(&self, name: &str) -> Result<State> {
        let c_name = c_str(name);
        let handle = unsafe { (self.0.api().add_state)(self.0 .0, c_name.as_ptr()) };
        H::check(handle, format!("state '{name}'")).map(State)
    }

    /// Messages others send to this plugin.
    pub fn input<F: Fn(&[u8]) + Send + Sync + 'static>(&self, name: &str, f: F) -> Result<()> {
        let c_name = c_str(name);
        let on_input = self.0.api().on_input;
        match unsafe { on_input(self.0 .0, c_name.as_ptr(), Some(call_data::<F>), leak(f)) } {
            hr if hr < 0 => err(format!("input '{name}' is already taken")),
            _ => Ok(()),
        }
    }

    /// Messages this plugin sends to whoever subscribes.
    pub fn event(&self, name: &str) -> Result<Event> {
        let c_name = c_str(name);
        let handle = unsafe { (self.0.api().add_event)(self.0 .0, c_name.as_ptr()) };
        H::check(handle, format!("event '{name}'")).map(Event)
    }
}

/// A value each plugin can set. It stays until changed or cleared.
#[derive(Clone, Copy)]
pub struct State(H);

impl State {
    pub fn set(&self, data: &[u8]) {
        unsafe { (self.0.api().state_set)(self.0 .0, data.as_ptr(), data.len()) }
    }

    pub fn clear(&self) {
        unsafe { (self.0.api().state_clear)(self.0 .0) }
    }

    /// What all plugins have set, the one loaded last first.
    pub fn for_each(&self, mut f: impl FnMut(&[u8])) {
        unsafe extern "C" fn call<F: FnMut(&[u8])>(ctx: *mut c_void, data: *const u8, len: usize) {
            (*(ctx as *mut F))(slice(data, len))
        }
        fn thunk<F: FnMut(&[u8])>(_: &F) -> abi::DataFn {
            call::<F>
        }
        let cb = thunk(&f);
        let ctx = &mut f as *mut _ as *mut c_void;
        unsafe { (self.0.api().state_for_each)(self.0 .0, Some(cb), ctx) }
    }
}

#[derive(Clone, Copy)]
pub struct Event(H);

impl Event {
    pub fn publish(&self, data: &[u8]) {
        unsafe { (self.0.api().publish)(self.0 .0, data.as_ptr(), data.len()) }
    }
}

/// What became of a command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Handled,
    /// Leave it to the plugin loaded before, in the end `builtin`.
    Pass,
    /// The device reports an error. The value is an HRESULT.
    Failed(HResult),
}

pub use Outcome::{Failed, Handled, Pass};

/// A command from the game. Framing, escaping and checksums are already handled.
pub struct Request<'a> {
    /// LED board index; 0 for everything else.
    pub unit: u32,
    pub data: &'a [u8],
    raw: &'a mut CCommand,
}

impl Request<'_> {
    /// Appends to the reply. What does not fit is cut off.
    pub fn reply(&mut self, data: &[u8]) {
        let n = data.len().min(self.capacity());
        unsafe {
            let end = self.raw.out.add(self.raw.out_len);
            std::ptr::copy_nonoverlapping(data.as_ptr(), end, n);
        }
        self.raw.out_len += n;
    }

    /// How much more fits into the reply.
    pub fn capacity(&self) -> usize {
        self.raw.out_cap - self.raw.out_len
    }

    /// Status byte of the reply (nfc, led15070). Preset to the usual one.
    pub fn set_status(&mut self, status: u8) {
        self.raw.status = status as u32;
    }

    /// Whether to reply at all. Preset to what the hardware does.
    pub fn set_reply(&mut self, reply: bool) {
        self.raw.reply = reply as u32;
    }
}

/// Replaces a device, including its command parser.
pub trait RawDevice: Send + Sync + 'static {
    fn on_open(&self) -> HResult {
        abi::S_OK
    }
    fn on_close(&self) {}
    /// Bytes the game wrote (io4: one OUT report).
    fn on_write(&self, data: &[u8]) -> HResult;
    /// Bytes for the game (io4: one IN report). Must not block: return 0 if there are none yet.
    fn on_read(&self, out: &mut [u8]) -> std::result::Result<usize, HResult>;
    /// `None` for the usual behavior.
    fn on_ioctl(
        &self,
        _code: u32,
        _data: &[u8],
        _out: &mut [u8],
    ) -> Option<std::result::Result<usize, HResult>> {
        None
    }
}

#[derive(Clone, Copy)]
pub struct Device(H);

impl Device {
    /// Handles a command, given by name or as `0x<opcode>`. The plugin loaded last is asked
    /// first. The game waits for `f`.
    pub fn on_request<F>(&self, command: &str, f: F) -> Result<()>
    where
        F: Fn(&mut Request) -> Outcome + Send + Sync + 'static,
    {
        unsafe extern "C" fn call<F: Fn(&mut Request) -> Outcome>(
            ctx: *mut c_void,
            cmd: *mut CCommand,
        ) -> HResult {
            let raw = &mut *cmd;
            let mut request = Request {
                unit: raw.unit,
                data: slice(raw.data, raw.len),
                raw,
            };
            match (*(ctx as *const F))(&mut request) {
                Handled => abi::S_OK,
                Pass => abi::S_FALSE,
                Failed(hr) if hr < 0 => hr,
                Failed(_) => abi::E_FAIL,
            }
        }
        let name = c_str(command);
        let on_request = self.0.api().on_request;
        match unsafe { on_request(self.0 .0, name.as_ptr(), Some(call::<F>), leak(f)) } {
            hr if hr < 0 => err(format!("command '{command}' does not exist")),
            _ => Ok(()),
        }
    }

    /// Takes over the whole device. Of several plugins, the one loaded last gets it.
    pub fn claim<R: RawDevice>(&self, raw: R) -> Result<()> {
        unsafe extern "C" fn open<R: RawDevice>(ctx: *mut c_void) -> HResult {
            (*(ctx as *const R)).on_open()
        }
        unsafe extern "C" fn close<R: RawDevice>(ctx: *mut c_void) {
            (*(ctx as *const R)).on_close()
        }
        unsafe extern "C" fn write<R: RawDevice>(
            ctx: *mut c_void,
            data: *const u8,
            len: usize,
        ) -> HResult {
            (*(ctx as *const R)).on_write(slice(data, len))
        }
        unsafe fn finish(
            result: std::result::Result<usize, HResult>,
            out_len: *mut usize,
        ) -> HResult {
            match result {
                Ok(n) => {
                    *out_len = n;
                    abi::S_OK
                }
                Err(hr) if hr < 0 => hr,
                Err(_) => abi::E_FAIL,
            }
        }
        unsafe fn out_slice<'a>(out: *mut u8, cap: usize) -> &'a mut [u8] {
            match cap {
                0 => &mut [],
                _ => std::slice::from_raw_parts_mut(out, cap),
            }
        }
        unsafe extern "C" fn read<R: RawDevice>(
            ctx: *mut c_void,
            out: *mut u8,
            cap: usize,
            out_len: *mut usize,
        ) -> HResult {
            finish((*(ctx as *const R)).on_read(out_slice(out, cap)), out_len)
        }
        unsafe extern "C" fn ioctl<R: RawDevice>(
            ctx: *mut c_void,
            code: u32,
            data: *const u8,
            len: usize,
            out: *mut u8,
            cap: usize,
            out_len: *mut usize,
        ) -> HResult {
            let raw = &*(ctx as *const R);
            match raw.on_ioctl(code, slice(data, len), out_slice(out, cap)) {
                Some(result) => finish(result, out_len),
                None => abi::S_FALSE,
            }
        }
        let raw = CRawDevice {
            struct_size: std::mem::size_of::<CRawDevice>() as u32,
            ctx: leak(raw),
            on_open: Some(open::<R>),
            on_close: Some(close::<R>),
            on_write: Some(write::<R>),
            on_read: Some(read::<R>),
            on_ioctl: Some(ioctl::<R>),
        };
        match unsafe { (self.0.api().claim_device)(self.0 .0, &raw) } {
            hr if hr < 0 => err("this device cannot be claimed"),
            _ => Ok(()),
        }
    }
}

/// Runs a plugin's `init` and logs why it failed.
///
/// # Safety
/// `host` must be what `srs_plugin_init` was called with.
pub unsafe fn run_init(host: *mut Handle, init: impl FnOnce(Host) -> Result<()>) -> HResult {
    let host = Host::from_raw(host);
    match init(host) {
        Ok(()) => abi::S_OK,
        Err(Error(why)) => {
            host.log(format!("cannot start: {why}"));
            abi::E_FAIL
        }
    }
}

/// Makes this `cdylib` a plugin. `games`, `requires` and `min_srs` may be left out, but keep
/// the order:
///
/// ```ignore
/// plugin! {
///     name: "example",           // [plugin.example] in the config, and how others import from it
///     games: ["SDEZ", "SDGA"],   // game IDs it is for. Leave out unless it is about a certain game
///     requires: ["hinata"],      // plugins it imports from, besides builtin
///     min_srs: "0.2",
///     init: init,
/// }
/// ```
#[macro_export]
macro_rules! plugin {
    (
        name: $name:literal
        $(, games: [$($game:literal),* $(,)?])?
        $(, requires: [$($requires:literal),* $(,)?])?
        $(, min_srs: $min_srs:literal)?
        , init: $init:path $(,)?
    ) => {
        #[unsafe(no_mangle)]
        pub extern "C" fn srs_plugin_info() -> *const $crate::abi::Info {
            unsafe extern "C" fn start(host: *mut $crate::abi::Handle) -> i32 {
                unsafe { $crate::run_init(host, $init) }
            }
            static INFO: $crate::abi::Info = $crate::abi::Info {
                struct_size: ::std::mem::size_of::<$crate::abi::Info>() as u32,
                abi_version: $crate::abi::ABI_VERSION,
                name: ::std::concat!($name, "\0").as_ptr().cast(),
                version: ::std::concat!(::std::env!("CARGO_PKG_VERSION"), "\0").as_ptr().cast(),
                games: ::std::concat!($($($game, " ",)*)? "\0").as_ptr().cast(),
                requires: ::std::concat!($($($requires, " ",)*)? "\0").as_ptr().cast(),
                min_srs: ::std::concat!($($min_srs,)? "\0").as_ptr().cast(),
                init: ::std::option::Option::Some(start),
            };
            &INFO
        }
    };
}
