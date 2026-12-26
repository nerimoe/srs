//! Write srs plugins in Rust. A plugin is a `cdylib`:
//!
//! ```no_run
//! use std::time::Duration;
//!
//! use srs_plugin::{config, export, service, Ctx, MergeMode, Plugin, Result};
//!
//! service! {
//!     pub struct MyReader("nfc");
//! }
//!
//! config! {
//!     /// What is in [example] of srs.toml
//!     struct Settings {
//!         /// Where the reader is connected
//!         port: String = "COM5",
//!     }
//! }
//!
//! struct Example;
//! export!(Example);
//!
//! impl Plugin for Example {
//!     const NAME: &'static str = "example";
//!     type Config = Settings;
//!     type Uses = MyReader;
//!
//!     fn start(ctx: Ctx, config: Settings, reader: MyReader) -> Result<Self> {
//!         // Subscribers run asynchronously on a thread of this plugin's own.
//!         reader.state("nfc.led.changed")?.subscribe(false, |u| {
//!             if let Some(&[r, g, b]) = u.data {
//!                 println!("{r} {g} {b}");
//!             }
//!         })?;
//!         ctx.spawn("reader", move |stop| {
//!             println!("waiting for cards on {}", config.port);
//!             while stop.sleep(Duration::from_millis(50)) {
//!                 let _ = reader.state("card").map(|s| s.set(&[0]));
//!             }
//!         })?;
//!         let _ = MergeMode::Highest;
//!         Ok(Self)
//!     }
//! }
//! # fn main() {}
//! ```
//!
//! Prefer asynchronous `State` services: they run on your plugin's own thread and cannot block
//! the game or other plugins. Use [`command`] (`Mux`, `Frame`) or [`device`] (`Devices`,
//! `RawDevice`) only when you need to answer protocol commands synchronously or replace a device at
//! the byte level. Typed wrappers for SEGA arcade devices and games live in `srs-sega`.
//!
//! What a plugin registers is undone when it stops, so it can be stopped and started at any time.
//! Threads have to be started with [`Ctx::spawn`] for that; everything else goes into the `Drop`
//! of the plugin, or into [`Ctx::on_stop`].

pub mod abi;
pub mod command;
pub mod control;
pub mod device;
pub mod game_files;
pub mod graph;
pub mod interface;
mod mux;
pub mod plugin;
pub mod settings;
pub mod srs;
pub mod text;
pub mod web;

pub use plugin::{Category, Plugin, Update};
pub use srs::{DipSwitch, Srs};

use std::any::Any;
use std::ffi::{c_char, c_void, CStr, CString};
use std::fmt::Display;
use std::panic::{catch_unwind, resume_unwind, AssertUnwindSafe};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use settings::{Setting, Settings};

use abi::{Api, CFile, CRegistrar, HResult, Handle};

/// Why a plugin cannot start. Anything that is an error converts into it.
#[derive(Debug)]
pub struct Error(pub String);

pub type Result<T> = std::result::Result<T, Error>;

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl<E: std::error::Error> From<E> for Error {
    fn from(e: E) -> Self {
        Self(e.to_string())
    }
}

pub(crate) fn err<T>(what: impl Display) -> Result<T> {
    Err(Error(what.to_string()))
}

pub(crate) fn c_str(text: &str) -> CString {
    CString::new(text.replace('\0', "")).unwrap_or_default()
}

/// Something srs gave us.
#[derive(Clone, Copy)]
#[repr(transparent)]
pub(crate) struct H(pub(crate) *mut Handle);
unsafe impl Send for H {}
unsafe impl Sync for H {}

impl H {
    pub(crate) fn api(&self) -> &'static Api {
        unsafe { &*(*self.0).api }
    }

    pub(crate) fn log(&self, message: impl Display) {
        let message = c_str(&message.to_string());
        unsafe { (self.api().log)(self.0, message.as_ptr()) }
    }

    pub(crate) fn check(handle: *mut Handle, what: impl Display) -> Result<Self> {
        match handle.is_null() {
            true => err(format!("{what} is not available")),
            false => Ok(Self(handle)),
        }
    }
}

pub(crate) unsafe fn slice<'a>(data: *const u8, len: usize) -> &'a [u8] {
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
pub(crate) fn leak<F>(owner: H, f: F) -> *mut c_void {
    let callback = Callback { f, owner, panicked: AtomicBool::new(false) };
    let user_data = Box::into_raw(Box::new(callback));
    unsafe extern "C" fn free<F>(user_data: *mut c_void) -> HResult {
        let callback = Box::from_raw(user_data as *mut Callback<F>);
        // Whatever it has captured may panic on drop.
        match catch_unwind(AssertUnwindSafe(|| drop(callback))) {
            Ok(()) => abi::S_OK,
            Err(_) => abi::E_FAIL,
        }
    }
    unsafe { (owner.api().on_stop)(owner.0, Some(free::<F>), user_data.cast()) };
    user_data.cast()
}

/// Runs a callback made by [`leak`]. A panic must not get into srs, as it would end srs and the
/// game. It is logged (once per callback) and `fallback` returned instead.
pub(crate) unsafe fn guard<F, R>(
    user_data: *mut c_void,
    fallback: R,
    run: impl FnOnce(&F) -> R,
) -> R {
    let callback = &*(user_data as *const Callback<F>);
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

pub(crate) fn panic_message(panic: &(dyn Any + Send)) -> &str {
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

unsafe extern "C" fn write_to_vec(user_data: *mut c_void, data: *const u8, len: usize) {
    let out = &mut *(user_data as *mut Vec<u8>);
    out.clear();
    out.extend_from_slice(slice(data, len));
}

/// Strategy used by the core to compute a state's merged `value` from its active sources.
///
/// Defaults to [`MergeMode::Highest`] when not overridden.
#[repr(u32)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum MergeMode {
    /// Highest-priority source by plugin startup order, then newest connection.
    #[default]
    Highest = abi::MERGE_HIGHEST,
    /// Bytewise bitwise OR across all active sources.
    Or = abi::MERGE_OR,
    /// Bytewise maximum across all active sources.
    Max = abi::MERGE_MAX,
    /// Source whose data changed most recently.
    Latest = abi::MERGE_LATEST,
    /// Text lines keyed by first whitespace-separated token, highest-priority source wins per key.
    Keyed = abi::MERGE_KEYED,
}

impl MergeMode {
    pub(crate) fn from_u32(v: u32) -> Self {
        match v {
            abi::MERGE_OR => Self::Or,
            abi::MERGE_MAX => Self::Max,
            abi::MERGE_LATEST => Self::Latest,
            abi::MERGE_KEYED => Self::Keyed,
            _ => Self::Highest,
        }
    }
}

/// Bit mapping between a reference state (`src_bit`) and its target state (`dst_bit`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BitMap {
    pub src_bit: u8,
    pub dst_bit: u8,
}

/// Declarative value transform applied by the core on a reference state.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum RefTransform {
    /// Pass bytes unchanged.
    #[default]
    Identity,
    /// Remap individual bits between little-endian bitmask buffers.
    BitRemap { src_len: u8, dst_len: u8, pairs: Vec<BitMap> },
    /// Signed `i16` LE <-> unsigned `u16` LE conversion (`(src as i32) * (-1 if invert) + offset`).
    IntConvert { offset: i32, invert: bool },
}

impl RefTransform {
    pub(crate) fn with_raw<R>(&self, f: impl FnOnce(*const abi::CTransform) -> R) -> R {
        match self {
            RefTransform::Identity => f(std::ptr::null()),
            RefTransform::BitRemap { src_len, dst_len, pairs } => {
                let c_pairs: Vec<abi::CBitMap> = pairs
                    .iter()
                    .map(|p| abi::CBitMap { src_bit: p.src_bit, dst_bit: p.dst_bit })
                    .collect();
                let raw = abi::CTransform {
                    struct_size: size_of::<abi::CTransform>() as u32,
                    kind: abi::TRANSFORM_BIT_REMAP,
                    src_len: *src_len as u32,
                    dst_len: *dst_len as u32,
                    invert: 0,
                    offset: 0,
                    pairs: c_pairs.as_ptr(),
                    pair_count: c_pairs.len(),
                };
                f(&raw)
            }
            RefTransform::IntConvert { offset, invert } => {
                let raw = abi::CTransform {
                    struct_size: size_of::<abi::CTransform>() as u32,
                    kind: abi::TRANSFORM_INT_CONVERT,
                    src_len: 0,
                    dst_len: 0,
                    invert: u32::from(*invert),
                    offset: *offset,
                    pairs: std::ptr::null(),
                    pair_count: 0,
                };
                f(&raw)
            }
        }
    }

    pub(crate) unsafe fn from_raw(ptr: *const abi::CTransform) -> Option<Self> {
        if ptr.is_null() {
            return None;
        }
        let raw = &*ptr;
        Some(match raw.kind {
            abi::TRANSFORM_BIT_REMAP => {
                let pairs = if raw.pairs.is_null() || raw.pair_count == 0 {
                    Vec::new()
                } else {
                    std::slice::from_raw_parts(raw.pairs, raw.pair_count)
                        .iter()
                        .map(|p| BitMap { src_bit: p.src_bit, dst_bit: p.dst_bit })
                        .collect()
                };
                RefTransform::BitRemap {
                    src_len: raw.src_len.min(u8::MAX as u32) as u8,
                    dst_len: raw.dst_len.min(u8::MAX as u32) as u8,
                    pairs,
                }
            }
            abi::TRANSFORM_INT_CONVERT => {
                RefTransform::IntConvert { offset: raw.offset, invert: raw.invert != 0 }
            }
            _ => RefTransform::Identity,
        })
    }
}

/// Active connection source entry on a [`State`].
pub struct StateSource<'a> {
    pub plugin_id: u32,
    pub plugin_name: &'a str,
    pub conn: u64,
    pub label: &'a str,
    pub rev: u64,
    pub changed_rev: u64,
    pub data: &'a [u8],
}

/// Asynchronous state change notification delivered to subscribers.
pub struct StateUpdate<'a> {
    /// The connection that set or released, identified as in [`StateSource`] and
    /// [`graph::ConnectionInfo`]: `conn` tells apart two connections of one plugin with the
    /// same label.
    pub plugin_id: u32,
    pub plugin_name: &'a str,
    pub conn: u64,
    pub label: &'a str,
    /// New source bytes (`None` if the connection was released or closed).
    pub data: Option<&'a [u8]>,
    /// Merged state value right after this update (`None` if no sources remain).
    pub value: Option<&'a [u8]>,
    /// `true` if the merged state `value` changed as a result of this update.
    pub changed: bool,
}

/// The plugin's view of srs.
#[derive(Clone, Copy)]
pub struct Ctx(H);

impl Ctx {
    /// # Safety
    /// `ctx` must be what the `init` callback was called with.
    pub unsafe fn from_raw(ctx: *mut Handle) -> Self {
        Self(H(ctx))
    }

    /// What [`Self::from_raw`] was made from, for a host.
    pub fn as_raw(&self) -> *mut Handle {
        self.0 .0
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

    pub(crate) fn on_stop_checked<F: FnOnce() -> bool + Send + 'static>(&self, f: F) {
        struct Cleanup<F>(F, H);
        unsafe extern "C" fn run<F: FnOnce() -> bool>(user_data: *mut c_void) -> HResult {
            let Cleanup(f, owner) = *Box::from_raw(user_data as *mut Cleanup<F>);
            match catch_unwind(AssertUnwindSafe(f)) {
                Ok(true) => abi::S_OK,
                Ok(false) => abi::E_FAIL,
                Err(panic) => {
                    owner.log(format!("it panicked while stopping: {}", panic_message(&*panic)));
                    abi::E_FAIL
                }
            }
        }
        let user_data = Box::into_raw(Box::new(Cleanup(f, self.0)));
        let added = unsafe { (self.0.api().on_stop)(self.0 .0, Some(run::<F>), user_data.cast()) };
        if added < 0 {
            // Too late, so there is nothing to wait for.
            unsafe { run::<F>(user_data.cast()) };
        }
    }

    /// Runs `f` whenever the services are there, for those that the plugin can do without. When one
    /// of them goes away, everything `f` has registered is undone, and it runs again once they are
    /// back.
    ///
    /// `f` gets a [`Ctx`] and services of its own. Use these rather than those from outside, or what
    /// you register stays.
    ///
    /// ```ignore
    /// ctx.when(|_, nfc: Nfc| nfc.on_led_changed(show))?;
    /// ctx.when(|ctx, (mai2, io4): (Mai2, Io4)| watch(ctx, mai2, io4))?;
    /// ```
    ///
    /// What `f` returns is kept until then, for the rest of the plugin to use:
    ///
    /// ```ignore
    /// let nfc = ctx.when(|_, nfc: Nfc| Ok(nfc))?;
    /// ctx.spawn("scan", move |stop| {
    ///     // ...
    ///     if let Some(nfc) = nfc.get() {
    ///         nfc.set_card(Some(card));
    ///     }
    /// })?;
    /// ```
    pub fn when<U: Uses, T: Send + 'static>(
        &self,
        f: impl Fn(Ctx, U) -> Result<T> + Send + Sync + 'static,
    ) -> Result<When<T>> {
        self.when_names(&U::names(), move |ctx| f(ctx, U::get(ctx)?))
    }

    /// Same as [`Self::when`], for a service without a type of its own.
    pub fn when_service<T: Send + 'static>(
        &self,
        name: &str,
        f: impl Fn(Ctx, Interface) -> Result<T> + Send + Sync + 'static,
    ) -> Result<When<T>> {
        let service = name.to_string();
        self.when_names(&[name], move |ctx| f(ctx, ctx.service(&service)?))
    }

    fn when_names<T: Send + 'static>(
        &self,
        names: &[&str],
        f: impl Fn(Ctx) -> Result<T> + Send + Sync + 'static,
    ) -> Result<When<T>> {
        let kept = When(Arc::new(Mutex::new(None)));
        let slot = kept.0.clone();
        self.when_started(names, move |ctx| {
            // The first one added runs last.
            let last = slot.clone();
            ctx.on_stop(move || {
                let value = last.lock().unwrap().take();
                drop(value);
            });
            let value = f(ctx)?;
            *slot.lock().unwrap() = Some(value);
            Ok(())
        })?;
        Ok(kept)
    }

    fn when_started<F>(&self, names: &[&str], f: F) -> Result<()>
    where
        F: Fn(Ctx) -> Result<()> + Send + Sync + 'static,
    {
        unsafe extern "C" fn start<F: Fn(Ctx) -> Result<()>>(
            user_data: *mut c_void,
            ctx: *mut Handle,
        ) -> HResult {
            run_init(ctx, &(*(user_data as *const Callback<F>)).f)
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
    /// ctx.spawn("poll", move |stop| {
    ///     while stop.sleep(Duration::from_millis(2)) {
    ///         button.set(read());
    ///     }
    /// })?;
    /// ```
    pub fn spawn(&self, name: &str, f: impl FnOnce(Stop) + Send + 'static) -> Result<()> {
        let (ctx, name) = (*self, name.to_string());
        let stop = Stop::new();
        let signal = stop.clone();
        let label = format!("{}-{name}", self.name());
        let thread = std::thread::Builder::new().name(label).spawn(move || {
            if let Err(panic) = catch_unwind(AssertUnwindSafe(|| f(stop))) {
                ctx.log(format!("a thread panicked: {}", panic_message(&*panic)));
            }
        })?;
        self.on_stop_checked(move || {
            signal.set();
            let deadline = Instant::now() + THREAD_TIMEOUT;
            while !thread.is_finished() {
                if Instant::now() > deadline {
                    ctx.log(format!("thread '{name}' does not stop"));
                    return false;
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            thread.join().is_ok()
        });
        Ok(())
    }

    /// If plugins are starting or stopping right now, waits until that is done. False if there is nothing
    /// to wait for, or if it takes too long. For those that offer a service and find nobody to turn to.
    pub fn wait_for_changes(&self, timeout: Duration) -> bool {
        let timeout = timeout.as_millis().try_into().unwrap_or(u32::MAX);
        unsafe { (self.0.api().wait_for_changes)(self.0 .0, timeout) != 0 }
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

    /// Opens a service that the plugin has declared to provide. One that it has declared with a
    /// name that ends in `.*`, such as `raw.*`, stands for any service of that beginning: the
    /// plugin opens those that it has while it runs, at any time, and takes them back with
    /// [`Export::withdraw`].
    pub fn provide(&self, name: &str) -> Result<Export> {
        let c_name = c_str(name);
        let raw = unsafe { (self.0.api().open_service)(self.0 .0, c_name.as_ptr()) };
        H::check(raw, format!("service '{name}'")).map(Export)
    }

    /// A service that the plugin has declared to use.
    pub fn service(&self, name: &str) -> Result<Interface> {
        let c_name = c_str(name);
        let raw = unsafe { (self.0.api().resolve_service)(self.0 .0, c_name.as_ptr()) };
        H::check(raw, format!("service '{name}'")).map(Interface)
    }

    /// Same as [`Self::service`], for those with a type of their own.
    pub fn service_as<T: Import>(&self) -> Result<T> {
        T::new(self.service(T::INTERFACE)?)
    }

    /// What is in the plugin's section of the config. [`Plugin::start`] gets it as a struct.
    pub fn settings(&self) -> Settings {
        Settings::of(*self)
    }

    /// Describes settings that the plugin only knows of while it runs, such as one for each thing
    /// that it finds: users read of them in the config as of those that it has registered, with
    /// their defaults. They take the place of those described this way before, and are forgotten
    /// when the plugin stops. What is checked and what [`Self::settings`] gives stay as
    /// registered, so register `*` to go with them, and fill in their defaults yourself.
    pub fn describe_settings(&self, settings: &[Setting]) -> Result<()> {
        let keys: Vec<CString> = settings.iter().map(|s| c_str(&s.key)).collect();
        let defaults: Vec<Option<Vec<u8>>> =
            settings.iter().map(|s| s.default.as_ref().map(|d| d.encode())).collect();
        let mut described = Vec::new();
        let mut words = Vec::new();
        for ((setting, key), default) in settings.iter().zip(&keys).zip(&defaults) {
            if setting.kind != settings::SECTION {
                described.push(abi::CSetting {
                    struct_size: size_of::<abi::CSetting>() as u32,
                    kind: setting.kind.into(),
                    flags: setting.about.flags(),
                    key: key.as_ptr(),
                    default_value: default.as_ref().map_or(std::ptr::null(), |d| d.as_ptr()),
                    default_len: default.as_ref().map_or(0, |d| d.len()),
                    min: setting.range.0,
                    max: setting.range.1,
                });
            }
            for text in &setting.about.texts {
                words.push((key, [&text.lang, &text.name, &text.doc].map(|t| c_str(t))));
            }
        }
        let texts: Vec<abi::CSettingText> = words
            .iter()
            .map(|(key, [lang, name, doc])| abi::CSettingText {
                struct_size: size_of::<abi::CSettingText>() as u32,
                key: key.as_ptr(),
                lang: lang.as_ptr(),
                name: name.as_ptr(),
                doc: doc.as_ptr(),
            })
            .collect();
        let describe = self.0.api().describe_settings;
        let ctx = self.0 .0;
        match unsafe {
            describe(ctx, described.as_ptr(), described.len(), texts.as_ptr(), texts.len())
        } {
            hr if hr < 0 => err("cannot describe settings"),
            _ => Ok(()),
        }
    }

    /// Says which settings of the plugin's section, of those that are set, are nothing to it:
    /// with `*` registered, srs takes every key there as one that the plugin uses, so the plugin
    /// sees to what they are itself. Those of `aside` are turned off in the config, at its end,
    /// where they stay until the plugin describes them by name ([`Self::describe_settings`]):
    /// for what may count again, such as a setting of something that is not there now. Those of
    /// `dropped` are removed from the config: for what can never be a setting of the plugin.
    /// Both take the place of those said before, and are forgotten when the plugin stops.
    pub fn unused_settings(&self, aside: &[&str], dropped: &[&str]) -> Result<()> {
        let keys = |keys: &[&str]| keys.iter().map(|key| c_str(key)).collect::<Vec<CString>>();
        let (aside, dropped) = (keys(aside), keys(dropped));
        let ptrs = |keys: &[CString]| keys.iter().map(|key| key.as_ptr()).collect::<Vec<_>>();
        let (aside, dropped) = (ptrs(&aside), ptrs(&dropped));
        let say = self.0.api().unused_settings;
        match unsafe {
            say(self.0 .0, aside.as_ptr(), aside.len(), dropped.as_ptr(), dropped.len())
        } {
            hr if hr < 0 => err("cannot tell of unused settings"),
            _ => Ok(()),
        }
    }

    /// Runs `f` whenever the topology has changed, which [`Self::graph`] gives: services,
    /// members, references, connections and listeners. `f` gets a sequence number that grows;
    /// several changes at once may be told as one.
    pub fn on_topology(&self, f: impl Fn(u64) + Send + Sync + 'static) -> Result<()> {
        unsafe extern "C" fn call<F: Fn(u64)>(user_data: *mut c_void, seq: u64) {
            guard(user_data, (), |f: &F| f(seq))
        }
        fn thunk<F: Fn(u64)>(_: &F) -> abi::TopologyFn {
            call::<F>
        }
        let cb = thunk(&f);
        match unsafe { (self.0.api().on_topology)(self.0 .0, Some(cb), leak(self.0, f)) } {
            hr if hr < 0 => err("cannot listen to the topology"),
            _ => Ok(()),
        }
    }

    /// Runs `f` when the settings have changed. Without this, the plugin starts again.
    pub fn on_update(&self, f: impl Fn() -> Result<Update> + Send + Sync + 'static) -> Result<()> {
        unsafe extern "C" fn call<F: Fn() -> Result<Update>>(user_data: *mut c_void) -> HResult {
            match guard(user_data, Ok(Update::Restart), |f: &F| f()) {
                Ok(Update::Applied) => abi::S_OK,
                Ok(Update::Restart) => abi::S_FALSE,
                Err(Error(why)) => {
                    (*(user_data as *const Callback<F>)).owner.log(format!("new settings: {why}"));
                    abi::S_FALSE
                }
            }
        }
        fn thunk<F: Fn() -> Result<Update>>(_: &F) -> abi::UpdateFn {
            call::<F>
        }
        let cb = thunk(&f);
        match unsafe { (self.0.api().on_update)(self.0 .0, Some(cb), leak(self.0, f)) } {
            hr if hr < 0 => err("cannot listen to settings"),
            _ => Ok(()),
        }
    }

    /// Returns the name of the plugin providing global service `name`, if any.
    pub fn service_provider(&self, name: &str) -> Option<String> {
        let H(ctx) = self.0;
        let c_name = c_str(name);
        let get = |out: *mut c_char, cap| unsafe {
            (self.0.api().service_provider)(ctx, c_name.as_ptr(), out, cap)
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

    /// Teaches srs to load another kind of plugin, such as scripts. `f` is asked about every file
    /// in the plugins folder that is not a plugin itself; return `true` after registering the
    /// plugin into `reg`, or `false` if this file is not recognized. Call this in `init`.
    pub fn add_loader<F>(&self, f: F) -> Result<()>
    where
        F: Fn(&File, &mut Registrar<'_>) -> bool + Send + Sync + 'static,
    {
        unsafe extern "C" fn call<F: Fn(&File, &mut Registrar<'_>) -> bool>(
            user_data: *mut c_void,
            file: *const CFile,
            reg: *mut CRegistrar,
        ) -> HResult {
            let mut registrar = Registrar(&mut *reg);
            match guard(user_data, false, |f: &F| f(&File(&*file), &mut registrar)) {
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

/// What the closure of [`Ctx::when`] has returned, as long as its services are there.
pub struct When<T>(Arc<Mutex<Option<T>>>);

impl<T> Clone for When<T> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

impl<T: Clone> When<T> {
    /// `None` while a service is missing, and always during [`Plugin::start`]. Ask again each time
    /// rather than keeping it.
    pub fn get(&self) -> Option<T> {
        self.0.lock().unwrap().clone()
    }
}

/// How long a thread may take to notice that it has to stop.
pub(crate) const THREAD_TIMEOUT: Duration = Duration::from_secs(5);

/// Raises the priority of the calling thread, for one that the game waits for.
pub(crate) fn raise_thread_priority() {
    #[cfg(windows)]
    {
        const THREAD_PRIORITY_HIGHEST: i32 = 2;
        #[link(name = "kernel32")]
        extern "system" {
            fn GetCurrentThread() -> *mut c_void;
            fn SetThreadPriority(thread: *mut c_void, priority: i32) -> i32;
        }
        unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST) };
    }
}

#[cfg(windows)]
mod win_wait {
    use std::ffi::c_void;
    use std::ptr;
    use std::time::Duration;

    const CREATE_WAITABLE_TIMER_HIGH_RESOLUTION: u32 = 0x0000_0002;
    const TIMER_ALL_ACCESS: u32 = 0x001F_0003;
    const INFINITE: u32 = 0xFFFF_FFFF;
    const WAIT_OBJECT_0: u32 = 0;

    #[link(name = "kernel32")]
    extern "system" {
        pub fn CreateEventW(
            attrs: *const c_void,
            manual_reset: i32,
            initial_state: i32,
            name: *const u16,
        ) -> *mut c_void;
        pub fn SetEvent(handle: *mut c_void) -> i32;
        pub fn CloseHandle(handle: *mut c_void) -> i32;
        fn CreateWaitableTimerExW(
            attrs: *const c_void,
            name: *const u16,
            flags: u32,
            desired_access: u32,
        ) -> *mut c_void;
        fn SetWaitableTimer(
            timer: *mut c_void,
            due_time: *const i64,
            period: i32,
            completion: *const c_void,
            arg: *const c_void,
            resume: i32,
        ) -> i32;
        fn WaitForMultipleObjects(
            count: u32,
            handles: *const *mut c_void,
            wait_all: i32,
            milliseconds: u32,
        ) -> u32;
    }

    struct TimerHandle(*mut c_void);

    impl Drop for TimerHandle {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe { CloseHandle(self.0) };
            }
        }
    }

    thread_local! {
        static TIMER: TimerHandle = TimerHandle(unsafe {
            let h = CreateWaitableTimerExW(
                ptr::null(),
                ptr::null(),
                CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
                TIMER_ALL_ACCESS,
            );
            if !h.is_null() {
                h
            } else {
                CreateWaitableTimerExW(ptr::null(), ptr::null(), 0, TIMER_ALL_ACCESS)
            }
        });
    }

    pub fn sleep_cancellable(stop_event: *mut c_void, duration: Duration) -> Option<bool> {
        if stop_event.is_null() {
            return None;
        }
        let ticks = duration.as_nanos().div_ceil(100).min(i64::MAX as u128) as i64;
        let due_time = -ticks;
        TIMER
            .try_with(|t| unsafe {
                if t.0.is_null()
                    || SetWaitableTimer(t.0, &due_time, 0, ptr::null(), ptr::null(), 0) == 0
                {
                    return None;
                }
                let handles = [stop_event, t.0];
                match WaitForMultipleObjects(2, handles.as_ptr(), 0, INFINITE) {
                    WAIT_OBJECT_0 => Some(false),
                    w if w == WAIT_OBJECT_0 + 1 => Some(true),
                    _ => None,
                }
            })
            .ok()
            .flatten()
    }
}

struct StopInner {
    stopped: AtomicBool,
    #[cfg(windows)]
    event: *mut c_void,
    fallback: (Mutex<bool>, Condvar),
}

unsafe impl Send for StopInner {}
unsafe impl Sync for StopInner {}

#[cfg(windows)]
impl Drop for StopInner {
    fn drop(&mut self) {
        if !self.event.is_null() {
            unsafe { win_wait::CloseHandle(self.event) };
        }
    }
}

/// Tells a thread of [`Ctx::spawn`] when to return.
#[derive(Clone)]
pub struct Stop(Arc<StopInner>);

impl Stop {
    fn new() -> Self {
        Self(Arc::new(StopInner {
            stopped: AtomicBool::new(false),
            #[cfg(windows)]
            event: unsafe { win_wait::CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) },
            fallback: (Mutex::new(false), Condvar::new()),
        }))
    }

    fn set(&self) {
        self.0.stopped.store(true, Ordering::Release);
        #[cfg(windows)]
        if !self.0.event.is_null() {
            unsafe { win_wait::SetEvent(self.0.event) };
        }
        *self.0.fallback.0.lock().unwrap() = true;
        self.0.fallback.1.notify_all();
    }

    pub fn is_set(&self) -> bool {
        self.0.stopped.load(Ordering::Acquire)
    }

    /// Waits. Returns false, possibly early, if it is time to return.
    pub fn sleep(&self, duration: Duration) -> bool {
        if self.is_set() {
            return false;
        }
        if duration.is_zero() {
            return true;
        }
        #[cfg(windows)]
        if let Some(keep_going) = win_wait::sleep_cancellable(self.0.event, duration) {
            return keep_going && !self.is_set();
        }
        let set = self.0.fallback.0.lock().unwrap();
        !*self.0.fallback.1.wait_timeout_while(set, duration, |set| !*set).unwrap().0
    }

    /// Waits until `deadline`. Returns `false` if it is time to return.
    pub fn sleep_until(&self, deadline: Instant) -> bool {
        if self.is_set() {
            return false;
        }
        match deadline.checked_duration_since(Instant::now()) {
            Some(wait) => self.sleep(wait),
            None => true,
        }
    }

    /// Fixed-period ticker whose deadlines do not drift with work time or timer overshoot.
    pub fn every(&self, period: Duration) -> Every {
        Every { stop: self.clone(), period, next: None }
    }
}

/// Periodic deadline ticker returned by [`Stop::every`].
pub struct Every {
    stop: Stop,
    period: Duration,
    next: Option<Instant>,
}

impl Every {
    /// Waits until the next scheduled tick. Returns `false` if [`Stop`] has been set.
    pub fn wait(&mut self) -> bool {
        if let Some(due) = self.next {
            if !self.stop.sleep_until(due) {
                return false;
            }
        } else if self.stop.is_set() {
            return false;
        }
        let now = Instant::now();
        self.next = Some(match self.next {
            Some(due) if due + self.period > now => due + self.period,
            _ => now + self.period,
        });
        true
    }
}

type Init = Box<dyn Fn(Ctx) -> Result<()> + Send + Sync>;

/// Describes a plugin to srs. [`Plugin`] does this for you; you need this for loaders, see
/// [`Ctx::add_loader`].
pub struct Registrar<'a>(&'a mut CRegistrar);

impl Registrar<'_> {
    /// # Safety
    /// `raw` must point to a valid [`CRegistrar`] for the duration of `'a`.
    pub unsafe fn from_raw<'a>(raw: &'a mut CRegistrar) -> Registrar<'a> {
        Registrar(raw)
    }

    pub fn name(&mut self, name: impl AsRef<str>) -> &mut Self {
        let s = c_str(name.as_ref());
        unsafe { (self.0.set_name)(self.0.opaque, s.as_ptr()) };
        self
    }

    pub fn version(&mut self, version: impl AsRef<str>) -> &mut Self {
        let s = c_str(version.as_ref());
        unsafe { (self.0.set_version)(self.0.opaque, s.as_ptr()) };
        self
    }

    pub fn game(&mut self, game_id: impl AsRef<str>) -> &mut Self {
        let s = c_str(game_id.as_ref());
        unsafe { (self.0.add_game)(self.0.opaque, s.as_ptr()) };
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
        unsafe { (self.0.set_min_srs)(self.0.opaque, s.as_ptr()) };
        self
    }

    /// Declares a service this plugin provides, see [`Ctx::provide`].
    pub fn provides(&mut self, service: impl AsRef<str>) -> &mut Self {
        let s = c_str(service.as_ref());
        unsafe { (self.0.provide_service)(self.0.opaque, s.as_ptr()) };
        self
    }

    /// Declares a service it needs, see [`Ctx::service`].
    pub fn uses(&mut self, service: impl AsRef<str>) -> &mut Self {
        let s = c_str(service.as_ref());
        unsafe { (self.0.use_service)(self.0.opaque, s.as_ptr()) };
        self
    }

    /// Describes a setting, or a section with [`settings::SECTION`]. The user is told about others
    /// in the plugin's section.
    pub fn setting(&mut self, setting: &Setting) -> &mut Self {
        let key = c_str(&setting.key);
        if setting.kind != settings::SECTION {
            let default = setting.default.as_ref().map(|d| d.encode());
            let c_setting = abi::CSetting {
                struct_size: std::mem::size_of::<abi::CSetting>() as u32,
                kind: setting.kind.into(),
                flags: setting.about.flags(),
                key: key.as_ptr(),
                default_value: default.as_ref().map_or(std::ptr::null(), |d| d.as_ptr()),
                default_len: default.as_ref().map_or(0, |d| d.len()),
                min: setting.range.0,
                max: setting.range.1,
            };
            unsafe { (self.0.add_setting)(self.0.opaque, &c_setting) };
        }
        for text in &setting.about.texts {
            let [lang, name, doc] = [&text.lang, &text.name, &text.doc].map(|t| c_str(t));
            let add = self.0.add_text;
            unsafe { add(self.0.opaque, key.as_ptr(), lang.as_ptr(), name.as_ptr(), doc.as_ptr()) };
        }
        self
    }

    /// Declares that the plugin cannot be stopped before srs ends, because it cannot start over,
    /// e.g. as it has global state. Such a plugin cannot use services except in [`Ctx::when`].
    pub fn resident(&mut self) -> &mut Self {
        unsafe { (self.0.set_resident)(self.0.opaque) };
        self
    }

    /// Where srs looks for new versions of the plugin's DLL: the URL of an update manifest. srs
    /// downloads them from there, checks them, and puts them in place of the DLL for its next start.
    pub fn update_url(&mut self, url: impl AsRef<str>) -> &mut Self {
        let s = c_str(url.as_ref());
        unsafe { (self.0.set_update_url)(self.0.opaque, s.as_ptr()) };
        self
    }

    /// What the plugin is for, see [`Category`].
    pub fn category(&mut self, category: &Category) -> &mut Self {
        for (lang, name) in category.texts {
            let (lang, name) = (c_str(lang), c_str(name));
            unsafe {
                (self.0.add_category)(self.0.opaque, category.order, lang.as_ptr(), name.as_ptr())
            };
        }
        self
    }

    /// What the game of the plugin looks like on disk, for srs to recognize it, as text: see
    /// "Games" in `docs/plugins.md`, and [`GameFiles::text`](game_files::GameFiles::text).
    pub fn game_files(&mut self, text: impl AsRef<str>) -> &mut Self {
        let s = c_str(text.as_ref());
        unsafe { (self.0.add_game_files)(self.0.opaque, s.as_ptr()) };
        self
    }

    /// Sets the `init` callback that runs once all declared dependencies are available. It runs
    /// again if the plugin is started again after it was stopped.
    pub fn on_init<F>(&mut self, init: F)
    where
        F: Fn(Ctx) -> Result<()> + Send + Sync + 'static,
    {
        unsafe extern "C" fn start(user_data: *mut c_void, ctx: *mut Handle) -> HResult {
            run_init(ctx, &*(user_data as *const Init))
        }
        let boxed: Init = Box::new(init);
        unsafe {
            (self.0.set_init)(self.0.opaque, Some(start), Box::into_raw(Box::new(boxed)).cast())
        };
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

    /// What the DLL exports, read without loading it. It may be of another kind than srs.exe.
    pub fn exports(&self) -> Vec<String> {
        let name = |i| unsafe { CStr::from_ptr(*self.0.exports.add(i)) };
        (0..self.0.export_count).map(|i| name(i).to_string_lossy().into_owned()).collect()
    }

    /// Whether it is a DLL that exports this function. The DLL is not loaded for that.
    pub fn has_export(&self, name: &str) -> bool {
        (0..self.0.export_count).any(|i| unsafe {
            CStr::from_ptr(*self.0.exports.add(i)).to_bytes() == name.as_bytes()
        })
    }
}

/// A typed global service wrapper. Plugin authors can publish one for their own service.
pub trait Import: Sized {
    const INTERFACE: &'static str;
    fn new(interface: Interface) -> Result<Self>;
}

/// Gives a service a type, so that it can be listed in [`Plugin::Uses`]. It derefs to
/// [`Interface`]. Add methods as you like.
///
/// ```
/// srs_plugin::service! {
///     /// What my other plugin offers
///     pub struct Lamps("my.lamps");
/// }
/// ```
#[macro_export]
macro_rules! service {
    ($($(#[$meta:meta])* $vis:vis struct $name:ident($service:literal);)+) => {$(
        $(#[$meta])*
        #[derive(Clone, Copy)]
        $vis struct $name(pub $crate::Interface);

        impl $crate::Import for $name {
            const INTERFACE: &'static str = $service;
            fn new(interface: $crate::Interface) -> $crate::Result<Self> {
                Ok(Self(interface))
            }
        }

        impl std::ops::Deref for $name {
            type Target = $crate::Interface;
            fn deref(&self) -> &$crate::Interface {
                &self.0
            }
        }
    )+};
}

/// One or more services, as [`Plugin::Uses`] and [`Ctx::when`] take them.
pub trait Uses: Sized {
    fn names() -> Vec<&'static str>;
    #[doc(hidden)]
    fn get(ctx: Ctx) -> Result<Self>;
}

/// No services
impl Uses for () {
    fn names() -> Vec<&'static str> {
        Vec::new()
    }
    fn get(_: Ctx) -> Result<()> {
        Ok(())
    }
}

impl<T: Import> Uses for T {
    fn names() -> Vec<&'static str> {
        vec![T::INTERFACE]
    }
    fn get(ctx: Ctx) -> Result<Self> {
        ctx.service_as()
    }
}

macro_rules! uses_tuple {
    ($($t:ident),+) => {
        impl<$($t: Import),+> Uses for ($($t,)+) {
            fn names() -> Vec<&'static str> {
                vec![$($t::INTERFACE),+]
            }
            fn get(ctx: Ctx) -> Result<Self> {
                Ok(($(ctx.service_as::<$t>()?,)+))
            }
        }
    };
}
uses_tuple!(A, B);
uses_tuple!(A, B, C);
uses_tuple!(A, B, C, D);

/// Target of a reference (`Export::reference`, `Export::control`, ...), constructed from
/// `(iface, "member")` or `iface.target("member")`.
#[derive(Clone, Copy)]
pub struct MemberRef<'a> {
    service: H,
    member: &'a str,
}

pub trait IntoMemberRef<'a> {
    fn into_member_ref(self) -> MemberRef<'a>;
}

impl<'a> IntoMemberRef<'a> for MemberRef<'a> {
    fn into_member_ref(self) -> MemberRef<'a> {
        self
    }
}

impl<'a> IntoMemberRef<'a> for (Interface, &'a str) {
    fn into_member_ref(self) -> MemberRef<'a> {
        MemberRef { service: self.0 .0, member: self.1 }
    }
}

impl<'a> IntoMemberRef<'a> for (&Interface, &'a str) {
    fn into_member_ref(self) -> MemberRef<'a> {
        MemberRef { service: self.0 .0, member: self.1 }
    }
}

impl<'a> IntoMemberRef<'a> for (Export, &'a str) {
    fn into_member_ref(self) -> MemberRef<'a> {
        MemberRef { service: self.0 .0, member: self.1 }
    }
}

impl<'a> IntoMemberRef<'a> for (&Export, &'a str) {
    fn into_member_ref(self) -> MemberRef<'a> {
        MemberRef { service: self.0 .0, member: self.1 }
    }
}

/// A service or interface offered by a plugin.
#[derive(Clone, Copy)]
pub struct Interface(H);

impl Interface {
    /// Reference target pointing to `member` on this service.
    pub fn target<'a>(&self, member: &'a str) -> MemberRef<'a> {
        MemberRef { service: self.0, member }
    }

    /// Whether the service has a state or hook of that name.
    pub fn has(&self, name: &str) -> bool {
        let c_name = c_str(name);
        unsafe { (self.0.api().has_member)(self.0 .0, c_name.as_ptr()) != 0 }
    }

    /// This plugin's own unlabelled handle on state `name` (connected on first `set` and kept until
    /// released or the plugin stops; dropping it changes nothing).
    pub fn state(&self, name: &str) -> Result<State> {
        self.state_as(name, "")
    }

    /// Opens a separate labelled connection onto state `name`, visible immediately on the bus.
    /// Dropping the last clone closes the connection and removes its source. An empty label
    /// returns [`Self::state`]'s handle.
    #[must_use = "dropping a labelled state closes its connection"]
    pub fn state_as(&self, name: &str, label: &str) -> Result<State> {
        let c_name = c_str(name);
        let c_label = c_str(label);
        let handle =
            unsafe { (self.0.api().open_state)(self.0 .0, c_name.as_ptr(), c_label.as_ptr()) };
        H::check(handle, format!("state '{name}'")).map(State::from_raw)
    }

    /// Gets a consumer reference to a named hook defined by this service for attaching handlers or
    /// checking whether any are attached.
    pub fn hook(&self, name: &str) -> Result<HookRef> {
        let c_name = c_str(name);
        let handle = unsafe { (self.0.api().get_hook)(self.0 .0, c_name.as_ptr()) };
        H::check(handle, format!("hook '{name}'")).map(HookRef)
    }

    /// Attaches a handler to hook `name` on this service.
    pub fn on_hook<F>(&self, name: &str, f: F) -> Result<()>
    where
        F: Fn(&mut HookCtx<'_>) -> Flow + Send + Sync + 'static,
    {
        self.hook(name)?.attach(f)
    }
}

/// A service or interface this plugin offers.
#[derive(Clone, Copy)]
pub struct Export(H);

impl Export {
    /// Takes back a service that was opened under a name declared with `.*`, while the plugin
    /// goes on. Whoever uses it stops, as when the plugin that provides a service stops.
    pub fn withdraw(self) -> Result<()> {
        match unsafe { (self.0.api().close_service)(self.0 .0) } {
            hr if hr < 0 => err("the service cannot be taken back"),
            _ => Ok(()),
        }
    }

    /// Views this exported service as a readable/subscribable [`Interface`].
    pub fn as_interface(&self) -> Interface {
        Interface(self.0)
    }

    /// Reference target pointing to `member` on this exported service.
    pub fn target<'a>(&self, member: &'a str) -> MemberRef<'a> {
        MemberRef { service: self.0, member }
    }

    /// Creates a state member on this service with `mode` (`MergeMode::default()` = `Highest`).
    pub fn state(&self, name: &str, mode: MergeMode) -> Result<State> {
        let c_name = c_str(name);
        let handle = unsafe { (self.0.api().add_state)(self.0 .0, c_name.as_ptr(), mode as u32) };
        H::check(handle, format!("state '{name}'")).map(State::from_raw)
    }

    fn add_ref_raw<'a>(
        &self,
        name: &str,
        target: impl IntoMemberRef<'a>,
        transform: &RefTransform,
        descriptor: Option<&[u8]>,
    ) -> Result<()> {
        let target = target.into_member_ref();
        let c_name = c_str(name);
        let c_target = c_str(target.member);
        let (desc_ptr, desc_len) =
            descriptor.map_or((std::ptr::null(), 0), |d| (d.as_ptr(), d.len()));
        let hr = transform.with_raw(|raw_t| unsafe {
            (self.0.api().add_ref)(
                self.0 .0,
                c_name.as_ptr(),
                target.service.0,
                c_target.as_ptr(),
                raw_t,
                desc_ptr,
                desc_len,
            )
        });
        if hr < 0 {
            err(format!("reference '{name}' could not be created"))
        } else {
            Ok(())
        }
    }

    /// Exports a declarative reference onto another service's `State`.
    pub fn reference<'a>(
        &self,
        name: &str,
        target: impl IntoMemberRef<'a>,
        transform: RefTransform,
    ) -> Result<()> {
        self.add_ref_raw(name, target, &transform, None)
    }

    /// Exports a declarative reference with a [`control::Control`] descriptor in one call.
    pub fn control<'a>(
        &self,
        name: &str,
        target: impl IntoMemberRef<'a>,
        transform: RefTransform,
        control: control::Control,
    ) -> Result<()> {
        let bytes = control.encode();
        self.add_ref_raw(name, target, &transform, Some(&bytes))
    }

    /// Attaches opaque descriptor bytes to an already-registered member of this service.
    pub fn set_descriptor(&self, name: &str, descriptor: &[u8]) -> Result<()> {
        let c_name = c_str(name);
        let hr = unsafe {
            (self.0.api().set_descriptor)(
                self.0 .0,
                c_name.as_ptr(),
                descriptor.as_ptr(),
                descriptor.len(),
            )
        };
        if hr < 0 {
            err(format!("member '{name}' is not on this service"))
        } else {
            Ok(())
        }
    }

    /// Attaches a [`control::Control`] descriptor to an already-registered member of this service.
    pub fn describe(&self, name: &str, control: &control::Control) -> Result<()> {
        self.set_descriptor(name, &control.encode())
    }

    /// Defines a named single-chain extension hook on this service.
    pub fn hook(&self, name: &str) -> Result<Hook> {
        let c_name = c_str(name);
        let handle = unsafe { (self.0.api().add_hook)(self.0 .0, c_name.as_ptr()) };
        H::check(handle, format!("hook '{name}'")).map(HookRef).map(Hook)
    }

    /// Same as [`Self::hook`], but it belongs to the first handler alone. A plugin that only has others in
    /// front of it stops until it gets its turn.
    pub fn exclusive_hook(&self, name: &str) -> Result<Hook> {
        let c_name = c_str(name);
        let handle = unsafe { (self.0.api().add_exclusive_hook)(self.0 .0, c_name.as_ptr()) };
        H::check(handle, format!("hook '{name}'")).map(HookRef).map(Hook)
    }

    /// Makes `id` a device of this service, such as `nfc` of `raw.nfc`: a hook of that name
    /// that only one plugin can have, and through which the game reaches whoever has it, see
    /// [`device::Device`]. Again for a device that the service has already, it changes how the
    /// game reaches it.
    pub fn device(&self, id: &str, transport: &device::Transport) -> Result<Hook> {
        use device::Transport;
        let c_id = c_str(id);
        let (kind, path, port, baud) = match transport {
            Transport::Virtual => (abi::TRANSPORT_VIRTUAL, None, 0, 0),
            Transport::Serial { port, baud_rate } => {
                (abi::TRANSPORT_SERIAL, None, *port, *baud_rate)
            }
            Transport::Hid { path, report_len, period_us } => {
                (abi::TRANSPORT_HID, Some(c_str(path)), *report_len, *period_us)
            }
            Transport::Ioctl { path } => (abi::TRANSPORT_IOCTL, Some(c_str(path)), 0, 0),
        };
        let path_ptr = path.as_ref().map_or(std::ptr::null(), |s| s.as_ptr());
        let handle = unsafe {
            (self.0.api().add_device)(self.0 .0, c_id.as_ptr(), kind, path_ptr, port, baud)
        };
        H::check(handle, format!("device '{id}'")).map(HookRef).map(Hook)
    }

    /// Current change counter for this exported service (bumped on state and hook mutations).
    pub fn is_stopping(&self) -> bool {
        unsafe { (self.0.api().is_stopping)(self.0 .0) != 0 }
    }
}

struct StateInner(H);

impl Drop for StateInner {
    fn drop(&mut self) {
        unsafe { (self.0.api().state_close)(self.0 .0) }
    }
}

/// A multi-source state slot with core-executed merging and async updates.
///
/// Unlabelled handles from [`Interface::state`] or [`Export::state`] stay open until the plugin stops;
/// dropping the last clone of a labelled [`Interface::state_as`] closes its connection and removes its source.
#[must_use]
#[derive(Clone)]
pub struct State(Arc<StateInner>);

impl State {
    fn from_raw(h: H) -> Self {
        Self(Arc::new(StateInner(h)))
    }

    pub(crate) fn raw_handle(&self) -> H {
        self.0 .0
    }

    /// Whether both are the same handle.
    pub fn is_same(&self, other: &State) -> bool {
        self.0 .0 .0 == other.0 .0 .0
    }

    /// Sets this connection's source, synchronously recomputes `value`, and queues subscriber updates.
    /// Returns a monotonic revision (> 0).
    pub fn set(&self, data: &[u8]) -> u64 {
        unsafe { (self.0 .0.api().state_set)(self.0 .0 .0, data.as_ptr(), data.len()) }
    }

    /// Removes this connection's source, recomputes `value`, and notifies subscribers.
    pub fn release(&self) {
        unsafe { (self.0 .0.api().state_release)(self.0 .0 .0) }
    }

    /// Reads the synchronously merged `value` without allocating (`None` if no sources exist).
    pub fn value<R>(&self, f: impl FnOnce(Option<&[u8]>) -> R) -> R {
        unsafe extern "C" fn call<F: FnOnce(Option<&[u8]>) -> R, R>(
            user_data: *mut c_void,
            data: *const u8,
            len: usize,
        ) {
            (*(user_data as *mut Visitor<(Option<F>, Option<R>)>)).visit(|(func, out)| {
                if let Some(f) = func.take() {
                    let val = if data.is_null() { None } else { Some(slice(data, len)) };
                    *out = Some(f(val));
                }
            });
        }
        fn thunk<F: FnOnce(Option<&[u8]>) -> R, R>(
            _: &Visitor<(Option<F>, Option<R>)>,
        ) -> abi::ValueFn {
            call::<F, R>
        }
        let mut visitor = Visitor::new((Some(f), None));
        let cb = thunk(&visitor);
        let user_data = &mut visitor as *mut _ as *mut c_void;
        unsafe { (self.0 .0.api().state_value)(self.0 .0 .0, Some(cb), user_data) };
        let out = visitor.f.1.take();
        visitor.finish();
        out.expect("state_value did not invoke callback")
    }

    /// Enumerates all active sources, highest priority first, before returning.
    pub fn sources(&self, f: impl FnMut(StateSource<'_>)) {
        unsafe extern "C" fn call<F: FnMut(StateSource<'_>)>(
            user_data: *mut c_void,
            plugin_id: u32,
            plugin_name: abi::Str,
            conn: u64,
            label: abi::Str,
            rev: u64,
            changed_rev: u64,
            data: *const u8,
            len: usize,
        ) {
            let plugin_name = match plugin_name.is_null() {
                true => "",
                false => CStr::from_ptr(plugin_name).to_str().unwrap_or_default(),
            };
            let label = match label.is_null() {
                true => "",
                false => CStr::from_ptr(label).to_str().unwrap_or_default(),
            };
            (*(user_data as *mut Visitor<F>)).visit(|f| {
                f(StateSource {
                    plugin_id,
                    plugin_name,
                    conn,
                    label,
                    rev,
                    changed_rev,
                    data: slice(data, len),
                })
            });
        }
        fn thunk<F: FnMut(StateSource<'_>)>(_: &Visitor<F>) -> abi::SourceFn {
            call::<F>
        }
        let mut visitor = Visitor::new(f);
        let cb = thunk(&visitor);
        let user_data = &mut visitor as *mut _ as *mut c_void;
        unsafe { (self.0 .0.api().state_sources)(self.0 .0 .0, Some(cb), user_data) };
        visitor.finish();
    }

    /// Lock-free check: returns `true` if at least one plugin subscribed to this state.
    pub fn has_subscribers(&self) -> bool {
        unsafe { (self.0 .0.api().state_has_subscribers)(self.0 .0 .0) != 0 }
    }

    /// Subscribes to asynchronous updates onto this plugin's queue.
    ///
    /// If `replay` is `true`, first delivers one update per currently active source.
    /// Dropping the returned [`Subscription`] changes nothing (it stays active until the plugin
    /// or `when` scope stops); call [`Subscription::cancel`] to end it earlier.
    pub fn subscribe<F>(&self, replay: bool, f: F) -> Result<Subscription>
    where
        F: Fn(StateUpdate<'_>) + Send + Sync + 'static,
    {
        unsafe extern "C" fn call<F: Fn(StateUpdate<'_>)>(
            user_data: *mut c_void,
            source_id: u32,
            source_name: abi::Str,
            conn: u64,
            label: abi::Str,
            data: *const u8,
            data_len: usize,
            value: *const u8,
            value_len: usize,
            changed: i32,
        ) {
            let source_name = match source_name.is_null() {
                true => "",
                false => CStr::from_ptr(source_name).to_str().unwrap_or_default(),
            };
            let label = match label.is_null() {
                true => "",
                false => CStr::from_ptr(label).to_str().unwrap_or_default(),
            };
            let data = if data.is_null() { None } else { Some(slice(data, data_len)) };
            let value = if value.is_null() { None } else { Some(slice(value, value_len)) };
            guard(user_data, (), |f: &F| {
                f(StateUpdate {
                    plugin_id: source_id,
                    plugin_name: source_name,
                    conn,
                    label,
                    data,
                    value,
                    changed: changed != 0,
                })
            });
        }
        unsafe extern "C" fn drop_cb<F>(user_data: *mut c_void) {
            let callback = Box::from_raw(user_data as *mut Callback<F>);
            let _ = catch_unwind(AssertUnwindSafe(|| drop(callback)));
        }
        let callback = Box::new(Callback { f, owner: self.0 .0, panicked: AtomicBool::new(false) });
        let user_data = Box::into_raw(callback).cast::<c_void>();
        let sub = unsafe {
            (self.0 .0.api().state_subscribe)(
                self.0 .0 .0,
                i32::from(replay),
                Some(call::<F>),
                user_data,
                Some(drop_cb::<F>),
            )
        };
        if sub.is_null() {
            unsafe { drop_cb::<F>(user_data) };
            return err("failed to subscribe to state");
        }
        Ok(Subscription(H(sub)))
    }

    /// Makes every change of this state (a `set`, or a source going away) write `payload` to
    /// `target`, synchronously and by srs itself: what subscribing and setting `target` in the
    /// callback would do, without waiting for a thread. Meant for signals, such as
    /// [`Handlers::refresh_on`](crate::command::Handlers::refresh_on). `target` must be a handle of
    /// this plugin.
    ///
    /// Dropping the returned [`Forward`] changes nothing (it stays until the plugin or `when` scope
    /// stops); call [`Forward::cancel`] to end it earlier.
    pub fn forward_to(&self, target: &State, payload: &[u8]) -> Result<Forward> {
        let api = self.0 .0.api();
        let raw = self.raw_handle().0;
        let forward = unsafe {
            (api.state_forward)(raw, target.raw_handle().0, payload.as_ptr(), payload.len())
        };
        match forward.is_null() {
            true => err("failed to forward a state"),
            false => Ok(Forward(H(forward))),
        }
    }
}

/// Handle for a forward returned by [`State::forward_to`].
///
/// Dropping this handle changes nothing (the forward lives until the plugin or `when` scope stops).
/// Call [`Forward::cancel`] to end it earlier.
pub struct Forward(H);

impl Forward {
    /// Ends this forward.
    pub fn cancel(self) {
        unsafe { (self.0.api().state_unforward)(self.0 .0) };
    }
}

/// Handle for a state subscription returned by [`State::subscribe`].
///
/// Dropping this handle changes nothing (the subscription lives until the plugin or `when` scope
/// stops). Call [`Subscription::cancel`] to end it earlier.
pub struct Subscription(H);

impl Subscription {
    /// Declares that the callback may set `target`, a handle of this plugin. Answers that the game
    /// side mirrors from `target` then count as being rebuilt from the moment this subscription
    /// gets an update until the callback has returned: the game waits a moment for the new answer
    /// instead of reading the old one.
    pub fn feeds(&self, target: &State) -> Result<()> {
        let feeds = self.0.api().subscription_feeds;
        match unsafe { feeds(self.0 .0, target.raw_handle().0) } {
            hr if hr < 0 => err("failed to declare what a subscription feeds"),
            _ => Ok(()),
        }
    }

    /// Ends this subscription.
    ///
    /// Once this returns, the callback is not running (unless called from inside the callback
    /// itself) and will not run again, and the callback closure is freed once it can no longer run.
    pub fn cancel(self) {
        unsafe { (self.0.api().state_unsubscribe)(self.0 .0) };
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
    write_data: *mut c_void,
}

impl<'a> HookCtx<'a> {
    /// Current payload bytes entering this handler.
    pub fn data(&self) -> &'a [u8] {
        self.input
    }

    /// Replaces the payload bytes flowing out of this handler.
    pub fn set(&mut self, bytes: &[u8]) {
        unsafe { (self.write_out)(self.write_data, bytes.as_ptr(), bytes.len()) };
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

unsafe extern "C" fn write_to_fixed(user_data: *mut c_void, data: *const u8, len: usize) {
    let sink = &mut *(user_data as *mut FixedSink<'_>);
    let n = len.min(sink.buf.len());
    std::ptr::copy_nonoverlapping(data, sink.buf.as_mut_ptr(), n);
    *sink.len = n;
}

/// Consumer handle to a single ordered hook chain, obtained from [`Interface::hook`].
///
/// Allows attaching handlers and checking whether any are attached. Running the chain or detaching
/// a stalled handler requires the owning [`Hook`] returned when defining the hook.
///
/// ```compile_fail
/// fn f(h: srs_plugin::HookRef) {
///     let _ = h.run(&[]);
/// }
/// ```
///
/// ```compile_fail
/// fn f(h: srs_plugin::HookRef) {
///     let _ = h.detach_stuck(std::time::Duration::ZERO);
/// }
/// ```
#[derive(Clone, Copy)]
#[repr(transparent)]
pub struct HookRef(pub(crate) H);

impl HookRef {
    /// Attaches a handler to this hook chain (external plugins before built-in ones, among
    /// them by file name with the last one first).
    pub fn attach<F>(&self, f: F) -> Result<()>
    where
        F: Fn(&mut HookCtx<'_>) -> Flow + Send + Sync + 'static,
    {
        unsafe extern "C" fn call<F: Fn(&mut HookCtx<'_>) -> Flow>(
            user_data: *mut c_void,
            input: *const u8,
            input_len: usize,
            write_out: abi::WriteBytesFn,
            write_data: *mut c_void,
        ) -> i32 {
            let mut hctx = HookCtx { input: slice(input, input_len), write_out, write_data };
            guard(user_data, Flow::Continue, |f: &F| f(&mut hctx)) as i32
        }
        let attach = self.0.api().hook_attach;
        match unsafe { attach(self.0 .0, Some(call::<F>), leak(self.0, f)) } {
            hr if hr < 0 => err("failed to attach hook handler"),
            _ => Ok(()),
        }
    }

    /// Takes the handlers of this plugin off the hook again, while the plugin goes on.
    pub fn detach(&self) {
        unsafe { (self.0.api().hook_detach)(self.0 .0) }
    }

    /// Lock-free count of handlers currently attached to this hook chain.
    pub fn len(&self) -> usize {
        unsafe { (self.0.api().hook_count)(self.0 .0) }
    }

    /// Monotonic revision bumped whenever handlers attach or detach on this hook.
    pub fn rev(&self) -> u64 {
        unsafe { (self.0.api().hook_rev)(self.0 .0) }
    }

    /// Lock-free check: returns `true` when no handlers are attached.
    pub fn is_empty(&self) -> bool {
        unsafe { (self.0.api().hook_is_empty)(self.0 .0) != 0 }
    }
}

/// Provider handle to a single ordered hook chain, returned by [`Export::hook`] or
/// [`Export::exclusive_hook`].
///
/// Derefs to [`HookRef`] so the owner can attach its own fallback handler or inspect
/// [`HookRef::is_empty`].
#[derive(Clone, Copy)]
#[repr(transparent)]
pub struct Hook(HookRef);

impl std::ops::Deref for Hook {
    type Target = HookRef;

    fn deref(&self) -> &HookRef {
        &self.0
    }
}

impl Hook {
    /// Returns the non-owning consumer reference for attaching handlers or checking emptiness.
    pub fn as_hook_ref(&self) -> HookRef {
        self.0
    }

    /// Runs the hook chain in-place on a fixed stack buffer (zero heap allocations for `len <= 128`).
    pub fn run_in_place(&self, buf: &mut [u8], len: &mut usize) -> HookOutcome {
        let mut provider = 0u32;
        let in_len = (*len).min(buf.len());
        let mut sink = FixedSink { buf, len };
        let flags = unsafe {
            (self.0 .0.api().hook_run)(
                self.0 .0 .0,
                abi::NOBODY,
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
        self.run_from(abi::NOBODY, input)
    }

    /// Same as [`Self::run`], but the handlers of the plugin with the ID `first` come before all others.
    pub fn run_from(&self, first: u32, input: &[u8]) -> (HookOutcome, Vec<u8>) {
        let mut provider = 0u32;
        let mut out = Vec::new();
        let flags = unsafe {
            (self.0 .0.api().hook_run)(
                self.0 .0 .0,
                first,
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

    /// If a handler on this hook has been running for at least `min_age`, detaches and quarantines
    /// that plugin, returning its plugin ID.
    pub fn detach_stuck(&self, min_age: Duration) -> Option<u32> {
        let ms = min_age.as_millis().try_into().unwrap_or(u32::MAX);
        let id = unsafe { (self.0 .0.api().hook_detach_stuck)(self.0 .0 .0, ms) };
        (id != abi::NOBODY).then_some(id)
    }
}

/// Runs a plugin's `init` and logs why it failed.
///
/// # Safety
/// `ctx` must be what the `init` callback was called with.
#[doc(hidden)]
pub unsafe fn run_init(ctx: *mut Handle, init: impl FnOnce(Ctx) -> Result<()>) -> HResult {
    let ctx = Ctx::from_raw(ctx);
    let result = catch_unwind(AssertUnwindSafe(|| init(ctx)))
        .unwrap_or_else(|panic| err(format!("it panicked: {}", panic_message(&*panic))));
    match result {
        Ok(()) => abi::S_OK,
        Err(Error(why)) => {
            ctx.log(format!("cannot start: {why}"));
            abi::E_FAIL
        }
    }
}

/// Runs a plugin's `register` callback against the [`CRegistrar`].
///
/// # Safety
/// `reg` must be the valid pointer passed to `srs_plugin_register`.
#[doc(hidden)]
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

/// Same as [`export!`], for a function that takes a [`Registrar`]. What srs reads from the file
/// before it loads the DLL, which interface of srs it was made for ([`interface`]), is exported
/// along with it; the second argument is that with the name of the plugin, if there is one.
#[macro_export]
macro_rules! export_fn {
    ($register:path) => {
        $crate::export_fn!(
            $register,
            $crate::interface::CInterface::of("", env!("CARGO_PKG_VERSION"), "")
        );
    };
    ($register:path, $interface:expr) => {
        #[unsafe(no_mangle)]
        #[allow(non_upper_case_globals)]
        pub static srs_plugin_interface: $crate::interface::CInterface = $interface;

        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn srs_plugin_register(
            reg: *mut $crate::abi::CRegistrar,
        ) -> $crate::abi::HResult {
            unsafe { $crate::run_register(reg, env!("CARGO_PKG_VERSION"), $register) }
        }
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stop_sleep_high_res_and_zero_duration() {
        let stop = Stop::new();
        assert!(stop.sleep(Duration::ZERO));

        let start = Instant::now();
        for _ in 0..10 {
            assert!(stop.sleep(Duration::from_millis(1)));
        }
        let elapsed = start.elapsed();
        assert!(elapsed < Duration::from_millis(60), "10 x 1ms sleeps took {elapsed:?}");

        stop.set();
        assert!(!stop.sleep(Duration::ZERO));
        assert!(!stop.sleep(Duration::from_millis(1)));
    }

    #[test]
    fn stop_sleep_cancels_promptly() {
        let stop = Stop::new();
        let worker_stop = stop.clone();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let handle = std::thread::spawn(move || {
            let start = Instant::now();
            let res = worker_stop.sleep(Duration::from_secs(10));
            let _ = done_tx.send((res, start.elapsed()));
        });

        std::thread::sleep(Duration::from_millis(10));
        stop.set();
        let (res, elapsed) = done_rx.recv_timeout(Duration::from_millis(500)).unwrap();
        assert!(!res);
        assert!(elapsed < Duration::from_millis(200), "cancelled sleep took {elapsed:?}");
        handle.join().unwrap();
    }

    #[test]
    fn stop_every_paces_at_1khz_and_cancels() {
        let stop = Stop::new();
        let mut tick = stop.every(Duration::from_millis(1));
        let start = Instant::now();
        for _ in 0..50 {
            assert!(tick.wait());
        }
        let elapsed = start.elapsed();
        assert!(
            elapsed >= Duration::from_millis(40) && elapsed < Duration::from_millis(80),
            "50 ticks of 1ms took {elapsed:?}"
        );

        let worker_stop = stop.clone();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let handle = std::thread::spawn(move || {
            let mut slow = worker_stop.every(Duration::from_secs(10));
            assert!(slow.wait());
            let waited = Instant::now();
            let res = slow.wait();
            let _ = done_tx.send((res, waited.elapsed()));
        });

        std::thread::sleep(Duration::from_millis(10));
        stop.set();
        let (res, elapsed) = done_rx.recv_timeout(Duration::from_millis(500)).unwrap();
        assert!(!res);
        assert!(elapsed < Duration::from_millis(200), "cancelled Every::wait took {elapsed:?}");
        handle.join().unwrap();
    }
}
