//! Write srs plugins in Rust. A plugin is a `cdylib`:
//!
//! ```no_run
//! use srs_plugin::{builtin::Nfc, Config, Registrar, Result};
//!
//! srs_plugin::export!(register);
//!
//! fn register(reg: &mut Registrar) {
//!     reg.name("example");
//!     let cfg = reg.uses_as::<Config>();
//!     let nfc = reg.uses_as::<Nfc>();
//!     let nfc_proto = reg.uses("protocol.nfc");
//!
//!     reg.on_init(move |host| {
//!         // [plugin.example] in srs.toml via Service("config")
//!         let cfg = cfg.get(&host)?.plugin(host.name());
//!         let port = cfg.string("port", "COM5");
//!
//!         // Resolve the declared service token
//!         let nfc = nfc.get(&host)?;
//!         nfc.on_led_changed(|r, g, b| println!("{r} {g} {b}"))?;
//!         std::thread::spawn(move || {
//!             println!("waiting for cards on {port}");
//!             nfc.set_card(None);
//!         });
//!
//!         // Device hook: patch or intercept device commands using Flow::Continue / Flow::Stop
//!         srs_plugin::Protocol::new(nfc_proto.get(&host)?)?.on_reply(|cmd| {
//!             if cmd.opcode == 0x032 {
//!                 cmd.reply(b"837-15396");
//!             }
//!             srs_plugin::Flow::Continue
//!         })
//!     });
//! }
//! # fn main() {}
//! ```
//!
//! The game waits for `init` and for command handlers, so keep them short. Subscribers and
//! inputs run on a thread of the plugin's own.

pub mod abi;
pub mod builtin;
pub mod games;

use std::ffi::{c_char, c_void, CStr, CString};
use std::fmt::Display;
use std::marker::PhantomData;
use std::path::Path;
use std::sync::Mutex;

use abi::{Api, CCommand, CFile, CRawDevice, CRegistrar, HResult, Handle};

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

unsafe extern "C" fn call_sourced_data<F: Fn(u32, &[u8])>(
    ctx: *mut c_void,
    sender: u32,
    data: *const u8,
    len: usize,
) {
    (*(ctx as *const F))(sender, slice(data, len))
}

unsafe extern "C" fn write_to_vec(ctx: *mut c_void, data: *const u8, len: usize) {
    let out = &mut *(ctx as *mut Vec<u8>);
    out.clear();
    out.extend_from_slice(slice(data, len));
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

    /// Unique ID of this plugin in startup order.
    pub fn id(&self) -> u32 {
        unsafe { (self.0.api().plugin_id)(self.0 .0) }
    }

    /// Name of this plugin (as declared in `register`).
    pub fn name(&self) -> &'static str {
        let name = unsafe { CStr::from_ptr((self.0.api().plugin_name)(self.0 .0)) };
        name.to_str().unwrap_or_default()
    }

    /// `platform.game_id` from the config, e.g. `SDEZ`.
    pub fn game_id(&self) -> &'static str {
        let id = unsafe { CStr::from_ptr((self.0.api().game_id)(self.0 .0)) };
        id.to_str().unwrap_or_default()
    }

    /// Opens a global service declared via [`Registrar::provides`].
    pub fn open(&self, handle: ProvideHandle) -> Result<Export> {
        let raw = unsafe { (self.0.api().open_service)(self.0 .0, handle.0) };
        H::check(raw, "declared provided service").map(Export)
    }

    /// Resolves a required global service declared via [`Registrar::uses`].
    pub fn resolve(&self, handle: ServiceHandle) -> Result<Interface> {
        let raw = unsafe { (self.0.api().resolve_service)(self.0 .0, handle.0) };
        H::check(raw, "declared service").map(Interface)
    }

    /// Resolves an optional global service declared via [`Registrar::optional`].
    pub fn resolve_opt(&self, handle: OptionalHandle) -> Option<Interface> {
        let raw = unsafe { (self.0.api().resolve_service)(self.0 .0, handle.0) };
        (!raw.is_null()).then(|| Interface(H(raw)))
    }

    /// Returns the name of the plugin providing global service `name`, if any.
    pub fn service_provider(&self, name: &str) -> Option<String> {
        let H(host) = self.0;
        let c_name = c_str(&name);
        let get = |out: *mut c_char, cap| unsafe {
            (self.0.api().service_provider)(host, c_name.as_ptr(), out, cap)
        };
        let len = get(std::ptr::null_mut(), 0);
        if len == 0 {
            return None;
        }
        let mut buf = vec![0u8; len + 1];
        get(buf.as_mut_ptr().cast(), buf.len());
        buf.truncate(len);
        Some(String::from_utf8_lossy(&buf).into_owned())
    }


    /// Registers a raw OS transport under logical `id` (e.g. `nfc`, `io4`, `led15070.0`, `com7`).
    pub fn register_transport(&self, id: &str, transport: &Transport) -> Result<Device> {
        let c_id = c_str(id);
        let (kind, path, port, baud, flags) = match transport {
            Transport::Virtual => (abi::TRANSPORT_VIRTUAL, None, 0, 0, 0),
            Transport::Serial { port, baud_rate, throttle_async_read } => (
                abi::TRANSPORT_SERIAL,
                None,
                *port,
                *baud_rate,
                if *throttle_async_read { abi::TRANSPORT_FLAG_THROTTLE_ASYNC_READ } else { 0 },
            ),
            Transport::Hid { path } => (abi::TRANSPORT_HID, Some(c_str(path)), 0, 0, 0),
            Transport::Ioctl { path } => (abi::TRANSPORT_IOCTL, Some(c_str(path)), 0, 0, 0),
            Transport::Net => (abi::TRANSPORT_NET, None, 0, 0, 0),
        };
        let path_ptr = path.as_ref().map_or(std::ptr::null(), |s| s.as_ptr());
        let handle = unsafe {
            (self.0.api().register_transport)(
                self.0 .0, c_id.as_ptr(), kind, path_ptr, port, baud, flags,
            )
        };
        H::check(handle, format!("transport '{id}'")).map(Device)
    }

    /// Teaches srs to load another kind of plugin, such as scripts. `f` is asked about every file
    /// in the plugins folder that is not a plugin itself; return `true` after registering the
    /// plugin into `reg`, or `false` if this file is not recognized. Call this in `init`.
    pub fn add_loader<F>(&self, f: F) -> Result<()>
    where
        F: Fn(&File, &mut Registrar<'_>) -> bool + Send + Sync + 'static,
    {
        unsafe extern "C" fn call<F: Fn(&File, &mut Registrar<'_>) -> bool>(
            ctx: *mut c_void,
            file: *const CFile,
            reg: *mut CRegistrar,
        ) -> HResult {
            let mut registrar = Registrar(&mut *reg);
            match (*(ctx as *const F))(&File(&*file), &mut registrar) {
                true => abi::S_OK,
                false => abi::S_FALSE,
            }
        }
        match unsafe { (self.0.api().add_loader)(self.0 .0, Some(call::<F>), leak(f)) } {
            hr if hr < 0 => err("cannot add a loader"),
            _ => Ok(()),
        }
    }
}

/// Token returned by [`Registrar::provides`]. Call [`Self::open`] inside `on_init`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProvideHandle(pub u32);

impl ProvideHandle {
    pub fn open(self, host: &Host) -> Result<Export> {
        host.open(self)
    }
}

/// Token returned by [`Registrar::uses`]. Call [`Self::get`] inside `on_init`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ServiceHandle(pub u32);

impl ServiceHandle {
    pub fn get(self, host: &Host) -> Result<Interface> {
        host.resolve(self)
    }
}

/// Token returned by [`Registrar::optional`]. Call [`Self::get`] inside `on_init`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OptionalHandle(pub u32);

impl OptionalHandle {
    pub fn get(self, host: &Host) -> Option<Interface> {
        host.resolve_opt(self)
    }
}

/// Typed token returned by [`Registrar::uses_as`]. Call [`Self::get`] inside `on_init`.
pub struct TypedService<T>(u32, PhantomData<fn() -> T>);

impl<T> Clone for TypedService<T> {
    fn clone(&self) -> Self {
        *self
    }
}
impl<T> Copy for TypedService<T> {}

impl<T: Import> TypedService<T> {
    pub fn get(self, host: &Host) -> Result<T> {
        T::new(host.resolve(ServiceHandle(self.0))?)
    }
}

/// Typed token returned by [`Registrar::optional_as`]. Call [`Self::get`] inside `on_init`.
pub struct TypedOptional<T>(u32, PhantomData<fn() -> T>);

impl<T> Clone for TypedOptional<T> {
    fn clone(&self) -> Self {
        *self
    }
}
impl<T> Copy for TypedOptional<T> {}

impl<T: Import> TypedOptional<T> {
    pub fn get(self, host: &Host) -> Option<T> {
        host.resolve_opt(OptionalHandle(self.0)).and_then(|iface| T::new(iface).ok())
    }
}

type Init = Box<dyn FnOnce(Host) -> Result<()> + Send>;

/// Registration-phase builder passed to a plugin's `register` function.
///
/// Declare metadata, service provisions, and service imports here; pass the returned tokens into
/// [`Self::on_init`] to open or resolve them at runtime.
pub struct Registrar<'a>(&'a mut CRegistrar);

impl Registrar<'_> {
    /// # Safety
    /// `raw` must point to a valid host-owned [`CRegistrar`] for the duration of `'a`.
    pub unsafe fn from_raw<'a>(raw: &'a mut CRegistrar) -> Registrar<'a> {
        Registrar(raw)
    }

    pub fn name(&mut self, name: impl AsRef<str>) -> &mut Self {
        let s = c_str(name.as_ref());
        unsafe { (self.0.set_name)(self.0.ctx, s.as_ptr()) };
        self
    }

    pub fn version(&mut self, version: impl AsRef<str>) -> &mut Self {
        let s = c_str(version.as_ref());
        unsafe { (self.0.set_version)(self.0.ctx, s.as_ptr()) };
        self
    }

    pub fn game(&mut self, game_id: impl AsRef<str>) -> &mut Self {
        let s = c_str(game_id.as_ref());
        unsafe { (self.0.add_game)(self.0.ctx, s.as_ptr()) };
        self
    }

    pub fn games(&mut self, games: &[&str]) -> &mut Self {
        for g in games {
            self.game(g);
        }
        self
    }

    pub fn min_srs(&mut self, min_srs: impl AsRef<str>) -> &mut Self {
        let s = c_str(min_srs.as_ref());
        unsafe { (self.0.set_min_srs)(self.0.ctx, s.as_ptr()) };
        self
    }


    /// Declares a global service this plugin provides; open it inside `on_init` via `.open(&host)`.
    pub fn provides(&mut self, service: impl AsRef<str>) -> ProvideHandle {
        let s = c_str(service.as_ref());
        ProvideHandle(unsafe { (self.0.provide_service)(self.0.ctx, s.as_ptr()) })
    }

    /// Declares a required global service; resolve it inside `on_init` via `.get(&host)`.
    pub fn uses(&mut self, service: impl AsRef<str>) -> ServiceHandle {
        let s = c_str(service.as_ref());
        ServiceHandle(unsafe { (self.0.use_service)(self.0.ctx, s.as_ptr()) })
    }

    /// Declares a required typed global service; resolve it inside `on_init` via `.get(&host)`.
    pub fn uses_as<T: Import>(&mut self) -> TypedService<T> {
        let h = self.uses(T::INTERFACE);
        TypedService(h.0, PhantomData)
    }

    /// Declares an optional global service; resolve it inside `on_init` via `.get(&host)`.
    pub fn optional(&mut self, service: impl AsRef<str>) -> OptionalHandle {
        let s = c_str(service.as_ref());
        OptionalHandle(unsafe { (self.0.optional_service)(self.0.ctx, s.as_ptr()) })
    }

    /// Declares an optional typed global service; resolve it inside `on_init` via `.get(&host)`.
    pub fn optional_as<T: Import>(&mut self) -> TypedOptional<T> {
        let h = self.optional(T::INTERFACE);
        TypedOptional(h.0, PhantomData)
    }

    /// Sets the `init` callback that runs once all declared dependencies are available.
    pub fn on_init<F>(&mut self, init: F)
    where
        F: FnOnce(Host) -> Result<()> + Send + 'static,
    {
        unsafe extern "C" fn start(ctx: *mut c_void, host: *mut Handle) -> HResult {
            match (*(ctx as *const Mutex<Option<Init>>)).lock().unwrap().take() {
                Some(init) => run_init(host, init),
                None => abi::E_FAIL,
            }
        }
        let boxed: Init = Box::new(init);
        unsafe { (self.0.set_init)(self.0.ctx, Some(start), leak(Mutex::new(Some(boxed)))) };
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

/// Wire tags for `Service("config")`'s `get` hook.
pub const CONFIG_TAG_BOOL: u8 = 1;
pub const CONFIG_TAG_INT: u8 = 2;
pub const CONFIG_TAG_STR: u8 = 3;

/// Typed wrapper for `Service("config")`.
///
/// Declare via `let cfg = reg.uses_as::<Config>();` in `register` and resolve via `cfg.get(&host)?`.
#[derive(Clone)]
pub struct Config {
    get: Hook,
    default: Option<Hook>,
    prefix: String,
    hidden: bool,
}

impl Import for Config {
    const INTERFACE: &'static str = "config";

    fn new(interface: Interface) -> Result<Self> {
        Ok(Self {
            get: interface.hook("get")?,
            default: interface.hook("default").ok(),
            prefix: String::new(),
            hidden: false,
        })
    }
}

impl Config {
    /// Scopes reads to `[plugin.<name>]`, e.g. `cfg.plugin(host.name())`.
    pub fn plugin(&self, name: &str) -> Self {
        Self {
            get: self.get,
            default: self.default,
            prefix: format!("plugin.{name}."),
            hidden: self.hidden,
        }
    }

    /// Scopes reads to a nested table, e.g. `cfg.plugin(host.name()).section("keyboard")`.
    pub fn section(&self, name: &str) -> Self {
        Self {
            get: self.get,
            default: self.default,
            prefix: format!("{}{name}.", self.prefix),
            hidden: self.hidden,
        }
    }

    /// Marks subsequent reads on this view as hidden: values are still read if present in config,
    /// but missing keys are not reported to `auto` for automatic generation.
    pub fn hidden(&self) -> Self {
        Self {
            get: self.get,
            default: self.default,
            prefix: self.prefix.clone(),
            hidden: true,
        }
    }

    fn query(&self, key: &str) -> Option<Vec<u8>> {
        let full = format!("{}{key}", self.prefix);
        let (outcome, data) = self.get.run(full.as_bytes());
        if outcome.stopped_by.is_some() { Some(data) } else { None }
    }

    fn report_default(&self, key: &str, tag: u8, value: &[u8]) {
        if self.hidden {
            return;
        }
        let Some(hook) = self.default else {
            return;
        };
        if hook.is_empty() {
            return;
        }
        let full = format!("{}{key}", self.prefix);
        let Ok(key_len) = u16::try_from(full.len()) else {
            return;
        };
        let mut payload = Vec::with_capacity(2 + full.len() + 1 + value.len());
        payload.extend_from_slice(&key_len.to_le_bytes());
        payload.extend_from_slice(full.as_bytes());
        payload.push(tag);
        payload.extend_from_slice(value);
        let _ = hook.run(&payload);
    }

    pub fn bool(&self, key: &str, default: bool) -> bool {
        match self.query(key).as_deref() {
            Some([CONFIG_TAG_BOOL, b, ..]) => *b != 0,
            Some(_) => default,
            None => {
                self.report_default(key, CONFIG_TAG_BOOL, &[default as u8]);
                default
            }
        }
    }

    pub fn int(&self, key: &str, default: i64) -> i64 {
        match self.query(key).as_deref() {
            Some([CONFIG_TAG_INT, rest @ ..]) if rest.len() == 8 => {
                i64::from_le_bytes(rest.try_into().unwrap())
            }
            Some(_) => default,
            None => {
                self.report_default(key, CONFIG_TAG_INT, &default.to_le_bytes());
                default
            }
        }
    }

    pub fn string(&self, key: &str, default: &str) -> String {
        match self.query(key).as_deref() {
            Some([CONFIG_TAG_STR, rest @ ..]) => {
                std::str::from_utf8(rest).unwrap_or(default).to_string()
            }
            Some(_) => default.to_string(),
            None => {
                self.report_default(key, CONFIG_TAG_STR, default.as_bytes());
                default.to_string()
            }
        }
    }
}

/// A typed global service wrapper. Plugin authors can publish one for their own service.
pub trait Import: Sized {
    const INTERFACE: &'static str;
    fn new(interface: Interface) -> Result<Self>;
}

/// A service or interface offered by a plugin.
#[derive(Clone, Copy)]
pub struct Interface(H);

impl Interface {
    pub fn state(&self, name: &str) -> Result<State> {
        let c_name = c_str(&name);
        let handle = unsafe { (self.0.api().get_state)(self.0 .0, c_name.as_ptr()) };
        H::check(handle, format!("state '{name}'")).map(State)
    }

    /// Gets a handle to a named hook defined by this service.
    pub fn hook(&self, name: &str) -> Result<Hook> {
        let c_name = c_str(&name);
        let handle = unsafe { (self.0.api().get_hook)(self.0 .0, c_name.as_ptr()) };
        H::check(handle, format!("hook '{name}'")).map(Hook)
    }

    /// Attaches a handler to hook `name` on this service.
    pub fn on_hook<F>(&self, name: &str, f: F) -> Result<()>
    where
        F: Fn(&mut HookCtx<'_>) -> Flow + Send + Sync + 'static,
    {
        self.hook(name)?.attach(f)
    }

    /// Gets a handle to an event, allowing both publishing and subscribing.
    pub fn event(&self, name: &str) -> Result<Event> {
        let c_name = c_str(&name);
        let handle = unsafe { (self.0.api().get_event)(self.0 .0, c_name.as_ptr()) };
        H::check(handle, format!("event '{name}'")).map(Event)
    }

    /// Gets a handle to a named command channel defined by this service.
    pub fn command_channel(&self, name: &str) -> Result<CommandChannel> {
        let c_name = c_str(&name);
        let handle = unsafe { (self.0.api().get_command_channel)(self.0 .0, c_name.as_ptr()) };
        H::check(handle, format!("command channel '{name}'")).map(CommandChannel)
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

/// A service or interface this plugin offers.
#[derive(Clone, Copy)]
pub struct Export(H);

impl Export {
    /// Something others set and this plugin reads.
    pub fn state(&self, name: &str) -> Result<State> {
        let c_name = c_str(&name);
        let handle = unsafe { (self.0.api().add_state)(self.0 .0, c_name.as_ptr()) };
        H::check(handle, format!("state '{name}'")).map(State)
    }

    /// Exports a direct alias onto `target`. Writes and releases apply on `target` under the
    /// calling plugin's own ID.
    pub fn alias_state(&self, name: &str, target: State) -> Result<State> {
        let c_name = c_str(&name);
        let handle = unsafe {
            (self.0.api().add_mapped_state)(
                self.0 .0,
                c_name.as_ptr(),
                target.0 .0,
                None,
                std::ptr::null_mut(),
            )
        };
        H::check(handle, format!("state '{name}'")).map(State)
    }

    /// Exports a transformed view onto `target`. Writes and releases apply on `target` under the
    /// calling plugin's own ID.
    pub fn map_state<F>(&self, name: &str, target: State, f: F) -> Result<State>
    where
        F: Fn(&[u8]) -> Option<Vec<u8>> + Send + Sync + 'static,
    {
        unsafe extern "C" fn call<F: Fn(&[u8]) -> Option<Vec<u8>>>(
            ctx: *mut c_void,
            data: *const u8,
            len: usize,
            out: *mut u8,
            out_cap: usize,
            out_len: *mut usize,
        ) -> i32 {
            match (*(ctx as *const F))(slice(data, len)) {
                Some(mapped) => {
                    let n = mapped.len().min(out_cap);
                    std::ptr::copy_nonoverlapping(mapped.as_ptr(), out, n);
                    *out_len = n;
                    1
                }
                None => 0,
            }
        }
        let c_name = c_str(&name);
        let handle = unsafe {
            (self.0.api().add_mapped_state)(
                self.0 .0,
                c_name.as_ptr(),
                target.0 .0,
                Some(call::<F>),
                leak(f),
            )
        };
        H::check(handle, format!("state '{name}'")).map(State)
    }

    /// Messages others send to this plugin.
    pub fn input<F: Fn(&[u8]) + Send + Sync + 'static>(&self, name: &str, f: F) -> Result<()> {
        let c_name = c_str(&name);
        let on_input = self.0.api().on_input;
        match unsafe { on_input(self.0 .0, c_name.as_ptr(), Some(call_data::<F>), leak(f)) } {
            hr if hr < 0 => err(format!("input '{name}' is already taken")),
            _ => Ok(()),
        }
    }

    /// Open broadcast channel that both the owner and other plugins can publish to / subscribe to.
    pub fn event(&self, name: &str) -> Result<Event> {
        let c_name = c_str(&name);
        let handle = unsafe { (self.0.api().add_event)(self.0 .0, c_name.as_ptr()) };
        H::check(handle, format!("event '{name}'")).map(Event)
    }

    /// Defines a named single-chain extension hook on this service.
    pub fn hook(&self, name: &str) -> Result<Hook> {
        let c_name = c_str(&name);
        let handle = unsafe { (self.0.api().add_hook)(self.0 .0, c_name.as_ptr()) };
        H::check(handle, format!("hook '{name}'")).map(Hook)
    }

    /// Defines a named command/reply channel on this service.
    pub fn command_channel(&self, name: &str) -> Result<CommandChannel> {
        let c_name = c_str(&name);
        let handle = unsafe { (self.0.api().add_command_channel)(self.0 .0, c_name.as_ptr()) };
        H::check(handle, format!("command channel '{name}'")).map(CommandChannel)
    }
}

/// A value each plugin can set. It stays until changed or released.
#[derive(Clone, Copy)]
pub struct State(H);

impl State {
    /// Sets this plugin's value and returns a monotonic revision (> 0).
    pub fn set(&self, data: &[u8]) -> u64 {
        unsafe { (self.0.api().state_set_rev)(self.0 .0, data.as_ptr(), data.len()) }
    }

    /// Withdraws this plugin's value so lower-priority plugins or fallbacks can take over.
    pub fn release(&self) {
        unsafe { (self.0.api().state_release)(self.0 .0) }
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

    /// What all plugins have set, with `(plugin_id, rev, data)`, the one loaded last first.
    pub fn for_each_source(&self, mut f: impl FnMut(u32, u64, &[u8])) {
        unsafe extern "C" fn call<F: FnMut(u32, u64, &[u8])>(
            ctx: *mut c_void,
            source: u32,
            rev: u64,
            data: *const u8,
            len: usize,
        ) {
            (*(ctx as *mut F))(source, rev, slice(data, len))
        }
        fn thunk<F: FnMut(u32, u64, &[u8])>(_: &F) -> abi::SourceDataFn {
            call::<F>
        }
        let cb = thunk(&f);
        let ctx = &mut f as *mut _ as *mut c_void;
        unsafe { (self.0.api().state_for_each_source)(self.0 .0, Some(cb), ctx) }
    }
}

#[derive(Clone, Copy)]
pub struct Event(H);

impl Event {
    /// Lock-free check: returns `true` if at least one plugin subscribed to this event.
    pub fn has_subscribers(&self) -> bool {
        unsafe { (self.0.api().event_has_subscribers)(self.0 .0) != 0 }
    }

    pub fn publish(&self, data: &[u8]) {
        unsafe { (self.0.api().publish)(self.0 .0, data.as_ptr(), data.len()) }
    }

    pub fn subscribe<F: Fn(&[u8]) + Send + Sync + 'static>(&self, f: F) -> Result<()> {
        self.subscribe_sourced(move |_sender, data| f(data))
    }

    pub fn subscribe_sourced<F: Fn(u32, &[u8]) + Send + Sync + 'static>(&self, f: F) -> Result<()> {
        let cb = self.0.api().event_subscribe_sourced;
        match unsafe { cb(self.0 .0, Some(call_sourced_data::<F>), leak(f)) } {
            hr if hr < 0 => err("failed to subscribe to event"),
            _ => Ok(()),
        }
    }
}

/// Control flow returned by a single-chain hook handler.
#[repr(i32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Flow {
    /// Continue passing the (possibly modified) payload to the next handler in the chain.
    Continue = abi::HOOK_CONTINUE,
    /// Short-circuit the chain and return immediately.
    Stop = abi::HOOK_STOP,
}

/// Mutable view of the payload flowing through a [`Hook`] handler.
pub struct HookCtx<'a> {
    input: &'a [u8],
    write_out: abi::WriteBytesFn,
    write_ctx: *mut c_void,
}

impl<'a> HookCtx<'a> {
    /// Current payload bytes entering this handler.
    pub fn data(&self) -> &'a [u8] {
        self.input
    }

    /// Replaces the payload bytes flowing out of this handler.
    pub fn set(&mut self, bytes: &[u8]) {
        unsafe { (self.write_out)(self.write_ctx, bytes.as_ptr(), bytes.len()) };
    }
}

/// Result of running a [`Hook`] chain.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HookOutcome {
    /// Plugin ID that returned [`Flow::Stop`], or `None` if all handlers returned `Continue`.
    pub stopped_by: Option<u32>,
    /// `true` if any handler called `ctx.set(...)`.
    pub modified: bool,
}

struct FixedSink<'a> {
    buf: &'a mut [u8],
    len: &'a mut usize,
}

unsafe extern "C" fn write_to_fixed(ctx: *mut c_void, data: *const u8, len: usize) {
    let sink = &mut *(ctx as *mut FixedSink<'_>);
    let n = len.min(sink.buf.len());
    std::ptr::copy_nonoverlapping(data, sink.buf.as_mut_ptr(), n);
    *sink.len = n;
}

#[derive(Clone, Copy)]
pub struct Hook(H);

impl Hook {
    /// Attaches a handler to this hook chain (ordered by `srs.toml` priority & load order).
    pub fn attach<F>(&self, f: F) -> Result<()>
    where
        F: Fn(&mut HookCtx<'_>) -> Flow + Send + Sync + 'static,
    {
        unsafe extern "C" fn call<F: Fn(&mut HookCtx<'_>) -> Flow>(
            ctx: *mut c_void,
            input: *const u8,
            input_len: usize,
            write_out: abi::WriteBytesFn,
            write_ctx: *mut c_void,
        ) -> i32 {
            let mut hctx = HookCtx {
                input: slice(input, input_len),
                write_out,
                write_ctx,
            };
            (*(ctx as *const F))(&mut hctx) as i32
        }
        let attach = self.0.api().hook_attach;
        match unsafe { attach(self.0 .0, Some(call::<F>), leak(f)) } {
            hr if hr < 0 => err("failed to attach hook handler"),
            _ => Ok(()),
        }
    }

    /// Lock-free check: returns `true` when no handlers are attached.
    pub fn is_empty(&self) -> bool {
        unsafe { (self.0.api().hook_is_empty)(self.0 .0) != 0 }
    }

    /// Runs the hook chain in-place on a fixed stack buffer (zero heap allocations for `len <= 128`).
    pub fn run_in_place(&self, buf: &mut [u8], len: &mut usize) -> HookOutcome {
        let mut provider = 0u32;
        let in_len = (*len).min(buf.len());
        let mut sink = FixedSink { buf, len };
        let flags = unsafe {
            (self.0.api().hook_run)(
                self.0 .0,
                sink.buf.as_ptr(),
                in_len,
                &mut provider,
                write_to_fixed,
                &mut sink as *mut FixedSink<'_> as *mut c_void,
            )
        };
        HookOutcome {
            stopped_by: (flags & abi::HOOK_OUT_STOPPED != 0).then_some(provider),
            modified: flags & abi::HOOK_OUT_MODIFIED != 0,
        }
    }

    /// Runs the hook chain and returns `(outcome, output_bytes)`.
    pub fn run(&self, input: &[u8]) -> (HookOutcome, Vec<u8>) {
        let mut provider = 0u32;
        let mut out = Vec::new();
        let flags = unsafe {
            (self.0.api().hook_run)(
                self.0 .0,
                input.as_ptr(),
                input.len(),
                &mut provider,
                write_to_vec,
                &mut out as *mut Vec<u8> as *mut c_void,
            )
        };
        let outcome = HookOutcome {
            stopped_by: (flags & abi::HOOK_OUT_STOPPED != 0).then_some(provider),
            modified: flags & abi::HOOK_OUT_MODIFIED != 0,
        };
        (outcome, out)
    }

    /// Invokes only handlers registered by `provider` (for stateful follow-up routing).
    pub fn call_provider(&self, provider: u32, input: &[u8]) -> (HookOutcome, Vec<u8>) {
        let mut out = Vec::new();
        let flags = unsafe {
            (self.0.api().hook_call_provider)(
                self.0 .0,
                provider,
                input.as_ptr(),
                input.len(),
                write_to_vec,
                &mut out as *mut Vec<u8> as *mut c_void,
            )
        };
        let outcome = HookOutcome {
            stopped_by: (flags & abi::HOOK_OUT_STOPPED != 0).then_some(provider),
            modified: flags & abi::HOOK_OUT_MODIFIED != 0,
        };
        (outcome, out)
    }
}

/// A command from the game. Framing, escaping and checksums are already handled.
pub struct Request<'a> {
    pub opcode: u32,
    /// LED board index; 0 for everything else.
    pub unit: u32,
    pub data: &'a [u8],
    raw: &'a mut CCommand,
}

impl Request<'_> {
    /// Appends to the reply. What does not fit is cut off.
    pub fn reply(&mut self, data: &[u8]) {
        self.raw.handled = 1;
        let n = data.len().min(self.capacity());
        unsafe {
            let end = self.raw.out.add(self.raw.out_len);
            std::ptr::copy_nonoverlapping(data.as_ptr(), end, n);
        }
        self.raw.out_len += n;
    }

    /// Bytes written to the reply so far.
    pub fn out(&self) -> &[u8] {
        unsafe { slice(self.raw.out, self.raw.out_len) }
    }

    /// Mutable view of the bytes written to the reply so far (e.g. to tweak after `fallback()`).
    pub fn out_mut(&mut self) -> &mut [u8] {
        self.raw.handled = 1;
        match self.raw.out.is_null() || self.raw.out_len == 0 {
            true => &mut [],
            false => unsafe { std::slice::from_raw_parts_mut(self.raw.out, self.raw.out_len) },
        }
    }

    /// Clears any reply bytes written so far.
    pub fn clear_reply(&mut self) {
        self.raw.out_len = 0;
    }

    /// How much more fits into the reply.
    pub fn capacity(&self) -> usize {
        self.raw.out_cap - self.raw.out_len
    }

    /// Protocol status byte (serial devices) or Win32 error code (IOCTL devices).
    pub fn status(&self) -> u32 {
        self.raw.status
    }

    /// Protocol status byte of the reply (nfc, led15070) or Win32 error code (nusec, hwmon).
    pub fn set_status(&mut self, status: impl Into<u32>) {
        self.raw.handled = 1;
        self.raw.status = status.into();
    }

    /// Whether to reply at all. Preset to what the hardware does.
    pub fn set_reply(&mut self, reply: bool) {
        self.raw.handled = 1;
        self.raw.reply = reply as u32;
    }

    /// Whether a command handler has handled this command.
    pub fn handled(&self) -> bool {
        self.raw.handled != 0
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
/// Handle to the `devices` service (cabinet device registry & alias resolver).
///
/// Plugins that need raw OS devices (for `claim` or direct-command IOCTLs) declare
/// `reg.uses_as::<Devices>()` and look up devices through [`Devices::get`].
pub struct Devices {
    iface: Interface,
    resolve: Option<Hook>,
}

impl Import for Devices {
    const INTERFACE: &'static str = "devices";

    fn new(iface: Interface) -> Result<Self> {
        let resolve = iface.hook("resolve").ok();
        Ok(Self { iface, resolve })
    }
}

impl Devices {
    /// Looks up a cabinet device (e.g. `"nfc"`, `"io4"`, `"nusec"`, or an unused `"com7"`).
    /// Runs `devices`'s `Hook("resolve")` first so plugins can alias names or create ports on demand.
    pub fn get(&self, name: &str) -> Result<Device> {
        let resolved = match &self.resolve {
            Some(hook) => {
                let (_outcome, out) = hook.run(name.as_bytes());
                match std::str::from_utf8(&out) {
                    Ok(s) if !s.is_empty() => s.to_string(),
                    _ => name.to_string(),
                }
            }
            None => name.to_string(),
        };
        let c_name = c_str(&resolved);
        let handle = unsafe { (self.iface.0.api().get_device)(self.iface.0 .0, c_name.as_ptr()) };
        H::check(handle, format!("device '{name}'")).map(Device)
    }

    /// Attaches a custom device-name resolver ahead of built-in `devices`.
    pub fn on_resolve<F>(&self, f: F) -> Result<()>
    where
        F: Fn(&mut HookCtx<'_>) -> Flow + Send + Sync + 'static,
    {
        self.iface.hook("resolve")?.attach(f)
    }

    /// Raw [`Interface`] handle for the `devices` service.
    pub fn interface(&self) -> &Interface {
        &self.iface
    }
}

/// Raw OS transport description passed to [`Host::register_transport`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Transport {
    Virtual,
    Serial { port: u32, baud_rate: u32, throttle_async_read: bool },
    Hid { path: String },
    Ioctl { path: String },
    Net,
}

/// Result of dispatching a command through a [`CommandChannel`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DispatchResult {
    pub handled: bool,
    pub status: u32,
    pub reply: bool,
    pub out_len: usize,
}

/// First-class command/reply pipeline exposed on a service (e.g. `protocol.nfc`'s `"commands"`).
#[derive(Clone, Copy)]
pub struct CommandChannel(H);

impl CommandChannel {
    pub fn set_command_name(&self, opcode: u32, name: &str) {
        let c_name = c_str(name);
        unsafe { (self.0.api().set_command_name)(self.0 .0, opcode, c_name.as_ptr()) }
    }

    pub fn set_command_names(&self, names: &[(u32, &str)]) {
        for &(op, name) in names {
            self.set_command_name(op, name);
        }
    }

    fn attach_hook<F>(&self, which: u8, f: F) -> Result<()>
    where
        F: Fn(&mut Request<'_>) -> Flow + Send + Sync + 'static,
    {
        unsafe extern "C" fn call<F: Fn(&mut Request<'_>) -> Flow>(
            ctx: *mut c_void,
            cmd: *mut CCommand,
        ) -> i32 {
            let raw = &mut *cmd;
            let mut request = Request {
                opcode: raw.opcode,
                unit: raw.unit,
                data: slice(raw.data, raw.len),
                raw,
            };
            match (*(ctx as *const F))(&mut request) {
                Flow::Continue => abi::HOOK_CONTINUE,
                Flow::Stop => abi::HOOK_STOP,
            }
        }
        let channel_hook = self.0.api().channel_hook;
        match unsafe { channel_hook(self.0 .0, which, Some(call::<F>), leak(f)) } {
            hr if hr < 0 => err("failed to attach command channel hook"),
            _ => Ok(()),
        }
    }

    pub fn on_command<F>(&self, f: F) -> Result<()>
    where
        F: Fn(&mut Request<'_>) -> Flow + Send + Sync + 'static,
    {
        self.attach_hook(abi::DEV_HOOK_COMMAND, f)
    }

    pub fn on_reply<F>(&self, f: F) -> Result<()>
    where
        F: Fn(&mut Request<'_>) -> Flow + Send + Sync + 'static,
    {
        self.attach_hook(abi::DEV_HOOK_REPLY, f)
    }

    pub fn command_event(&self) -> Result<Event> {
        let handle = unsafe { (self.0.api().channel_event)(self.0 .0) };
        H::check(handle, "command channel event").map(Event)
    }

    pub fn dispatch_into(
        &self,
        unit: u32,
        opcode: u32,
        data: &[u8],
        out: &mut [u8],
        preset_status: u32,
        preset_reply: bool,
    ) -> DispatchResult {
        let mut raw = CCommand {
            struct_size: std::mem::size_of::<CCommand>() as u32,
            opcode,
            unit,
            status: preset_status,
            reply: preset_reply as u32,
            handled: 0,
            data: data.as_ptr(),
            len: data.len(),
            out: out.as_mut_ptr(),
            out_cap: out.len(),
            out_len: 0,
        };
        let handled = unsafe { (self.0.api().channel_dispatch)(self.0 .0, &mut raw) != 0 };
        DispatchResult {
            handled,
            status: raw.status,
            reply: raw.reply != 0,
            out_len: raw.out_len.min(out.len()),
        }
    }
}

/// Handle to a `protocol.<dev>` service wrapping its `"commands"` [`CommandChannel`].
#[derive(Clone, Copy)]
pub struct Protocol {
    iface: Interface,
    commands: CommandChannel,
}

impl Protocol {
    pub fn new(iface: Interface) -> Result<Self> {
        let commands = iface.command_channel("commands")?;
        Ok(Self { iface, commands })
    }

    pub fn channel(&self) -> CommandChannel {
        self.commands
    }

    pub fn on_command<F>(&self, f: F) -> Result<()>
    where
        F: Fn(&mut Request<'_>) -> Flow + Send + Sync + 'static,
    {
        self.commands.on_command(f)
    }

    pub fn on_reply<F>(&self, f: F) -> Result<()>
    where
        F: Fn(&mut Request<'_>) -> Flow + Send + Sync + 'static,
    {
        self.commands.on_reply(f)
    }

    pub fn command_event(&self) -> Result<Event> {
        self.commands.command_event()
    }

    pub fn interface(&self) -> &Interface {
        &self.iface
    }
}

/// Handle to a raw OS transport device (`Serial`, `Hid`, `Ioctl`, `Net`).
#[derive(Clone, Copy)]
pub struct Device(H);

impl Device {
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

/// Runs a plugin's `register` callback against the host-provided [`CRegistrar`].
///
/// # Safety
/// `reg` must be the valid pointer passed to `srs_plugin_register`.
pub unsafe fn run_register(
    reg: *mut CRegistrar,
    default_version: &str,
    register: impl FnOnce(&mut Registrar<'_>),
) -> HResult {
    if reg.is_null() {
        return abi::E_FAIL;
    }
    if (*reg).abi_version < abi::ABI_VERSION {
        return abi::E_NOTIMPL;
    }
    let mut registrar = Registrar(&mut *reg);
    if !default_version.is_empty() {
        registrar.version(default_version);
    }
    register(&mut registrar);
    abi::S_OK
}

/// Exports `srs_plugin_register` for a `cdylib` plugin.
///
/// ```ignore
/// srs_plugin::export!(register);
///
/// fn register(reg: &mut srs_plugin::Registrar) {
///     reg.name("hinata");
///     let nfc = reg.uses_as::<srs_plugin::builtin::Nfc>();
///     reg.on_init(move |host| {
///         let nfc = nfc.get(&host)?;
///         Ok(())
///     });
/// }
/// ```
#[macro_export]
macro_rules! export {
    ($register:path) => {
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn srs_plugin_register(
            reg: *mut $crate::abi::CRegistrar,
        ) -> $crate::abi::HResult {
            unsafe { $crate::run_register(reg, env!("CARGO_PKG_VERSION"), $register) }
        }
    };
}
