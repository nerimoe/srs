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
//!
//!     reg.on_init(move |host| {
//!         // [plugin.example] in srs.toml via Service("config")
//!         let cfg = cfg.get(&host)?.plugin(host.name());
//!         let port = cfg.string("port", "COM5");
//!
//!         // Resolve the declared service token
//!         let nfc = nfc.get(&host)?;
//!         nfc.on_led_changed(|r, g, b| println!("{r} {g} {b}"))?;
//!         host.spawn("reader", move |stop| {
//!             println!("waiting for cards on {port}");
//!             while stop.sleep(std::time::Duration::from_millis(50)) {
//!                 nfc.set_card(None);
//!             }
//!         })?;
//!
//!         // Protocol hook: patch or intercept commands using Flow::Continue / Flow::Stop
//!         srs_plugin::Protocol::new(nfc.interface)?.on_reply(|cmd| {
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
//! What a plugin registers is undone when it stops, so it can be stopped and started at any time.
//! Threads have to be started with [`Host::spawn`] for that; everything else goes into
//! [`Host::on_stop`].
//!
//! The game waits for `init` and for command handlers, so keep them short. Subscribers and
//! inputs run on a thread of the plugin's own.

pub mod abi;
pub mod builtin;
pub mod games;

use std::any::Any;
use std::ffi::{c_char, c_void, CStr, CString};
use std::fmt::Display;
use std::marker::PhantomData;
use std::panic::{catch_unwind, resume_unwind, AssertUnwindSafe};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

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

    fn log(&self, message: impl Display) {
        let message = c_str(&message.to_string());
        unsafe { (self.api().log)(self.0, message.as_ptr()) }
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

/// Something srs calls, and the handle it was registered with.
struct Callback<F> {
    f: F,
    owner: H,
    panicked: AtomicBool,
}

/// Registered callbacks live until the plugin has stopped.
fn leak<F>(owner: H, f: F) -> *mut c_void {
    let callback = Callback { f, owner, panicked: AtomicBool::new(false) };
    let ctx = Box::into_raw(Box::new(callback));
    unsafe extern "C" fn free<F>(ctx: *mut c_void) -> HResult {
        let callback = Box::from_raw(ctx as *mut Callback<F>);
        // Whatever it has captured may panic on drop.
        match catch_unwind(AssertUnwindSafe(|| drop(callback))) {
            Ok(()) => abi::S_OK,
            Err(_) => abi::E_FAIL,
        }
    }
    unsafe { (owner.api().on_stop)(owner.0, Some(free::<F>), ctx.cast()) };
    ctx.cast()
}

/// Runs a callback made by [`leak`]. A panic must not get into srs, as it would end srs and the
/// game. It is logged (once per callback) and `fallback` returned instead.
unsafe fn guard<F, R>(ctx: *mut c_void, fallback: R, run: impl FnOnce(&F) -> R) -> R {
    let callback = &*(ctx as *const Callback<F>);
    match catch_unwind(AssertUnwindSafe(|| run(&callback.f))) {
        Ok(result) => result,
        Err(panic) => {
            if !callback.panicked.swap(true, Ordering::Relaxed) {
                callback.owner.log(format!("a callback panicked: {}", panic_message(&*panic)));
            }
            fallback
        }
    }
}

fn panic_message(panic: &(dyn Any + Send)) -> &str {
    let text = panic.downcast_ref::<String>().map(String::as_str);
    text.or_else(|| panic.downcast_ref::<&str>().copied()).unwrap_or("unknown reason")
}

/// For callbacks that only run during a call into srs: carries a panic across it.
struct Visitor<F> {
    f: F,
    panic: Option<Box<dyn Any + Send>>,
}

impl<F> Visitor<F> {
    fn new(f: F) -> Self {
        Self { f, panic: None }
    }

    fn visit(&mut self, run: impl FnOnce(&mut F)) {
        if self.panic.is_none() {
            self.panic = catch_unwind(AssertUnwindSafe(|| run(&mut self.f))).err();
        }
    }

    fn finish(self) {
        if let Some(panic) = self.panic {
            resume_unwind(panic);
        }
    }
}

unsafe extern "C" fn call_data<F: Fn(&[u8])>(ctx: *mut c_void, data: *const u8, len: usize) {
    guard(ctx, (), |f: &F| f(slice(data, len)))
}

unsafe extern "C" fn call_sourced_data<F: Fn(u32, &[u8])>(
    ctx: *mut c_void,
    sender: u32,
    data: *const u8,
    len: usize,
) {
    guard(ctx, (), |f: &F| f(sender, slice(data, len)))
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
    /// `host` must be what the `init` callback was called with.
    pub unsafe fn from_raw(host: *mut Handle) -> Self {
        Self(H(host))
    }

    pub fn log(&self, message: impl Display) {
        self.0.log(message)
    }

    /// Runs `f` when the plugin stops, once nothing calls into it any more. The last one added runs
    /// first. What the plugin has registered, and threads of [`Self::spawn`], need no cleanup.
    pub fn on_stop(&self, f: impl FnOnce() + Send + 'static) {
        self.on_stop_checked(move || {
            f();
            true
        });
    }

    fn on_stop_checked<F: FnOnce() -> bool + Send + 'static>(&self, f: F) {
        struct Cleanup<F>(F, H);
        unsafe extern "C" fn run<F: FnOnce() -> bool>(ctx: *mut c_void) -> HResult {
            let Cleanup(f, owner) = *Box::from_raw(ctx as *mut Cleanup<F>);
            match catch_unwind(AssertUnwindSafe(f)) {
                Ok(true) => abi::S_OK,
                Ok(false) => abi::E_FAIL,
                Err(panic) => {
                    owner.log(format!("it panicked while stopping: {}", panic_message(&*panic)));
                    abi::E_FAIL
                }
            }
        }
        let ctx = Box::into_raw(Box::new(Cleanup(f, self.0)));
        let added = unsafe { (self.0.api().on_stop)(self.0 .0, Some(run::<F>), ctx.cast()) };
        if added < 0 {
            // Too late, so there is nothing to wait for.
            unsafe { run::<F>(ctx.cast()) };
        }
    }

    /// Runs `f` whenever the services are there, for those that the plugin can do without. When one
    /// of them goes away, everything `f` has registered is undone, and it runs again once they are
    /// back.
    ///
    /// `f` gets a [`Host`] and services of its own. Use these rather than those from outside, or what
    /// you register stays.
    ///
    /// ```ignore
    /// host.when(|_, nfc: Nfc| nfc.on_led_changed(show))?;
    /// host.when(|host, (mai2, io4): (Mai2, Io4)| watch(host, mai2, io4))?;
    /// ```
    pub fn when<U: Uses>(
        &self,
        f: impl Fn(Host, U) -> Result<()> + Send + Sync + 'static,
    ) -> Result<()> {
        self.when_names(&U::names(), move |host| f(host, U::get(&host, 1)?))
    }

    /// Same as [`Self::when`], for a service without a type of its own.
    pub fn when_service(
        &self,
        name: &str,
        f: impl Fn(Host, Interface) -> Result<()> + Send + Sync + 'static,
    ) -> Result<()> {
        self.when_names(&[name], move |host| f(host, host.resolve(ServiceHandle(1))?))
    }

    fn when_names<F>(&self, names: &[&str], f: F) -> Result<()>
    where
        F: Fn(Host) -> Result<()> + Send + Sync + 'static,
    {
        unsafe extern "C" fn start<F: Fn(Host) -> Result<()>>(
            ctx: *mut c_void,
            host: *mut Handle,
        ) -> HResult {
            run_init(host, &(*(ctx as *const Callback<F>)).f)
        }
        let names: Vec<CString> = names.iter().map(|name| c_str(name)).collect();
        let names: Vec<*const c_char> = names.iter().map(|name| name.as_ptr()).collect();
        let when = self.0.api().when;
        match unsafe {
            when(self.0 .0, names.as_ptr(), names.len(), Some(start::<F>), leak(self.0, f))
        } {
            hr if hr < 0 => err("it is too late for `when`"),
            _ => Ok(()),
        }
    }

    /// Starts a thread of the plugin. It has to return soon after `stop` says so, which is what
    /// makes it possible to stop and update the plugin while the game runs. So don't use
    /// `std::thread::spawn`.
    ///
    /// ```ignore
    /// host.spawn("poll", move |stop| {
    ///     while stop.sleep(Duration::from_millis(2)) {
    ///         button.set(read());
    ///     }
    /// })?;
    /// ```
    pub fn spawn(&self, name: &str, f: impl FnOnce(Stop) + Send + 'static) -> Result<()> {
        let (host, name) = (*self, name.to_string());
        let stop = Stop(Arc::default());
        let signal = stop.clone();
        let label = format!("{}-{name}", self.name());
        let thread = std::thread::Builder::new().name(label).spawn(move || {
            if let Err(panic) = catch_unwind(AssertUnwindSafe(|| f(stop))) {
                host.log(format!("a thread panicked: {}", panic_message(&*panic)));
            }
        })?;
        self.on_stop_checked(move || {
            signal.set();
            let deadline = Instant::now() + THREAD_TIMEOUT;
            while !thread.is_finished() {
                if Instant::now() > deadline {
                    host.log(format!("thread '{name}' does not stop"));
                    return false;
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            thread.join().is_ok()
        });
        Ok(())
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
            match guard(ctx, false, |f: &F| f(&File(&*file), &mut registrar)) {
                true => abi::S_OK,
                false => abi::S_FALSE,
            }
        }
        match unsafe { (self.0.api().add_loader)(self.0 .0, Some(call::<F>), leak(self.0, f)) } {
            hr if hr < 0 => err("cannot add a loader"),
            _ => Ok(()),
        }
    }
}

/// How long a thread may take to notice that it has to stop.
const THREAD_TIMEOUT: Duration = Duration::from_secs(5);

/// Tells a thread of [`Host::spawn`] when to return.
#[derive(Clone)]
pub struct Stop(Arc<(Mutex<bool>, Condvar)>);

impl Stop {
    fn set(&self) {
        *self.0 .0.lock().unwrap() = true;
        self.0 .1.notify_all();
    }

    pub fn is_set(&self) -> bool {
        *self.0 .0.lock().unwrap()
    }

    /// Waits. Returns false, possibly early, if it is time to return.
    pub fn sleep(&self, duration: Duration) -> bool {
        let set = self.0 .0.lock().unwrap();
        !*self.0 .1.wait_timeout_while(set, duration, |set| !*set).unwrap().0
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

type Init = Box<dyn Fn(Host) -> Result<()> + Send + Sync>;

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

    /// Declares that the plugin cannot be stopped before srs ends, because it cannot start over,
    /// e.g. as it has global state. Such a plugin cannot use services except in [`Host::when`].
    pub fn resident(&mut self) -> &mut Self {
        unsafe { (self.0.set_resident)(self.0.ctx) };
        self
    }

    /// Sets the `init` callback that runs once all declared dependencies are available. It runs
    /// again if the plugin is started again after it was stopped.
    pub fn on_init<F>(&mut self, init: F)
    where
        F: Fn(Host) -> Result<()> + Send + Sync + 'static,
    {
        unsafe extern "C" fn start(ctx: *mut c_void, host: *mut Handle) -> HResult {
            run_init(host, &*(ctx as *const Init))
        }
        let boxed: Init = Box::new(init);
        unsafe { (self.0.set_init)(self.0.ctx, Some(start), Box::into_raw(Box::new(boxed)).cast()) };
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

/// Wire tags for `Service("config")`'s `get` hook: one byte (0/1), 8 bytes LE, UTF-8, and for
/// lists each item as `u32` LE length and tagged value.
pub const CONFIG_TAG_BOOL: u8 = 1;
pub const CONFIG_TAG_INT: u8 = 2;
pub const CONFIG_TAG_STR: u8 = 3;
pub const CONFIG_TAG_LIST: u8 = 4;

/// Typed wrapper for `Service("config")`.
///
/// Declare via `let cfg = reg.uses_as::<Config>();` in `register` and resolve via `cfg.get(&host)?`.
#[derive(Clone)]
pub struct Config {
    interface: Interface,
    get: Hook,
    default: Option<Hook>,
    prefix: String,
    hidden: bool,
}

impl Import for Config {
    const INTERFACE: &'static str = "config";

    fn new(interface: Interface) -> Result<Self> {
        Ok(Self {
            interface,
            get: interface.hook("get")?,
            // Other providers may not care about defaults.
            default: if interface.has("default") { interface.hook("default").ok() } else { None },
            prefix: String::new(),
            hidden: false,
        })
    }
}

impl Config {
    /// Scopes reads to `[plugin.<name>]`, e.g. `cfg.plugin(host.name())`.
    pub fn plugin(&self, name: &str) -> Self {
        Self {
            interface: self.interface,
            get: self.get,
            default: self.default,
            prefix: format!("plugin.{name}."),
            hidden: self.hidden,
        }
    }

    /// Scopes reads to a nested table, e.g. `cfg.plugin(host.name()).section("keyboard")`.
    pub fn section(&self, name: &str) -> Self {
        Self {
            interface: self.interface,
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
            interface: self.interface,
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

    /// The settings in this section that are set, e.g. `port` or `keyboard.enable`.
    pub fn keys(&self) -> Vec<String> {
        let Ok(hook) = self.interface.hook("keys") else {
            return Vec::new();
        };
        let (_, data) = hook.run(format!("{}\n", self.prefix).as_bytes());
        let text = String::from_utf8_lossy(&data);
        let keys = text.lines().skip(1).filter_map(|key| key.strip_prefix(&self.prefix));
        let mut keys: Vec<String> = keys.filter(|k| !k.is_empty()).map(String::from).collect();
        keys.sort();
        keys.dedup();
        keys
    }

    /// A setting of the wrong type is as good as none, but the user should know.
    fn read<T>(&self, key: &str, wanted: &str, parse: fn(&[u8]) -> Option<T>) -> Read<T> {
        let Some(data) = self.query(key) else {
            return Read::Missing;
        };
        match parse(&data) {
            Some(value) => Read::Value(value),
            None => {
                self.get.0.log(format!("{}{key} in the config should be {wanted}", self.prefix));
                Read::Invalid
            }
        }
    }

    fn read_bool(&self, key: &str) -> Read<bool> {
        self.read(key, "true or false", |data| match *data {
            [CONFIG_TAG_BOOL, b] => Some(b != 0),
            _ => None,
        })
    }

    fn read_int(&self, key: &str) -> Read<i64> {
        self.read(key, "a number", |data| match data {
            [CONFIG_TAG_INT, rest @ ..] => rest.try_into().ok().map(i64::from_le_bytes),
            _ => None,
        })
    }

    fn read_string(&self, key: &str) -> Read<String> {
        self.read(key, "a text in quotes", |data| match data {
            [CONFIG_TAG_STR, rest @ ..] => String::from_utf8(rest.to_vec()).ok(),
            _ => None,
        })
    }

    fn or_default<T>(&self, key: &str, read: Read<T>, default: T, tag: u8, bytes: &[u8]) -> T {
        match read {
            Read::Value(value) => value,
            Read::Invalid => default,
            Read::Missing => {
                self.report_default(key, tag, bytes);
                default
            }
        }
    }

    pub fn bool(&self, key: &str, default: bool) -> bool {
        self.or_default(key, self.read_bool(key), default, CONFIG_TAG_BOOL, &[default as u8])
    }

    pub fn int(&self, key: &str, default: i64) -> i64 {
        self.or_default(key, self.read_int(key), default, CONFIG_TAG_INT, &default.to_le_bytes())
    }

    pub fn string(&self, key: &str, default: &str) -> String {
        let read = self.read_string(key);
        self.or_default(key, read, default.to_string(), CONFIG_TAG_STR, default.as_bytes())
    }

    /// `None` if it is not set.
    pub fn opt_bool(&self, key: &str) -> Option<bool> {
        self.read_bool(key).value()
    }

    /// `None` if it is not set.
    pub fn opt_int(&self, key: &str) -> Option<i64> {
        self.read_int(key).value()
    }

    /// `None` if it is not set.
    pub fn opt_string(&self, key: &str) -> Option<String> {
        self.read_string(key).value()
    }
}

enum Read<T> {
    Value(T),
    Invalid,
    Missing,
}

impl<T> Read<T> {
    fn value(self) -> Option<T> {
        match self {
            Self::Value(value) => Some(value),
            _ => None,
        }
    }
}

/// A typed global service wrapper. Plugin authors can publish one for their own service.
pub trait Import: Sized {
    const INTERFACE: &'static str;
    fn new(interface: Interface) -> Result<Self>;
}

/// One or more services, as [`Host::when`] takes them.
pub trait Uses: Sized {
    fn names() -> Vec<&'static str>;
    #[doc(hidden)]
    fn get(host: &Host, token: u32) -> Result<Self>;
}

impl<T: Import> Uses for T {
    fn names() -> Vec<&'static str> {
        vec![T::INTERFACE]
    }
    fn get(host: &Host, token: u32) -> Result<Self> {
        T::new(host.resolve(ServiceHandle(token))?)
    }
}

macro_rules! uses_tuple {
    ($($t:ident $i:literal),+) => {
        impl<$($t: Import),+> Uses for ($($t,)+) {
            fn names() -> Vec<&'static str> {
                vec![$($t::INTERFACE),+]
            }
            fn get(host: &Host, token: u32) -> Result<Self> {
                Ok(($($t::new(host.resolve(ServiceHandle(token + $i))?)?,)+))
            }
        }
    };
}
uses_tuple!(A 0, B 1);
uses_tuple!(A 0, B 1, C 2);
uses_tuple!(A 0, B 1, C 2, D 3);

/// A service or interface offered by a plugin.
#[derive(Clone, Copy)]
pub struct Interface(H);

impl Interface {
    /// Whether the service has a state, input, event, hook or command channel of that name.
    pub fn has(&self, name: &str) -> bool {
        let c_name = c_str(name);
        unsafe { (self.0.api().has_member)(self.0 .0, c_name.as_ptr()) != 0 }
    }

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
        match unsafe { subscribe(self.0 .0, name.as_ptr(), Some(call_data::<F>), leak(self.0, f)) } {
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
            match guard(ctx, None, |f: &F| f(slice(data, len))) {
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
                leak(self.0, f),
            )
        };
        H::check(handle, format!("state '{name}'")).map(State)
    }

    /// Messages others send to this plugin.
    pub fn input<F: Fn(&[u8]) + Send + Sync + 'static>(&self, name: &str, f: F) -> Result<()> {
        let c_name = c_str(&name);
        let on_input = self.0.api().on_input;
        match unsafe { on_input(self.0 .0, c_name.as_ptr(), Some(call_data::<F>), leak(self.0, f)) } {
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
    pub fn for_each(&self, f: impl FnMut(&[u8])) {
        unsafe extern "C" fn call<F: FnMut(&[u8])>(ctx: *mut c_void, data: *const u8, len: usize) {
            (*(ctx as *mut Visitor<F>)).visit(|f| f(slice(data, len)))
        }
        fn thunk<F: FnMut(&[u8])>(_: &Visitor<F>) -> abi::DataFn {
            call::<F>
        }
        let mut visitor = Visitor::new(f);
        let cb = thunk(&visitor);
        let ctx = &mut visitor as *mut _ as *mut c_void;
        unsafe { (self.0.api().state_for_each)(self.0 .0, Some(cb), ctx) }
        visitor.finish();
    }

    /// What all plugins have set, with `(plugin_id, rev, data)`, the one loaded last first.
    pub fn for_each_source(&self, f: impl FnMut(u32, u64, &[u8])) {
        unsafe extern "C" fn call<F: FnMut(u32, u64, &[u8])>(
            ctx: *mut c_void,
            source: u32,
            rev: u64,
            data: *const u8,
            len: usize,
        ) {
            (*(ctx as *mut Visitor<F>)).visit(|f| f(source, rev, slice(data, len)))
        }
        fn thunk<F: FnMut(u32, u64, &[u8])>(_: &Visitor<F>) -> abi::SourceDataFn {
            call::<F>
        }
        let mut visitor = Visitor::new(f);
        let cb = thunk(&visitor);
        let ctx = &mut visitor as *mut _ as *mut c_void;
        unsafe { (self.0.api().state_for_each_source)(self.0 .0, Some(cb), ctx) }
        visitor.finish();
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
        match unsafe { cb(self.0 .0, Some(call_sourced_data::<F>), leak(self.0, f)) } {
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
    /// Attaches a handler to this hook chain (external plugins before built-in ones, among
    /// them by file name with the last one first).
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
            guard(ctx, Flow::Continue, |f: &F| f(&mut hctx)) as i32
        }
        let attach = self.0.api().hook_attach;
        match unsafe { attach(self.0 .0, Some(call::<F>), leak(self.0, f)) } {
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

/// Handle to the `devices` service (cabinet device registry & alias resolver).
///
/// Plugins that need raw OS devices (for `claim` or direct-command IOCTLs) declare
/// `reg.uses_as::<Devices>()` and look up devices through [`Devices::get`].
#[derive(Clone, Copy)]
pub struct Devices {
    iface: Interface,
}

impl Import for Devices {
    const INTERFACE: &'static str = "devices";

    fn new(iface: Interface) -> Result<Self> {
        Ok(Self { iface })
    }
}

impl Devices {
    /// Looks up a cabinet device (e.g. `"nfc"`, `"io4"`, `"nusec"`, or an unused `"com7"`).
    /// This runs `devices`'s `Hook("resolve")` first, so plugins can alias names or create ports on demand.
    pub fn get(&self, name: &str) -> Result<Device> {
        let c_name = c_str(name);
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

/// First-class command/reply pipeline exposed on a service (e.g. `nfc`'s `"commands"`).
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
            guard(ctx, Flow::Continue, |f: &F| f(&mut request)) as i32
        }
        let channel_hook = self.0.api().channel_hook;
        match unsafe { channel_hook(self.0 .0, which, Some(call::<F>), leak(self.0, f)) } {
            hr if hr < 0 => err("failed to attach command channel hook"),
            _ => Ok(()),
        }
    }

    /// Answers commands instead of the plugins that come later. `Flow::Continue` means the command
    /// is not yours: anything written to the reply so far is thrown away. To change the reply of
    /// somebody else, use [`Self::on_reply`].
    pub fn on_command<F>(&self, f: F) -> Result<()>
    where
        F: Fn(&mut Request<'_>) -> Flow + Send + Sync + 'static,
    {
        self.attach_hook(abi::DEV_HOOK_COMMAND, f)
    }

    /// Changes replies once they are complete. `Flow::Continue` keeps the changes and lets the
    /// next plugin see them, `Flow::Stop` keeps them and skips the rest.

    pub fn on_reply<F>(&self, f: F) -> Result<()>
    where
        F: Fn(&mut Request<'_>) -> Flow + Send + Sync + 'static,
    {
        self.attach_hook(abi::DEV_HOOK_REPLY, f)
    }

    /// Every command along with its reply. [`CommandRecord`] reads the payload.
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

/// Payload of [`CommandChannel::command_event`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CommandRecord<'a> {
    pub opcode: u32,
    pub unit: u32,
    pub status: u32,
    /// Whether anything answered the command.
    pub handled: bool,
    pub request: &'a [u8],
    pub reply: &'a [u8],
}

impl<'a> CommandRecord<'a> {
    pub fn from_bytes(data: &'a [u8]) -> Option<Self> {
        let word = |at: usize| Some(u32::from_le_bytes(data.get(at..at + 4)?.try_into().ok()?));
        let request_len = u16::from_le_bytes(data.get(13..15)?.try_into().ok()?) as usize;
        let (request, reply) = data[15..].split_at_checked(request_len)?;
        Some(Self {
            opcode: word(0)?,
            unit: word(4)?,
            status: word(8)?,
            handled: data[12] != 0,
            request,
            reply,
        })
    }
}

/// Handle to a service wrapping its `"commands"` [`CommandChannel`].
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
            guard(ctx, abi::E_FAIL, |raw: &R| raw.on_open())
        }
        unsafe extern "C" fn close<R: RawDevice>(ctx: *mut c_void) {
            guard(ctx, (), |raw: &R| raw.on_close())
        }
        unsafe extern "C" fn write<R: RawDevice>(
            ctx: *mut c_void,
            data: *const u8,
            len: usize,
        ) -> HResult {
            guard(ctx, abi::E_FAIL, |raw: &R| raw.on_write(slice(data, len)))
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
            finish(guard(ctx, Err(abi::E_FAIL), |raw: &R| raw.on_read(out_slice(out, cap))), out_len)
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
            match guard(ctx, Some(Err(abi::E_FAIL)), |raw: &R| {
                raw.on_ioctl(code, slice(data, len), out_slice(out, cap))
            }) {
                Some(result) => finish(result, out_len),
                None => abi::S_FALSE,
            }
        }
        let raw = CRawDevice {
            struct_size: std::mem::size_of::<CRawDevice>() as u32,
            ctx: leak(self.0, raw),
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
/// `host` must be what the `init` callback was called with.
pub unsafe fn run_init(host: *mut Handle, init: impl FnOnce(Host) -> Result<()>) -> HResult {
    let host = Host::from_raw(host);
    let result = catch_unwind(AssertUnwindSafe(|| init(host)))
        .unwrap_or_else(|panic| err(format!("it panicked: {}", panic_message(&*panic))));
    match result {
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
    if (*reg).abi_version != abi::ABI_VERSION {
        return abi::E_NOTIMPL;
    }
    let mut registrar = Registrar(&mut *reg);
    if !default_version.is_empty() {
        registrar.version(default_version);
    }
    match catch_unwind(AssertUnwindSafe(|| register(&mut registrar))) {
        Ok(()) => abi::S_OK,
        Err(_) => abi::E_FAIL,
    }
}

/// Exports `srs_plugin_register` and `srs_plugin_abi` for a `cdylib` plugin.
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
        #[allow(non_upper_case_globals)]
        pub static srs_plugin_abi: u32 = $crate::abi::ABI_VERSION;

        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn srs_plugin_register(
            reg: *mut $crate::abi::CRegistrar,
        ) -> $crate::abi::HResult {
            unsafe { $crate::run_register(reg, env!("CARGO_PKG_VERSION"), $register) }
        }
    };
}
