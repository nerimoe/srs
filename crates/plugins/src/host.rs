//! Host side of the plugin interface: turns C calls into bus calls.

use std::collections::HashMap;
use std::ffi::{c_char, c_void, CStr, CString};
use std::sync::{Arc, LazyLock, Mutex, OnceLock, RwLock};
use std::time::Duration;

use windows_sys::core::HRESULT;
use windows_sys::Win32::Foundation::{E_HANDLE, E_INVALIDARG, S_FALSE, S_OK};

use bus::{
    Bus, Connection, DeviceRef, Event, HandleToken, Hook, HookBuf, HookFlow, HookOutcome,
    Interface, Member, Plugin, RawDevice, RefCodec, State, Transport,
};
use srs_plugin::abi::{
    self, Api, CRawDevice, ConnectionEnumFn, DataFn, Handle, HookFn, InitFn, LoaderFn,
    MemberEnumFn, ServiceEnumFn, SourceDataFn, SourcedDataFn, StopFn, UpdateFn, WriteBytesFn,
    ABI_VERSION, HOOK_OUT_MODIFIED, HOOK_OUT_STOPPED, HOOK_STOP, NOBODY,
    TRANSPORT_FLAG_THROTTLE_ASYNC_READ, TRANSPORT_HID, TRANSPORT_IOCTL, TRANSPORT_NET,
    TRANSPORT_SERIAL, TRANSPORT_VIRTUAL,
};
use winhook::dprintf;
use winhook::toml::TomlDoc;

use crate::config::Values;
use crate::instances::{Instances, Spec};

pub type Version = (u32, u32, u32);

/// Version of srs. Plugins get to see it.
pub const SRS_VERSION: Version = (
    number(env!("CARGO_PKG_VERSION_MAJOR")),
    number(env!("CARGO_PKG_VERSION_MINOR")),
    number(env!("CARGO_PKG_VERSION_PATCH")),
);

const fn number(text: &str) -> u32 {
    let (bytes, mut value, mut i) = (text.as_bytes(), 0, 0);
    while i < bytes.len() {
        value = value * 10 + (bytes[i] - b'0') as u32;
        i += 1;
    }
    value
}

const fn version_code((major, minor, patch): Version) -> u32 {
    major << 24 | minor << 16 | patch
}

/// What all plugins share.
pub struct Context {
    pub bus: &'static Bus,
    pub doc: RwLock<Arc<TomlDoc>>,
    pub game_id: RwLock<&'static CStr>,
    pub loaders: Mutex<Vec<Loader>>,
    pub instances: Instances,
}

impl Context {
    pub fn new(bus: &'static Bus, doc: Arc<TomlDoc>, game_id: &str) -> Self {
        let c_game: &'static CStr =
            Box::leak(CString::new(game_id).unwrap_or_default().into_boxed_c_str());
        Self {
            bus,
            doc: RwLock::new(doc),
            game_id: RwLock::new(c_game),
            loaders: Mutex::default(),
            instances: Instances::default(),
        }
    }

    pub fn doc(&self) -> Arc<TomlDoc> {
        self.doc.read().unwrap().clone()
    }

    pub fn set_doc(&self, doc: Arc<TomlDoc>) {
        *self.doc.write().unwrap() = doc;
    }

    pub fn game_id_str(&self) -> String {
        self.game_id.read().unwrap().to_string_lossy().into_owned()
    }

    pub fn set_game_id(&self, game_id: &str) {
        let c_game: &'static CStr =
            Box::leak(CString::new(game_id).unwrap_or_default().into_boxed_c_str());
        *self.game_id.write().unwrap() = c_game;
    }
}

/// What an instance of a plugin and the host exchange while it runs.
pub struct Live {
    values: RwLock<Arc<Values>>,
    update: Mutex<Option<(UpdateFn, UserData)>>,
}

impl Live {
    pub fn new(values: Values) -> Self {
        Self { values: RwLock::new(Arc::new(values)), update: Mutex::default() }
    }

    pub fn values(&self) -> Values {
        (**self.values.read().unwrap()).clone()
    }

    pub fn set_values(&self, values: Values) {
        *self.values.write().unwrap() = Arc::new(values);
    }

    /// Tells the plugin that there are new values. False if it has to start again.
    pub fn update(&self) -> bool {
        let update = *self.update.lock().unwrap();
        update.is_some_and(|(cb, user_data)| unsafe { cb(user_data.get()) } == S_OK)
    }
}

/// Turns files into plugins, see `add_loader`.
#[derive(Clone)]
pub struct Loader {
    pub plugin: Arc<Plugin>,
    pub callback: LoaderFn,
    pub user_data: UserData,
}

static API: Api = Api {
    struct_size: std::mem::size_of::<Api>() as u32,
    abi_version: ABI_VERSION,
    srs_version: version_code(SRS_VERSION),
    log,
    game_id,
    plugin_name,
    plugin_id,
    open_service,
    resolve_service,
    service_provider,
    has_member,
    add_state,
    open_writer,
    state_close,
    state_set,
    state_release,
    state_for_each,
    state_for_each_source,
    add_ref,
    set_descriptor,
    add_event,
    get_event,
    open_publisher,
    event_close,
    publish,
    subscribe,
    event_subscribe_sourced,
    event_has_subscribers,
    add_hook,
    add_exclusive_hook,
    get_hook,
    hook_attach,
    hook_is_empty,
    hook_count,
    hook_run,
    hook_detach_stuck,
    register_transport,
    get_device,
    claim_device,
    release_device,
    device_set_snapshot,
    add_loader,
    on_stop,
    is_stopping,
    when,
    get_setting,
    setting_keys,
    on_update,
    wait_for_changes,
    export_wait_changed,
    enum_services,
    enum_members,
    enum_connections,
    topology_wait_changed,
};

/// A handle together with what it stands for and whose it is.
#[repr(C)]
struct Object<T> {
    owner: Owner,
    /// `None` once the owner has stopped or a closable handle was closed. Plugins may keep handles,
    /// and their threads may use them at the wrong time, so these few bytes are never freed. See
    /// `make_once` for why that adds up to little.
    inner: RwLock<Option<T>>,
    /// Registration token on `owner.plugin` so closable handles can remove their entry on close.
    token: Mutex<Option<HandleToken>>,
}

// The handle only points to `API`, and `inner` is what a lock protects.
unsafe impl<T: Send + Sync> Send for Object<T> {}
unsafe impl<T: Send + Sync> Sync for Object<T> {}

/// How every handle starts, whatever it stands for.
#[repr(C)]
struct Owner {
    handle: Handle,
    plugin: Arc<Plugin>,
}

/// A handle in use. It is a copy, so that no lock is held while calling other plugins.
struct InUse<T> {
    plugin: &'static Arc<Plugin>,
    inner: T,
}

fn make<T: Send + Sync + 'static>(plugin: &Arc<Plugin>, inner: T) -> *mut Handle {
    let object: &'static Object<T> = Box::leak(Box::new(Object {
        owner: Owner { handle: Handle { api: &API }, plugin: plugin.clone() },
        inner: RwLock::new(Some(inner)),
        token: Mutex::new(None),
    }));
    let token = plugin.own_handle(move || {
        *object.token.lock().unwrap() = None;
        drop(object.inner.write().unwrap().take());
    });
    *object.token.lock().unwrap() = token;
    (object as *const Object<T>).cast_mut().cast()
}

unsafe fn take_closable<T: 'static>(
    handle: *mut Handle,
    is_closable: impl FnOnce(&T) -> bool,
) -> Option<T> {
    let object = handle.cast::<Object<T>>().as_ref()?;
    if object.inner.read().unwrap().as_ref().is_none_or(|inner| !is_closable(inner)) {
        return None;
    }
    let inner = object.inner.write().unwrap().take()?;
    if let Some(token) = object.token.lock().unwrap().take() {
        object.owner.plugin.disown_handle(token);
    }
    Some(inner)
}

/// Asking for the same thing again gives the same handle, so plugins may ask as often as they like
/// without using up memory.
fn make_once<T: Send + Sync + 'static>(
    plugin: &Arc<Plugin>,
    of: *const (),
    inner: impl FnOnce() -> T,
) -> *mut Handle {
    static MADE: LazyLock<Mutex<HashMap<(usize, usize), usize>>> = LazyLock::new(Default::default);
    let key = (Arc::as_ptr(plugin) as usize, of as usize);
    let mut made = MADE.lock().unwrap();
    if let Some(&handle) = made.get(&key) {
        return handle as *mut Handle;
    }
    let handle = make(plugin, inner());
    made.insert(key, handle as usize);
    drop(made);
    plugin.own_handle(move || _ = MADE.lock().unwrap().remove(&key));
    handle
}

unsafe fn get<T: Clone + 'static>(handle: *mut Handle) -> Option<InUse<T>> {
    let object: &'static Object<T> = handle.cast::<Object<T>>().as_ref()?;
    let inner = object.inner.read().unwrap().clone()?;
    Some(InUse { plugin: &object.owner.plugin, inner })
}

/// What a function returns if it is called with a handle that is no longer valid.
trait Dead {
    const DEAD: Self;
}
impl Dead for () {
    const DEAD: Self = ();
}
impl Dead for i32 {
    const DEAD: Self = 0;
}
impl Dead for u64 {
    const DEAD: Self = 0;
}
impl Dead for usize {
    const DEAD: Self = 0;
}
impl<T> Dead for *mut T {
    const DEAD: Self = std::ptr::null_mut();
}

macro_rules! live {
    ($t:ty, $handle:expr) => {
        live!($t, $handle, Dead::DEAD)
    };
    ($t:ty, $handle:expr, $dead:expr) => {
        match get::<$t>($handle) {
            Some(object) => object,
            None => return $dead,
        }
    };
}

#[derive(Clone)]
pub struct CtxState {
    pub context: &'static Context,
    pub live: Arc<Live>,
    /// Services it has declared.
    pub provides: Arc<[String]>,
    pub imports: Arc<[String]>,
    /// If it is another instance of this plugin, see `Spec`.
    pub copy_of: Option<Arc<str>>,
}

pub fn make_ctx(
    plugin: &Arc<Plugin>,
    context: &'static Context,
    live: Arc<Live>,
    spec: &Spec,
) -> *mut Handle {
    let state = CtxState {
        context,
        live,
        provides: spec.provides.clone().into(),
        imports: spec.uses.clone().into(),
        copy_of: spec.copy_of.as_deref().map(Arc::from),
    };
    make(plugin, state)
}

type CtxObject = CtxState;
#[derive(Clone)]
struct InterfaceState {
    interface: Arc<Interface>,
    context: &'static Context,
}

impl std::ops::Deref for InterfaceState {
    type Target = Arc<Interface>;
    fn deref(&self) -> &Self::Target {
        &self.interface
    }
}

type InterfaceObject = InterfaceState;
/// A state handle. Unlabelled ones are the plugin's own value on the member: one handle per
/// plugin and member, connected on the first write and kept until the plugin stops, so plugins
/// may ask for it as often as they like and readers never show up as writers. Labelled ones are
/// separate connections that close with the handle.
#[derive(Clone)]
struct StateObject {
    state: Arc<State>,
    iface: Arc<Interface>,
    member: Arc<str>,
    bus: &'static Bus,
    conn: Arc<Mutex<Option<Arc<Connection>>>>,
    closable: bool,
}

/// The plugin's own, unlabelled handle on `state` (see [`StateObject`]).
fn own_state(
    plugin: &Arc<Plugin>,
    state: Arc<State>,
    iface: Arc<Interface>,
    member: &str,
    bus: &'static Bus,
) -> *mut Handle {
    let member: Arc<str> = Arc::from(member);
    make_once(plugin, Arc::as_ptr(&state).cast(), || StateObject {
        state,
        iface,
        member,
        bus,
        conn: Arc::new(Mutex::new(None)),
        closable: false,
    })
}
/// An event handle. Unlabelled ones (`get_event`, `add_event`) are the plugin's own handle on
/// the member: one handle per plugin and member, connected lazily on first publish and kept until
/// the plugin stops. Labelled ones (`open_publisher`) are separate connections that close with the
/// handle.
#[derive(Clone)]
struct EventObject {
    event: Arc<Event>,
    iface: Arc<Interface>,
    member: Arc<str>,
    bus: &'static Bus,
    conn: Arc<OnceLock<Arc<Connection>>>,
    closable: bool,
}

/// The plugin's own, unlabelled handle on `event` (see [`EventObject`]).
fn own_event(
    plugin: &Arc<Plugin>,
    event: Arc<Event>,
    iface: Arc<Interface>,
    member: &str,
    bus: &'static Bus,
) -> *mut Handle {
    let member: Arc<str> = Arc::from(member);
    make_once(plugin, Arc::as_ptr(&event).cast(), || EventObject {
        event,
        iface,
        member,
        bus,
        conn: Arc::new(OnceLock::new()),
        closable: false,
    })
}
/// A hook, and whether this handle is its owner. Only the `Hook` (`srs_hook *`) returned by
/// `add_hook` / `add_exclusive_hook` has `owner: true`; consumer handles from `get_hook`
/// (`HookRef` / `srs_hook_ref *`) always have `owner: false` (runtime checks still defend the raw
/// C ABI against casts).
#[derive(Clone)]
struct HookObject {
    hook: Arc<Hook>,
    owner: bool,
    context: &'static Context,
}
type DeviceObject = DeviceRef;

unsafe fn text<'a>(s: *const c_char) -> &'a str {
    match s.is_null() {
        true => "",
        false => CStr::from_ptr(s).to_str().unwrap_or_default(),
    }
}

unsafe fn bytes<'a>(data: *const u8, len: usize) -> &'a [u8] {
    match data.is_null() || len == 0 {
        true => &[],
        false => std::slice::from_raw_parts(data, len),
    }
}

/// Plugin context pointer. Plugins promise that callbacks may run on any thread.
#[derive(Clone, Copy)]
pub struct UserData(pub *mut c_void);
unsafe impl Send for UserData {}
unsafe impl Sync for UserData {}

impl UserData {
    pub fn get(self) -> *mut c_void {
        self.0
    }
}

fn data_callback(cb: DataFn, user_data: *mut c_void) -> bus::DataFn {
    let user_data = UserData(user_data);
    Arc::new(move |data| unsafe { cb(user_data.get(), data.as_ptr(), data.len()) })
}

fn sourced_data_callback(cb: SourcedDataFn, user_data: *mut c_void) -> bus::SourcedDataFn {
    let user_data = UserData(user_data);
    Arc::new(move |sender, label, data| {
        if label.is_empty() {
            unsafe { cb(user_data.get(), sender, c"".as_ptr(), data.as_ptr(), data.len()) }
        } else {
            let c_label = CString::new(label).unwrap_or_default();
            unsafe { cb(user_data.get(), sender, c_label.as_ptr(), data.as_ptr(), data.len()) }
        }
    })
}

unsafe extern "C" fn host_write_vec(user_data: *mut c_void, data: *const u8, len: usize) {
    let buf = &mut *user_data.cast::<Vec<u8>>();
    buf.clear();
    buf.extend_from_slice(bytes(data, len));
}

fn codec_callback(cb: abi::CodecFn, user_data: UserData) -> bus::CodecFn {
    Arc::new(move |data: &[u8]| {
        let mut out = Vec::new();
        let ok = unsafe {
            cb(
                user_data.get(),
                data.as_ptr(),
                data.len(),
                host_write_vec,
                (&mut out as *mut Vec<u8>).cast(),
            )
        };
        (ok != 0).then_some(out)
    })
}

unsafe extern "C" fn host_write_hook_buf(user_data: *mut c_void, data: *const u8, len: usize) {
    let buf = &mut *(user_data as *mut HookBuf<'_>);
    buf.set(bytes(data, len));
}

fn write_c_string(value: &str, out: *mut c_char, cap: usize) -> usize {
    if !out.is_null() && cap > 0 {
        let mut n = value.len().min(cap - 1);
        while !value.is_char_boundary(n) {
            n -= 1;
        }
        unsafe {
            std::ptr::copy_nonoverlapping(value.as_ptr(), out.cast(), n);
            *out.add(n) = 0;
        }
    }
    value.len()
}

fn result(ok: bool) -> HRESULT {
    if ok {
        S_OK
    } else {
        E_INVALIDARG
    }
}

unsafe extern "C" fn log(handle: *mut Handle, message: *const c_char) {
    if !message.is_null() {
        let message = CStr::from_ptr(message).to_string_lossy();
        let Some(owner) = handle.cast::<Owner>().as_ref() else { return };
        dprintf!("{}: {message}\n", owner.plugin.name);
    }
}

unsafe extern "C" fn plugin_id(ctx: *mut Handle) -> u32 {
    (&*ctx.cast::<Owner>()).plugin.id as u32
}

unsafe extern "C" fn plugin_name(ctx: *mut Handle) -> *const c_char {
    (&*ctx.cast::<Owner>()).plugin.c_name.as_ptr()
}

unsafe extern "C" fn game_id(ctx: *mut Handle) -> *const c_char {
    match get::<CtxObject>(ctx) {
        Some(ctx) => ctx.inner.context.game_id.read().unwrap().as_ptr(),
        None => c"".as_ptr(),
    }
}

unsafe extern "C" fn open_service(ctx: *mut Handle, name: *const c_char) -> *mut Handle {
    let ctx = live!(CtxObject, ctx);
    let mut name = text(name);
    // The plugin does not know that it is another instance, so it uses its own name.
    if ctx.inner.copy_of.as_deref() == Some(name) {
        name = &ctx.plugin.name;
    }
    if !ctx.inner.provides.iter().any(|s| s == name) {
        dprintf!("Plugins: {} has not declared to provide '{name}'\n", ctx.plugin.file);
        return std::ptr::null_mut();
    }
    match ctx.inner.context.bus.provide_service(ctx.plugin, name) {
        Some(interface) => make_once(ctx.plugin, Arc::as_ptr(&interface).cast(), || {
            InterfaceState { interface, context: ctx.inner.context }
        }),
        None => std::ptr::null_mut(),
    }
}

unsafe extern "C" fn resolve_service(ctx: *mut Handle, name: *const c_char) -> *mut Handle {
    let ctx = live!(CtxObject, ctx);
    let name = text(name);
    if !ctx.inner.imports.iter().any(|s| s == name) {
        dprintf!("Plugins: {} has not declared to use '{name}'\n", ctx.plugin.file);
        return std::ptr::null_mut();
    }
    match ctx.inner.context.bus.service(name) {
        Some(interface) => make_once(ctx.plugin, Arc::as_ptr(&interface).cast(), || {
            InterfaceState { interface, context: ctx.inner.context }
        }),
        None => std::ptr::null_mut(),
    }
}

unsafe extern "C" fn service_provider(
    ctx: *mut Handle,
    name: *const c_char,
    out: *mut c_char,
    cap: usize,
) -> usize {
    let ctx = live!(CtxObject, ctx);
    match ctx.inner.context.bus.service_provider(text(name)) {
        Some(provider) => write_c_string(&provider, out, cap),
        None => 0,
    }
}

/// Logs what a plugin looked for in vain.
fn missing(interface: &InUse<InterfaceObject>, what: &str, name: &str) {
    let (who, from) = (&interface.plugin.file, &interface.inner);
    if from.owner.order.external {
        dprintf!(
            "Plugins: {who}: service '{}' (provided by '{}') has no {what} '{name}' — if you need builtin, disable '{}' in srs.toml\n",
            from.name, from.owner.name, from.owner.name
        );
    } else {
        dprintf!("Plugins: {who}: {}.{} has no {what} '{name}'\n", from.owner.name, from.name);
    }
}

unsafe extern "C" fn open_writer(
    interface: *mut Handle,
    name: *const c_char,
    label: *const c_char,
) -> *mut Handle {
    let (interface, name, label) = (live!(InterfaceObject, interface), text(name), text(label));
    if label.is_empty() {
        if let Some(Member::State(state)) = interface.inner.member(name) {
            let (iface, bus) = (interface.inner.interface.clone(), interface.inner.context.bus);
            return own_state(interface.plugin, state, iface, name, bus);
        }
        missing(&interface, "state", name);
        return std::ptr::null_mut();
    }
    if let Some((state, conn)) = interface.inner.context.bus.connect_state(
        interface.plugin,
        &interface.inner.interface,
        name,
        label,
    ) {
        return make(
            interface.plugin,
            StateObject {
                state,
                iface: interface.inner.interface.clone(),
                member: Arc::from(name),
                bus: interface.inner.context.bus,
                conn: Arc::new(Mutex::new(Some(conn))),
                closable: true,
            },
        );
    }
    missing(&interface, "state", name);
    std::ptr::null_mut()
}

unsafe extern "C" fn state_close(state: *mut Handle) {
    if let Some(sh) = take_closable::<StateObject>(state, |sh| sh.closable) {
        if let Some(conn) = sh.conn.lock().unwrap().take() {
            conn.close();
        }
    }
}

unsafe extern "C" fn get_event(interface: *mut Handle, name: *const c_char) -> *mut Handle {
    let (interface, name) = (live!(InterfaceObject, interface), text(name));
    if let Some(Member::Event(event)) = interface.inner.member(name) {
        let (iface, bus) = (interface.inner.interface.clone(), interface.inner.context.bus);
        return own_event(interface.plugin, event, iface, name, bus);
    }
    missing(&interface, "event", name);
    std::ptr::null_mut()
}

unsafe extern "C" fn open_publisher(
    interface: *mut Handle,
    name: *const c_char,
    label: *const c_char,
) -> *mut Handle {
    let (interface, name, label) = (live!(InterfaceObject, interface), text(name), text(label));
    if label.is_empty() {
        if let Some(Member::Event(event)) = interface.inner.member(name) {
            let (iface, bus) = (interface.inner.interface.clone(), interface.inner.context.bus);
            return own_event(interface.plugin, event, iface, name, bus);
        }
        missing(&interface, "event", name);
        return std::ptr::null_mut();
    }
    if let Some((event, conn)) = interface.inner.context.bus.connect_event(
        interface.plugin,
        &interface.inner.interface,
        name,
        label,
    ) {
        let lock = OnceLock::new();
        let _ = lock.set(conn);
        return make(
            interface.plugin,
            EventObject {
                event,
                iface: interface.inner.interface.clone(),
                member: Arc::from(name),
                bus: interface.inner.context.bus,
                conn: Arc::new(lock),
                closable: true,
            },
        );
    }
    missing(&interface, "event", name);
    std::ptr::null_mut()
}

unsafe extern "C" fn event_close(event: *mut Handle) {
    if let Some(eh) = take_closable::<EventObject>(event, |eh| eh.closable) {
        if let Some(conn) = eh.conn.get() {
            conn.close();
        }
    }
}

unsafe extern "C" fn get_hook(interface: *mut Handle, name: *const c_char) -> *mut Handle {
    let (interface, name) = (live!(InterfaceObject, interface), text(name));
    if let Some(Member::Hook(hook)) = interface.inner.member(name) {
        let context = interface.inner.context;
        return make_once(interface.plugin, Arc::as_ptr(&hook).cast(), || HookObject {
            hook,
            owner: false,
            context,
        });
    }
    missing(&interface, "hook", name);
    std::ptr::null_mut()
}

unsafe extern "C" fn subscribe(
    interface: *mut Handle,
    event: *const c_char,
    cb: Option<DataFn>,
    user_data: *mut c_void,
) -> HRESULT {
    let (interface, name) = (live!(InterfaceObject, interface, E_HANDLE), text(event));
    let (Some(Member::Event(event)), Some(cb)) = (interface.inner.member(name), cb) else {
        missing(&interface, "event", name);
        return E_INVALIDARG;
    };
    result(event.subscribe(interface.plugin, data_callback(cb, user_data)))
}

unsafe extern "C" fn event_subscribe_sourced(
    event: *mut Handle,
    cb: Option<SourcedDataFn>,
    user_data: *mut c_void,
) -> HRESULT {
    let Some(cb) = cb else {
        return E_INVALIDARG;
    };
    let ev = live!(EventObject, event, E_HANDLE);
    result(ev.inner.event.subscribe_sourced(ev.plugin, sourced_data_callback(cb, user_data)))
}

unsafe extern "C" fn event_has_subscribers(event: *mut Handle) -> i32 {
    live!(EventObject, event).inner.event.has_subscribers() as i32
}

unsafe extern "C" fn add_state(export: *mut Handle, name: *const c_char) -> *mut Handle {
    let (export, state, name_str) =
        (live!(InterfaceObject, export), Arc::new(State::default()), text(name));
    match export.inner.add(name_str, Member::State(state.clone())) {
        true => {
            let (iface, bus) = (export.inner.interface.clone(), export.inner.context.bus);
            own_state(export.plugin, state, iface, name_str, bus)
        }
        false => std::ptr::null_mut(),
    }
}

unsafe extern "C" fn add_hook(export: *mut Handle, name: *const c_char) -> *mut Handle {
    add_hook_object(export, name, Arc::default())
}

unsafe extern "C" fn add_exclusive_hook(export: *mut Handle, name: *const c_char) -> *mut Handle {
    add_hook_object(export, name, Arc::new(Hook::exclusive()))
}

unsafe fn add_hook_object(
    export: *mut Handle,
    name: *const c_char,
    hook: Arc<Hook>,
) -> *mut Handle {
    let export = live!(InterfaceObject, export);
    match export.inner.add(text(name), Member::Hook(hook.clone())) {
        true => {
            make(export.plugin, HookObject { hook, owner: true, context: export.inner.context })
        }
        false => std::ptr::null_mut(),
    }
}

fn encode_outcome(outcome: HookOutcome, out_provider: *mut u32) -> i32 {
    let mut flags = 0i32;
    if let Some(provider) = outcome.stopped_by {
        flags |= HOOK_OUT_STOPPED;
        if !out_provider.is_null() {
            unsafe { *out_provider = provider };
        }
    }
    if outcome.modified {
        flags |= HOOK_OUT_MODIFIED;
    }
    flags
}

unsafe extern "C" fn hook_attach(
    hook: *mut Handle,
    cb: Option<HookFn>,
    user_data: *mut c_void,
) -> HRESULT {
    let Some(cb) = cb else {
        return E_INVALIDARG;
    };
    let hook = live!(HookObject, hook, E_HANDLE);
    let user_data = UserData(user_data);
    let handler: bus::HookFn = Arc::new(move |buf: &mut HookBuf<'_>| {
        let slice = buf.as_slice();
        let (ptr, len) = (slice.as_ptr(), slice.len());
        let code = unsafe {
            cb(
                user_data.get(),
                ptr,
                len,
                host_write_hook_buf,
                buf as *mut HookBuf<'_> as *mut c_void,
            )
        };
        if code == HOOK_STOP {
            HookFlow::Stop
        } else {
            HookFlow::Continue
        }
    });
    hook.inner.hook.attach(hook.plugin, handler);
    S_OK
}

unsafe extern "C" fn hook_is_empty(hook: *mut Handle) -> i32 {
    live!(HookObject, hook).inner.hook.is_empty() as i32
}

unsafe extern "C" fn hook_count(hook: *mut Handle) -> usize {
    live!(HookObject, hook).inner.hook.len()
}

unsafe extern "C" fn hook_run(
    hook: *mut Handle,
    first: u32,
    input: *const u8,
    input_len: usize,
    out_provider: *mut u32,
    write_out: WriteBytesFn,
    write_data: *mut c_void,
) -> i32 {
    let hook = live!(HookObject, hook);
    if !hook.inner.owner {
        dprintf!("Plugins: {}: only the owner of a hook may run it\n", hook.plugin.name);
        return 0;
    }
    let mut buf = HookBuf::small(bytes(input, input_len));
    let outcome = hook.inner.hook.run_from((first != NOBODY).then_some(first), &mut buf);
    if outcome.modified || outcome.stopped_by.is_some() {
        let out = buf.as_slice();
        write_out(write_data, out.as_ptr(), out.len());
    }
    encode_outcome(outcome, out_provider)
}

unsafe extern "C" fn add_event(export: *mut Handle, name: *const c_char) -> *mut Handle {
    let (export, event, name_str) =
        (live!(InterfaceObject, export), Arc::new(Event::default()), text(name));
    match export.inner.add(name_str, Member::Event(event.clone())) {
        true => {
            let (iface, bus) = (export.inner.interface.clone(), export.inner.context.bus);
            own_event(export.plugin, event, iface, name_str, bus)
        }
        false => std::ptr::null_mut(),
    }
}

unsafe extern "C" fn add_ref(
    export: *mut Handle,
    name: *const c_char,
    target_service: *mut Handle,
    target_member: *const c_char,
    encode: Option<abi::CodecFn>,
    decode: Option<abi::CodecFn>,
    user_data: *mut c_void,
    descriptor: *const u8,
    descriptor_len: usize,
) -> HRESULT {
    if target_service.is_null() {
        return E_INVALIDARG;
    }
    let export = live!(InterfaceObject, export, E_HANDLE);
    let target = live!(InterfaceObject, target_service, E_HANDLE);
    let Some(target_m) = target.inner.member(text(target_member)) else {
        missing(&target, "member", text(target_member));
        return E_INVALIDARG;
    };
    let user_data = UserData(user_data);
    let codec = (encode.is_some() || decode.is_some()).then(|| RefCodec {
        owner: export.plugin.clone(),
        encode: encode.map(|f| codec_callback(f, user_data)),
        decode: decode.map(|f| codec_callback(f, user_data)),
    });
    let member = match target_m {
        Member::State(s) => Member::State(Arc::new(State::reference(s, codec))),
        Member::Event(e) => Member::Event(Arc::new(Event::reference(e, codec))),
        _ => return E_INVALIDARG,
    };
    let desc =
        (!descriptor.is_null() && descriptor_len > 0).then(|| bytes(descriptor, descriptor_len));
    result(export.inner.add_described(text(name), member, desc))
}

unsafe extern "C" fn set_descriptor(
    export: *mut Handle,
    name: *const c_char,
    descriptor: *const u8,
    descriptor_len: usize,
) -> HRESULT {
    let export = live!(InterfaceObject, export, E_HANDLE);
    let desc =
        (!descriptor.is_null() && descriptor_len > 0).then(|| bytes(descriptor, descriptor_len));
    result(export.inner.set_descriptor(text(name), desc.unwrap_or(&[])))
}

unsafe extern "C" fn state_set(state: *mut Handle, data: *const u8, len: usize) -> u64 {
    let state = live!(StateObject, state);
    let conn = {
        let mut guard = state.inner.conn.lock().unwrap();
        if guard.is_none() {
            let Some((_, conn)) = state.inner.bus.connect_state(
                state.plugin,
                &state.inner.iface,
                &state.inner.member,
                "",
            ) else {
                return 0;
            };
            *guard = Some(conn);
        }
        guard.as_ref().unwrap().clone()
    };
    state.inner.state.set_with(&conn, bytes(data, len))
}

unsafe extern "C" fn state_release(state: *mut Handle) {
    let state = live!(StateObject, state);
    let conn_id = state.inner.conn.lock().unwrap().as_ref().map(|c| c.id);
    if let Some(id) = conn_id {
        state.inner.state.remove_connection(id);
    }
}

unsafe extern "C" fn state_for_each(
    state: *mut Handle,
    cb: Option<DataFn>,
    user_data: *mut c_void,
) {
    if let Some(cb) = cb {
        live!(StateObject, state)
            .inner
            .state
            .for_each(|_, _, value| cb(user_data, value.as_ptr(), value.len()));
    }
}

unsafe extern "C" fn state_for_each_source(
    state: *mut Handle,
    cb: Option<SourceDataFn>,
    user_data: *mut c_void,
) {
    if let Some(cb) = cb {
        live!(StateObject, state).inner.state.for_each_connection_raw(
            |source, conn, label, rev, value| {
                cb(user_data, source, conn, label.as_ptr(), rev, value.as_ptr(), value.len());
            },
        );
    }
}

unsafe extern "C" fn publish(event: *mut Handle, data: *const u8, len: usize) -> usize {
    let ev = live!(EventObject, event);
    let conn = match ev.inner.conn.get() {
        Some(conn) => conn,
        None => {
            if let Some((_, conn)) =
                ev.inner.bus.connect_event(ev.plugin, &ev.inner.iface, &ev.inner.member, "")
            {
                if let Err(duplicate) = ev.inner.conn.set(conn) {
                    duplicate.close();
                }
            }
            match ev.inner.conn.get() {
                Some(conn) => conn,
                None => return 0,
            }
        }
    };
    ev.inner.event.publish_with(conn, bytes(data, len))
}

unsafe extern "C" fn get_device(iface: *mut Handle, name: *const c_char) -> *mut Handle {
    let (iface, mut name) = (live!(InterfaceObject, iface), text(name).to_string());
    // Plugins may alias names here, and `com<N>` ports only exist once somebody asks for them.
    if let Some(Member::Hook(resolve)) = iface.inner.member("resolve") {
        let (_, resolved) = resolve.run(name.as_bytes());
        if let Some(resolved) = String::from_utf8(resolved).ok().filter(|r| !r.is_empty()) {
            name = resolved;
        }
    }
    match iface.inner.context.bus.device(iface.plugin, &name) {
        Some(device) => make(iface.plugin, device),
        None => std::ptr::null_mut(),
    }
}

unsafe extern "C" fn register_transport(
    ctx: *mut Handle,
    id: *const c_char,
    kind: u32,
    path: *const c_char,
    port: u32,
    baud: u32,
    flags: u32,
) -> *mut Handle {
    let ctx = live!(CtxObject, ctx);
    let id = text(id);
    if id.is_empty() {
        return std::ptr::null_mut();
    }
    let transport = match kind {
        TRANSPORT_VIRTUAL => Transport::Virtual,
        TRANSPORT_SERIAL => Transport::Serial {
            port,
            baud_rate: baud,
            throttle_async_read: flags & TRANSPORT_FLAG_THROTTLE_ASYNC_READ != 0,
        },
        TRANSPORT_HID => Transport::Hid { path: text(path).to_string() },
        TRANSPORT_IOCTL => Transport::Ioctl { path: text(path).to_string() },
        TRANSPORT_NET => Transport::Net,
        _ => return std::ptr::null_mut(),
    };
    ctx.inner.context.bus.register_device_of(ctx.plugin, id, transport);
    match ctx.inner.context.bus.device(ctx.plugin, id) {
        Some(device) => make(ctx.plugin, device),
        None => std::ptr::null_mut(),
    }
}

unsafe extern "C" fn has_member(interface: *mut Handle, name: *const c_char) -> i32 {
    live!(InterfaceObject, interface).inner.member(text(name)).is_some() as i32
}

unsafe extern "C" fn claim_device(device: *mut Handle, raw: *const CRawDevice) -> HRESULT {
    if raw.is_null() || ((*raw).struct_size as usize) < std::mem::size_of::<CRawDevice>() {
        return E_INVALIDARG;
    }
    let device = live!(DeviceObject, device, E_HANDLE);
    result(device.inner.claim(device.plugin, Arc::new(Raw(*raw))))
}

unsafe extern "C" fn release_device(device: *mut Handle) {
    let device = live!(DeviceObject, device);
    device.inner.release(device.plugin);
}

unsafe extern "C" fn device_set_snapshot(device: *mut Handle, data: *const u8, len: usize) {
    let device = live!(DeviceObject, device);
    let payload = (!data.is_null()).then(|| bytes(data, len));
    device.inner.set_snapshot(device.plugin, payload);
}

unsafe extern "C" fn add_loader(
    ctx: *mut Handle,
    cb: Option<LoaderFn>,
    user_data: *mut c_void,
) -> HRESULT {
    let ctx = live!(CtxObject, ctx, E_HANDLE);
    let Some(callback) = cb else {
        return E_INVALIDARG;
    };
    let (plugin, user_data) = (ctx.plugin.clone(), UserData(user_data));
    let context = ctx.inner.context;
    let owner = plugin.clone();
    context.loaders.lock().unwrap().push(Loader { plugin, callback, user_data });
    owner.clone().own(move || {
        context.loaders.lock().unwrap().retain(|loader| !Arc::ptr_eq(&loader.plugin, &owner));
    });
    S_OK
}

unsafe extern "C" fn on_stop(
    handle: *mut Handle,
    cb: Option<StopFn>,
    user_data: *mut c_void,
) -> HRESULT {
    let (Some(owner), Some(cb)) = (handle.cast::<Owner>().as_ref(), cb) else {
        return E_INVALIDARG;
    };
    let user_data = UserData(user_data);
    match owner.plugin.on_stop(move || unsafe { cb(user_data.get()) } >= 0) {
        true => S_OK,
        false => E_HANDLE,
    }
}

unsafe extern "C" fn when(
    ctx: *mut Handle,
    services: *const *const c_char,
    count: usize,
    init: Option<InitFn>,
    user_data: *mut c_void,
) -> HRESULT {
    let ctx = live!(CtxObject, ctx, E_HANDLE);
    let Some(init) = init else {
        return E_INVALIDARG;
    };
    if services.is_null() || count == 0 {
        return E_INVALIDARG;
    }
    let services = std::slice::from_raw_parts(services, count);
    let spec = Spec {
        order: ctx.plugin.order,
        file: ctx.plugin.file.clone(),
        name: ctx.plugin.name.clone(),
        copy_of: None,
        settings: Arc::new([]),
        version: String::new(),
        games: Vec::new(),
        min_srs: String::new(),
        provides: Vec::new(),
        uses: services.iter().map(|s| text(*s).to_string()).collect(),
        resident: false,
        source: None,
        init,
        init_data: UserData(user_data),
    };
    ctx.inner.context.instances.when(ctx.plugin, spec);
    S_OK
}

unsafe extern "C" fn get_setting(
    ctx: *mut Handle,
    key: *const c_char,
    write_out: WriteBytesFn,
    write_data: *mut c_void,
) -> i32 {
    let ctx = live!(CtxObject, ctx);
    let values = ctx.inner.live.values.read().unwrap().clone();
    let Some(value) = values.get(text(key)).map(|value| value.encode()) else {
        return 0;
    };
    write_out(write_data, value.as_ptr(), value.len());
    1
}

unsafe extern "C" fn setting_keys(
    ctx: *mut Handle,
    write_out: WriteBytesFn,
    write_data: *mut c_void,
) {
    let ctx = live!(CtxObject, ctx);
    let values = ctx.inner.live.values.read().unwrap().clone();
    let keys = values.keys().map(String::as_str).collect::<Vec<_>>().join("\n");
    write_out(write_data, keys.as_ptr(), keys.len());
}

unsafe extern "C" fn on_update(
    ctx: *mut Handle,
    cb: Option<UpdateFn>,
    user_data: *mut c_void,
) -> HRESULT {
    let ctx = live!(CtxObject, ctx, E_HANDLE);
    *ctx.inner.live.update.lock().unwrap() = cb.map(|cb| (cb, UserData(user_data)));
    S_OK
}

unsafe extern "C" fn is_stopping(handle: *mut Handle) -> i32 {
    handle.cast::<Owner>().as_ref().is_none_or(|owner| !owner.plugin.alive()) as i32
}

unsafe extern "C" fn wait_for_changes(ctx: *mut Handle, timeout_ms: u32) -> i32 {
    let ctx = live!(CtxObject, ctx);
    let timeout = Duration::from_millis(timeout_ms as u64);
    ctx.inner.context.bus.wait_for_changes(ctx.plugin, timeout) as i32
}

unsafe extern "C" fn export_wait_changed(export: *mut Handle, seen: u64, timeout_ms: u32) -> u64 {
    let export = live!(InterfaceObject, export);
    let watch = export.inner.watch();
    if timeout_ms == 0 || !export.plugin.alive() {
        return watch.seq();
    }
    watch.wait_changed(seen, Duration::from_millis(timeout_ms as u64))
}

unsafe extern "C" fn enum_services(
    ctx: *mut Handle,
    cb: Option<ServiceEnumFn>,
    user_data: *mut c_void,
) {
    let Some(cb) = cb else {
        return;
    };
    let ctx = live!(CtxObject, ctx);
    for svc in ctx.inner.context.bus.services() {
        let name = CString::new(svc.name).unwrap_or_default();
        let provider = CString::new(svc.provider_name).unwrap_or_default();
        cb(user_data, name.as_ptr(), svc.provider_id, provider.as_ptr());
    }
}

unsafe extern "C" fn enum_members(
    ctx: *mut Handle,
    service: *const c_char,
    cb: Option<MemberEnumFn>,
    user_data: *mut c_void,
) {
    let Some(cb) = cb else {
        return;
    };
    let ctx = live!(CtxObject, ctx);
    let filter = (!service.is_null()).then(|| text(service)).filter(|s| !s.is_empty());
    for m in ctx.inner.context.bus.members(filter) {
        let svc = CString::new(m.service).unwrap_or_default();
        let name = CString::new(m.name).unwrap_or_default();
        let ref_c = m.ref_target.map(|(s, mem)| {
            (CString::new(s).unwrap_or_default(), CString::new(mem).unwrap_or_default())
        });
        let codec_c =
            m.codec_owner.map(|(id, cname)| (id, CString::new(cname).unwrap_or_default()));
        let (ref_svc, ref_mem) = ref_c
            .as_ref()
            .map_or((std::ptr::null(), std::ptr::null()), |(s, mem)| (s.as_ptr(), mem.as_ptr()));
        let (codec_id, codec_name) =
            codec_c.as_ref().map_or((NOBODY, std::ptr::null()), |(id, n)| (*id, n.as_ptr()));
        let (desc_ptr, desc_len) = if m.descriptor.is_empty() {
            (std::ptr::null(), 0)
        } else {
            (m.descriptor.as_ptr(), m.descriptor.len())
        };
        cb(
            user_data,
            svc.as_ptr(),
            name.as_ptr(),
            m.kind as u32,
            ref_svc,
            ref_mem,
            codec_id,
            codec_name,
            m.readable as i32,
            desc_ptr,
            desc_len,
        );
    }
}

unsafe extern "C" fn enum_connections(
    ctx: *mut Handle,
    cb: Option<ConnectionEnumFn>,
    user_data: *mut c_void,
) {
    let Some(cb) = cb else {
        return;
    };
    let ctx = live!(CtxObject, ctx);
    for conn in ctx.inner.context.bus.connections() {
        let plugin = CString::new(conn.plugin_name).unwrap_or_default();
        let via_svc = CString::new(conn.via_service).unwrap_or_default();
        let via_mem = CString::new(conn.via_member).unwrap_or_default();
        let label = CString::new(conn.label).unwrap_or_default();
        cb(
            user_data,
            conn.id,
            conn.plugin_id,
            plugin.as_ptr(),
            via_svc.as_ptr(),
            via_mem.as_ptr(),
            label.as_ptr(),
        );
    }
}

unsafe extern "C" fn topology_wait_changed(ctx: *mut Handle, seen: u64, timeout_ms: u32) -> u64 {
    let ctx = live!(CtxObject, ctx);
    if timeout_ms == 0 || !ctx.plugin.alive() {
        return ctx.inner.context.bus.topology_seq();
    }
    ctx.inner.context.bus.wait_topology_changed(
        ctx.plugin,
        seen,
        Duration::from_millis(timeout_ms as u64),
    )
}

unsafe extern "C" fn hook_detach_stuck(hook: *mut Handle, min_age_ms: u32) -> u32 {
    let Some(hook) = get::<HookObject>(hook) else {
        return NOBODY;
    };
    if !hook.inner.owner {
        dprintf!(
            "Plugins: {}: only the owner of a hook may detach stuck handlers\n",
            hook.plugin.name
        );
        return NOBODY;
    }
    let Some((plugin, elapsed)) =
        hook.inner.hook.detach_stuck(Duration::from_millis(min_age_ms as u64))
    else {
        return NOBODY;
    };
    dprintf!(
        "Plugins: '{}' timed out in hook {} ({} ms) and is disabled until restarted\n",
        plugin.name,
        hook.inner.hook.label(),
        elapsed.as_millis()
    );
    let id = plugin.id as u32;
    let context = hook.inner.context;
    let _ = std::thread::Builder::new()
        .name(format!("quarantine-{}", plugin.name))
        .spawn(move || context.instances.quarantine(context, &plugin));
    id
}

struct Raw(CRawDevice);

// The plugin promises that `ctx` and the callbacks may be used from any thread.
unsafe impl Send for Raw {}
unsafe impl Sync for Raw {}

impl RawDevice for Raw {
    fn on_open(&self) -> HRESULT {
        self.0.on_open.map_or(S_OK, |f| unsafe { f(self.0.user_data) })
    }

    fn on_close(&self) {
        if let Some(f) = self.0.on_close {
            unsafe { f(self.0.user_data) }
        }
    }

    fn on_write(&self, data: &[u8]) -> HRESULT {
        let user_data = self.0.user_data;
        self.0.on_write.map_or(S_OK, |f| unsafe { f(user_data, data.as_ptr(), data.len()) })
    }

    fn on_read(&self, out: &mut [u8]) -> Result<usize, HRESULT> {
        let Some(f) = self.0.on_read else {
            return Ok(0);
        };
        let mut n = 0;
        match unsafe { f(self.0.user_data, out.as_mut_ptr(), out.len(), &mut n) } {
            hr if hr < 0 => Err(hr),
            _ => Ok(n.min(out.len())),
        }
    }

    fn on_ioctl(&self, code: u32, data: &[u8], out: &mut [u8]) -> Result<usize, HRESULT> {
        let Some(f) = self.0.on_ioctl else {
            return Err(S_FALSE);
        };
        let (cap, mut n) = (out.len(), 0);
        let (din, dout) = (data.as_ptr(), out.as_mut_ptr());
        match unsafe { f(self.0.user_data, code, din, data.len(), dout, cap, &mut n) } {
            hr if hr < 0 || hr == S_FALSE => Err(hr),
            _ => Ok(n.min(cap)),
        }
    }
}

/// Runs plugins written with the SDK against a bus of their own.
pub mod test {
    use super::*;
    use crate::config::{self, Setting};
    use srs_plugin::Ctx;

    pub struct TestBus {
        pub bus: &'static Bus,
        pub context: &'static Context,
    }

    impl TestBus {
        pub fn new(game_id: &str, config: &str) -> Self {
            let bus: &'static Bus = Box::leak(Box::default());
            let doc = Arc::new(TomlDoc::parse(config));
            let context = Box::leak(Box::new(Context::new(bus, doc, game_id)));
            Self { bus, context }
        }

        pub fn plugin(&self, name: &str) -> (Arc<Plugin>, Ctx) {
            self.plugin_with(name, &[], &[])
        }

        pub fn plugin_with(
            &self,
            name: &str,
            provides: &[&str],
            imports: &[&str],
        ) -> (Arc<Plugin>, Ctx) {
            let plugin = self.bus.add_plugin(name, name).unwrap();
            self.make_ctx_for(plugin, name, provides, imports)
        }

        pub fn external_plugin_with(
            &self,
            name: &str,
            provides: &[&str],
            imports: &[&str],
        ) -> (Arc<Plugin>, Ctx) {
            let plugin =
                self.bus.add_plugin_ordered(name, name, bus::PluginOrder::external(0, 0)).unwrap();
            self.make_ctx_for(plugin, name, provides, imports)
        }

        fn make_ctx_for(
            &self,
            plugin: Arc<Plugin>,
            name: &str,
            provides: &[&str],
            imports: &[&str],
        ) -> (Arc<Plugin>, Ctx) {
            let ctx = unsafe {
                // Whatever is in its section, as it has not described its settings.
                let any = Setting::any();
                let names = [name.to_string()].into();
                let values = config::resolve(name, &[any], &self.context.doc(), &names).0;
                let mut spec = crate::loader::builtin_spec(|reg| reg.on_init(|_| Ok(())));
                spec.provides = provides.iter().map(|s| s.to_string()).collect();
                spec.uses = imports.iter().map(|s| s.to_string()).collect();
                Ctx::from_raw(make_ctx(&plugin, self.context, Arc::new(Live::new(values)), &spec))
            };
            (plugin, ctx)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::test::TestBus;
    use super::*;
    use srs_plugin::command::{serve_mux, CommandRecord, Commands, Dispatcher, Handlers, Request};
    use srs_plugin::{Flow as SdkFlow, HookOutcome as SdkOutcome};

    #[test]
    fn plugins_offer_services_to_each_other() {
        let t = TestBus::new("", "");
        let (phone, phone_ctx) = t.plugin_with("phone", &["remote"], &[]);
        let (user, user_ctx) = t.plugin_with("user", &[], &["remote"]);
        let log = Arc::new(Mutex::new(Vec::new()));

        let export = phone_ctx.provide("remote").unwrap();
        let seen = log.clone();
        export.on("vibrate", move |_, _, data| seen.lock().unwrap().push(data.to_vec())).unwrap();
        let connected = export.event("connected").unwrap();
        let mode = export.state("mode").unwrap();

        let remote = user_ctx.service("remote").unwrap();
        let seen = log.clone();
        assert!(remote
            .subscribe("connected", move |data| seen.lock().unwrap().push(data.to_vec()))
            .is_ok());
        assert_eq!(remote.event("vibrate").unwrap().publish(&[1]), 1);
        phone.flush();
        assert_eq!(connected.publish(&[2]), 1);
        user.flush();
        assert_eq!(*log.lock().unwrap(), [[1], [2]]);
        assert!(t
            .bus
            .connections()
            .iter()
            .any(|c| c.via_service == "remote" && c.via_member == "vibrate" && c.label.is_empty()));
        assert!(t.bus.describe().contains("conn vibrate <- user"));

        let mode_conn = remote.state("mode").unwrap();
        let rev = mode_conn.set(&[7]);
        assert!(rev > 0);
        let mut values = Vec::new();
        mode.for_each(|data| values.push(data.to_vec()));
        assert_eq!(values, [[7]]);

        let mut sourced = Vec::new();
        mode.for_each_connection(|src, _, _, r, data| sourced.push((src, r, data.to_vec())));
        assert_eq!(sourced, [(user_ctx.id(), rev, vec![7])]);

        let (mid, mid_ctx) = t.plugin_with("mid", &["view"], &["remote"]);
        let mid_export = mid_ctx.provide("view").unwrap();
        let target_svc = mid_ctx.service("remote").unwrap();
        mid_export
            .reference_with(
                "doubled",
                target_svc.target("mode"),
                |d| Some(vec![d.first().copied().unwrap_or(0) * 2]),
                |d| Some(vec![d.first().copied().unwrap_or(0) / 2]),
            )
            .unwrap();
        let (top, top_ctx) = t.plugin_with("top", &[], &["view"]);
        let _ = (mid, top);
        let doubled = top_ctx.service("view").unwrap().writer("doubled", "top_w").unwrap();
        let rev2 = doubled.set(&[11]);
        let mut sourced = Vec::new();
        mode.for_each_connection(|src, _, lbl, r, data| {
            sourced.push((src, lbl.to_string(), r, data.to_vec()))
        });
        assert_eq!(
            sourced,
            [
                (top_ctx.id(), "top_w".to_string(), rev2, vec![22]),
                (user_ctx.id(), "".to_string(), rev, vec![7]),
            ]
        );
        // Bidirectional decode reads back halved values through the ref.
        let mut decoded = Vec::new();
        doubled.for_each(|d| decoded.push(d.to_vec()));
        assert_eq!(decoded, [vec![11], vec![3]]);
        doubled.release();
        let mut sourced = Vec::new();
        mode.for_each_connection(|src, _, _, r, data| sourced.push((src, r, data.to_vec())));
        assert_eq!(sourced, [(user_ctx.id(), rev, vec![7])]);
        drop(doubled);

        assert!(remote.state("nope").is_err());
        assert!(remote.event("nope").is_err());
        assert!(remote.publisher("nope", "lbl").is_err());
        assert!(phone_ctx.service("nothing").is_err());
    }

    #[test]
    fn services_hooks_and_open_events_work_across_c_abi() {
        let t = TestBus::new("", "");
        let (owner, owner_ctx) = t.plugin_with("shell", &["demo"], &[]);
        let (p1, p1_ctx) = t.plugin_with("p1", &["demo"], &["demo"]);
        let (p2, p2_ctx) = t.plugin_with("p2", &[], &["demo"]);

        let svc = owner_ctx.provide("demo").unwrap();
        // Undeclared token 2 fails, and duplicate provide by p1 fails.
        assert!(owner_ctx.provide("other").is_err());
        assert!(p1_ctx.provide("demo").is_err());
        assert!(owner_ctx.service("demo").is_err());
        assert_eq!(p1_ctx.service_provider("demo").as_deref(), Some("shell"));

        let work = svc.hook("work").unwrap();
        assert!(work.is_empty());
        let ev = svc.event("broadcast").unwrap();

        // Any plugin can subscribe AND publish on an open event, with sender ID and label tracked.
        let seen = Arc::new(Mutex::new(Vec::new()));
        let s1 = seen.clone();
        ev.subscribe_sourced(move |sender, label, data| {
            s1.lock().unwrap().push((sender, label.to_string(), data.to_vec()));
        })
        .unwrap();

        let p1_svc = p1_ctx.service("demo").unwrap();
        assert_eq!(p1_svc.event("broadcast").unwrap().publish(b"from-p1"), 1);
        owner.flush();
        assert_eq!(*seen.lock().unwrap(), vec![(p1_ctx.id(), String::new(), b"from-p1".to_vec())]);

        // Single-chain hook across C ABI (p2 -> p1 -> default) and one of them asked first.
        work.attach(|h| {
            let out: Vec<u8> = h.data().iter().map(|b| b + 10).collect();
            h.set(&out);
            SdkFlow::Stop
        })
        .unwrap();
        assert!(!work.is_empty());
        p1_svc
            .on_hook("work", |h| {
                let out: Vec<u8> = h.data().iter().map(|b| b + 1).collect();
                h.set(&out);
                SdkFlow::Continue
            })
            .unwrap();
        p2_ctx
            .service("demo")
            .unwrap()
            .on_hook("work", |h| {
                let out: Vec<u8> = h.data().iter().map(|b| b * 2).collect();
                h.set(&out);
                SdkFlow::Continue
            })
            .unwrap();

        // p2 runs first (*2: [2,4,6]) -> p1 (+1: [3,5,7]) -> default (+10 & Stop: [13,15,17])
        assert_eq!(
            work.run(&[1, 2, 3]),
            (SdkOutcome { stopped_by: Some(owner_ctx.id()), modified: true }, vec![13, 15, 17])
        );
        assert_eq!(
            work.run_from(owner_ctx.id(), &[9, 9]),
            (SdkOutcome { stopped_by: Some(owner_ctx.id()), modified: true }, vec![19, 19])
        );
        // `HookRef` cannot call `.run` or `.detach_stuck` at compile time, and the C ABI rejects
        // consumer handles even if cast to `srs_hook *`.
        let p1_hook = p1_svc.hook("work").unwrap();
        let raw_hook = unsafe { std::mem::transmute::<srs_plugin::HookRef, *mut Handle>(p1_hook) };
        unsafe extern "C" fn record_write(called: *mut c_void, _data: *const u8, _len: usize) {
            *(called as *mut bool) = true;
        }
        let mut wrote = false;
        let mut provider = NOBODY;
        let flags = unsafe {
            ((*raw_hook).api.as_ref().unwrap().hook_run)(
                raw_hook,
                NOBODY,
                [1u8].as_ptr(),
                1,
                &mut provider,
                record_write,
                (&mut wrote as *mut bool).cast(),
            )
        };
        assert_eq!((flags, wrote, provider), (0, false, NOBODY));
        let detached =
            unsafe { ((*raw_hook).api.as_ref().unwrap().hook_detach_stuck)(raw_hook, 0) };
        assert_eq!(detached, NOBODY);
        assert_eq!(work.detach_stuck(Duration::ZERO), None);
        // Asking again costs nothing, and `Hook::as_hook_ref` yields the same underlying handle.
        let addr = |h: srs_plugin::HookRef| unsafe {
            std::mem::transmute::<srs_plugin::HookRef, usize>(h)
        };
        assert_eq!(addr(p1_hook), addr(p1_svc.hook("work").unwrap()));
        assert_eq!(addr(work.as_hook_ref()), unsafe {
            std::mem::transmute::<srs_plugin::Hook, usize>(work)
        });
        let _ = (p1, p2);
    }

    #[test]
    fn commands_find_whoever_answers_them() {
        let t = TestBus::new("", "");
        let provide = |ctx| Dispatcher::provide(ctx, "frame.x", &[]).unwrap();
        let x = provide(t.plugin_with("frame", &["frame.x"], &[]).1);
        let (_, mux) = t.plugin_with("mux", &["mux.x"], &["frame.x"]);
        serve_mux(mux, "mux.x", Commands::new(mux.service("frame.x").unwrap()).unwrap()).unwrap();
        let handlers = |name| {
            let (_, ctx) = t.plugin_with(name, &[], &["mux.x"]);
            Handlers::new(ctx.service("mux.x").unwrap()).unwrap()
        };
        let ask = |opcode, data: &[u8]| {
            let mut out = [0; 2];
            let answer = x.dispatch(7, opcode, data, &mut out, 1, true);
            answer.answered.then(|| (out[..answer.len].to_vec(), answer.status, answer.reply))
        };

        // The one added last is asked first.
        let base = handlers("base");
        base.on_command(|cmd| {
            match cmd.opcode {
                1 => cmd.reply(&[0xEE]),
                // Nothing to say about it, but that is an answer, too.
                2 => {}
                5 => panic!("oops"),
                _ => return SdkFlow::Continue,
            }
            SdkFlow::Stop
        })
        .unwrap();
        let last = handlers("last");
        last.on_command(|cmd| match cmd.opcode {
            1 if !cmd.data.is_empty() => {
                cmd.reply(cmd.data);
                cmd.set_status(5u8);
                cmd.set_reply(false);
                SdkFlow::Stop
            }
            // These are only valid unless somebody else has a better one.
            1 | 4 | 5 => {
                cmd.reply(&[0xAA, 0xAA]);
                cmd.set_status(9u8);
                SdkFlow::Continue
            }
            _ => SdkFlow::Continue,
        })
        .unwrap();
        assert_eq!(ask(1, &[1, 2, 3]), Some((vec![1, 2], 5, false)));
        assert_eq!(ask(1, &[]), Some((vec![0xEE], 1, true)));
        assert_eq!(ask(2, &[]), Some((vec![], 1, true)));
        assert_eq!(ask(3, &[]), None);
        assert_eq!(ask(4, &[]), Some((vec![0xAA; 2], 9, true)));
        assert_eq!(ask(5, &[]), Some((vec![0xAA; 2], 9, true)), "a panic is no answer");

        last.on_reply(|cmd| {
            if cmd.opcode == 1 && cmd.data.is_empty() {
                cmd.out_mut()[0] ^= 0x0F;
            }
            SdkFlow::Continue
        })
        .unwrap();
        assert_eq!(ask(1, &[]), Some((vec![0xE1], 1, true)));

        let (tx, rx) = std::sync::mpsc::channel();
        last.on_done(move |r| {
            let record =
                (r.opcode, r.unit, r.status, r.answered, r.request.to_vec(), r.reply.to_vec());
            let _ = tx.send(record);
        })
        .unwrap();
        ask(1, &[1, 2, 3]);
        assert_eq!(rx.recv().unwrap(), (1, 7, 5, true, vec![1, 2, 3], vec![1, 2]));
        ask(3, &[]);
        assert_eq!(rx.recv().unwrap(), (3, 7, 1, false, vec![], vec![]));
        assert_eq!(CommandRecord::from_bytes(&[0; 14]), None);
    }

    #[test]
    fn the_game_gets_answers_while_nobody_is_there() {
        let t = TestBus::new("", "");
        let x = Dispatcher::provide(t.plugin_with("frame", &["frame.x"], &[]).1, "frame.x", &[])
            .unwrap();
        let (mux_plugin, mux) = t.plugin_with("mux", &["mux.x"], &["frame.x"]);
        serve_mux(mux, "mux.x", Commands::new(mux.service("frame.x").unwrap()).unwrap()).unwrap();
        const LOOK: u32 = 1;
        const HANG: u32 = 2;
        let start = |name| {
            let (plugin, ctx) = t.plugin_with(name, &[], &["mux.x"]);
            let handlers = Handlers::new(ctx.service("mux.x").unwrap()).unwrap();
            let hang = |cmd: &mut Request| {
                if cmd.data == [1] {
                    std::thread::sleep(Duration::from_millis(2000));
                }
                cmd.reply(&[7]);
                cmd.keep();
                SdkFlow::Stop
            };
            handlers
                .on_command(move |cmd| match cmd.opcode {
                    // There is something on it, or not.
                    LOOK if cmd.data.is_empty() => {
                        cmd.reply(&[0]);
                        cmd.keep();
                        SdkFlow::Stop
                    }
                    LOOK => {
                        cmd.reply(&[1, 2, 3]);
                        SdkFlow::Stop
                    }
                    HANG => hang(cmd),
                    _ => SdkFlow::Continue,
                })
                .unwrap();
            plugin
        };
        let ask = |opcode, data: &[u8]| {
            let mut out = [0; 4];
            let answer = x.dispatch(0, opcode, data, &mut out, 0, true);
            answer.answered.then(|| out[..answer.len].to_vec())
        };
        assert_eq!(ask(LOOK, &[]), None, "there has never been an answer");
        let first = start("first");
        assert_eq!(ask(LOOK, &[]), Some(vec![0]));
        assert_eq!(ask(LOOK, &[1]), Some(vec![1, 2, 3]));
        t.bus.remove_plugin(&first);
        assert_eq!(ask(LOOK, &[1]), Some(vec![0]), "what is not there must not appear to be");
        assert_eq!(ask(HANG, &[]), None);

        start("second");
        assert_eq!(ask(LOOK, &[1]), Some(vec![1, 2, 3]));
        assert_eq!(ask(HANG, &[]), Some(vec![7]));
        let begin = std::time::Instant::now();
        assert_eq!(ask(HANG, &[1]), Some(vec![7]));
        assert!(begin.elapsed() < Duration::from_millis(1900), "{:?}", begin.elapsed());
        assert_eq!(ask(LOOK, &[1]), Some(vec![0]), "timed-out plugin was detached");
        assert!(t.bus.remove_plugin(&mux_plugin));
    }

    #[test]
    fn stuck_handler_is_isolated_so_other_plugins_go_on() {
        use std::sync::mpsc;
        let t = TestBus::new("", "");
        let x = Dispatcher::provide(t.plugin_with("frame", &["frame.x"], &[]).1, "frame.x", &[])
            .unwrap();
        let (mux_plugin, mux) = t.plugin_with("mux", &["mux.x"], &["frame.x"]);
        serve_mux(mux, "mux.x", Commands::new(mux.service("frame.x").unwrap()).unwrap()).unwrap();
        const LOOK: u32 = 1;
        const HANG: u32 = 2;

        let (_, fallback) = t.plugin_with("fallback", &[], &["mux.x"]);
        Handlers::new(fallback.service("mux.x").unwrap())
            .unwrap()
            .on_command(|cmd| match cmd.opcode {
                LOOK => {
                    cmd.reply(&[9]);
                    SdkFlow::Stop
                }
                _ => SdkFlow::Continue,
            })
            .unwrap();

        let (entered, in_hook) = mpsc::channel();
        let (release, wait) = mpsc::channel::<()>();
        let (finished, done) = mpsc::channel();
        let wait = Mutex::new(wait);
        let (_, stuck) = t.plugin_with("stuck", &[], &["mux.x"]);
        Handlers::new(stuck.service("mux.x").unwrap())
            .unwrap()
            .on_command(move |cmd| match cmd.opcode {
                HANG if cmd.data.is_empty() => {
                    cmd.reply(&[7]);
                    cmd.keep();
                    SdkFlow::Stop
                }
                HANG => {
                    cmd.hold();
                    let _ = entered.send(());
                    let _ = wait.lock().unwrap().recv();
                    let _ = finished.send(());
                    SdkFlow::Stop
                }
                _ => SdkFlow::Continue,
            })
            .unwrap();

        let ask = |opcode, data: &[u8]| {
            let mut out = [0; 4];
            let answer = x.dispatch(0, opcode, data, &mut out, 0, true);
            answer.answered.then(|| out[..answer.len].to_vec())
        };
        assert_eq!(ask(HANG, &[]), Some(vec![7]));
        let begin = std::time::Instant::now();
        assert_eq!(ask(HANG, &[1]), Some(vec![7]));
        in_hook.recv().unwrap();
        assert!(begin.elapsed() < Duration::from_millis(1900), "{:?}", begin.elapsed());

        // Replacement worker answers right away via `fallback`, and `stuck`'s hold was cleared.
        let fast = std::time::Instant::now();
        assert_eq!(ask(LOOK, &[]), Some(vec![9]));
        assert!(fast.elapsed() < Duration::from_millis(100), "{:?}", fast.elapsed());

        // Mux stops cleanly even while `stuck` is still blocked in its abandoned worker thread.
        assert!(t.bus.remove_plugin(&mux_plugin));
        drop(release);
        done.recv().unwrap();
    }

    #[test]
    fn stuck_reply_handler_is_isolated_too() {
        use std::sync::mpsc;
        let t = TestBus::new("", "");
        let x = Dispatcher::provide(t.plugin_with("frame", &["frame.x"], &[]).1, "frame.x", &[])
            .unwrap();
        let (mux_plugin, mux) = t.plugin_with("mux", &["mux.x"], &["frame.x"]);
        serve_mux(mux, "mux.x", Commands::new(mux.service("frame.x").unwrap()).unwrap()).unwrap();
        const LOOK: u32 = 1;

        let (_, responder) = t.plugin_with("responder", &[], &["mux.x"]);
        Handlers::new(responder.service("mux.x").unwrap())
            .unwrap()
            .on_command(|cmd| match cmd.opcode {
                LOOK => {
                    cmd.reply(&[1]);
                    SdkFlow::Stop
                }
                _ => SdkFlow::Continue,
            })
            .unwrap();

        let (entered, in_hook) = mpsc::channel();
        let (release, wait) = mpsc::channel::<()>();
        let (finished, done) = mpsc::channel();
        let wait = Mutex::new(wait);
        let (_, stuck) = t.plugin_with("stuck_reply", &[], &["mux.x"]);
        Handlers::new(stuck.service("mux.x").unwrap())
            .unwrap()
            .on_reply(move |cmd| {
                if cmd.data == [1] {
                    let _ = entered.send(());
                    let _ = wait.lock().unwrap().recv();
                    let _ = finished.send(());
                }
                SdkFlow::Continue
            })
            .unwrap();

        let ask = |data: &[u8]| {
            let mut out = [0; 4];
            let answer = x.dispatch(0, LOOK, data, &mut out, 0, true);
            answer.answered.then(|| out[..answer.len].to_vec())
        };
        assert_eq!(ask(&[]), Some(vec![1]));
        assert_eq!(ask(&[1]), None);
        in_hook.recv().unwrap();

        let fast = std::time::Instant::now();
        assert_eq!(ask(&[]), Some(vec![1]));
        assert!(fast.elapsed() < Duration::from_millis(100), "{:?}", fast.elapsed());

        assert!(t.bus.remove_plugin(&mux_plugin));
        drop(release);
        done.recv().unwrap();
    }

    #[test]
    fn holding_a_command_keeps_others_out_until_it_is_over() {
        let t = TestBus::new("", "");
        let x = Dispatcher::provide(t.plugin_with("frame", &["frame.x"], &[]).1, "frame.x", &[])
            .unwrap();
        let (_, mux) = t.plugin_with("mux", &["mux.x"], &["frame.x"]);
        serve_mux(mux, "mux.x", Commands::new(mux.service("frame.x").unwrap()).unwrap()).unwrap();
        const BEGIN: u32 = 1;
        const GO_ON: u32 = 2;
        const END: u32 = 3;
        // Both do the same, except that they begin with different things.
        let add = |name: &'static str, mine: u8| {
            let (plugin, ctx) = t.plugin_with(name, &[], &["mux.x"]);
            let handler = move |cmd: &mut Request| match cmd.opcode {
                BEGIN if cmd.data == [mine] => {
                    cmd.hold();
                    cmd.reply(&[mine]);
                    SdkFlow::Stop
                }
                GO_ON => {
                    cmd.reply(&[mine, cmd.held() as u8]);
                    SdkFlow::Stop
                }
                END => {
                    cmd.release();
                    SdkFlow::Continue
                }
                _ => SdkFlow::Continue,
            };
            Handlers::new(ctx.service("mux.x").unwrap()).unwrap().on_command(handler).unwrap();
            plugin
        };
        let low = add("low", 1);
        let _high = add("high", 2);
        let ask = |unit, opcode, data: &[u8]| {
            let mut out = [0; 2];
            let answer = x.dispatch(unit, opcode, data, &mut out, 0, true);
            out[..answer.len].to_vec()
        };
        let ask_at = |addr, opcode, data: &[u8]| {
            let mut out = [0; 2];
            let answer = x.dispatch_at(0, addr, opcode, data, &mut out, 0, true);
            out[..answer.len].to_vec()
        };
        assert_eq!(ask(0, GO_ON, &[]), [2, 0], "the usual order");
        assert_eq!(ask(0, BEGIN, &[1]), [1]);
        assert_eq!(ask(0, GO_ON, &[]), [1, 1], "it goes on with what it has begun");
        assert_eq!(ask(1, GO_ON, &[]), [2, 0], "another unit has nothing to do with it");
        assert_eq!(ask_at(8, GO_ON, &[]), [2, 0], "nor has another board on the line");
        assert_eq!(ask_at(8, BEGIN, &[1]), [1]);
        assert_eq!(ask_at(8, GO_ON, &[]), [1, 1], "which can be held, too");
        ask(0, END, &[]);
        assert_eq!(ask(0, GO_ON, &[]), [2, 0]);
        // It also ends when somebody else begins something,
        ask(0, BEGIN, &[1]);
        assert_eq!(ask(0, BEGIN, &[2]), [2]);
        assert_eq!(ask(0, GO_ON, &[]), [2, 1]);
        // when the game opens the device again, whatever board it was,
        ask(0, BEGIN, &[1]);
        ask_at(8, BEGIN, &[1]);
        x.opened(0, true);
        assert_eq!(ask(0, GO_ON, &[]), [2, 0]);
        assert_eq!(ask_at(8, GO_ON, &[]), [2, 0]);
        // and when the plugin stops.
        ask(0, BEGIN, &[1]);
        t.bus.remove_plugin(&low);
        assert_eq!(ask(0, GO_ON, &[]), [2, 0]);
    }

    #[test]
    fn nothing_yet_is_asked_again_so_whoever_has_something_answers_at_once() {
        use srs_plugin::command::{serve_mux_waiting, Wait};
        use std::sync::atomic::{AtomicU32, Ordering};
        use std::time::{Duration, Instant};
        const LOOK: u32 = 1;
        const OTHER: u32 = 2;
        let t = TestBus::new("", "");
        let x = Dispatcher::provide(t.plugin_with("frame", &["frame.x"], &[]).1, "frame.x", &[])
            .unwrap();
        let (_, mux) = t.plugin_with("mux", &["mux.x"], &["frame.x"]);
        let within = Duration::from_millis(500);
        let wait = Wait { addr: 0, opcode: LOOK, nothing: &[0], within };
        let commands = Commands::new(mux.service("frame.x").unwrap()).unwrap();
        serve_mux_waiting(mux, "mux.x", commands, Some(wait)).unwrap();
        // Asked last: there is nothing.
        let (_, ctx) = t.plugin_with("nothing", &[], &["mux.x"]);
        let handler = |cmd: &mut Request| {
            cmd.reply(&[0]);
            SdkFlow::Stop
        };
        Handlers::new(ctx.service("mux.x").unwrap()).unwrap().on_command(handler).unwrap();
        // Asked first: has something from the fifth time on.
        let asked = std::sync::Arc::new(AtomicU32::new(0));
        let (_, ctx) = t.plugin_with("something", &[], &["mux.x"]);
        let times = asked.clone();
        let handler = move |cmd: &mut Request| {
            if times.fetch_add(1, Ordering::SeqCst) + 1 < 5 {
                return SdkFlow::Continue;
            }
            cmd.reply(&[1]);
            SdkFlow::Stop
        };
        Handlers::new(ctx.service("mux.x").unwrap()).unwrap().on_command(handler).unwrap();
        let ask = |opcode| {
            asked.store(0, Ordering::SeqCst);
            let mut out = [0; 1];
            let start = Instant::now();
            let answer = x.dispatch(0, opcode, &[], &mut out, 0, true);
            (out[..answer.len].to_vec(), start.elapsed())
        };
        let (answer, took) = ask(LOOK);
        assert_eq!(answer, [1], "something once it is there");
        assert!(took < Duration::from_millis(300), "at once: {took:?}");
        assert_eq!(ask(OTHER).0, [0], "the others are not asked again");
        assert_eq!(asked.load(Ordering::SeqCst), 1);
        asked.store(u32::MIN, Ordering::SeqCst);
        // Nothing for good: the game hears so in time.
        let (_, ctx) = t.plugin_with("late", &[], &["mux.x"]);
        let handler = |cmd: &mut Request| match cmd.opcode {
            LOOK => {
                cmd.reply(&[0]);
                SdkFlow::Stop
            }
            _ => SdkFlow::Continue,
        };
        Handlers::new(ctx.service("mux.x").unwrap()).unwrap().on_command(handler).unwrap();
        let (answer, took) = ask(LOOK);
        assert_eq!(answer, [0]);
        assert!(took >= within - Duration::from_millis(20) && took < within * 2, "{took:?}");
    }

    #[test]
    fn plugins_read_their_own_section() {
        let config = "[a]\nport = 'COM3'\nled = 1\n[a.sub]\nn = 5\n[b]\nx = 1";
        let t = TestBus::new("SDEZ", config);
        let (_, ctx) = t.plugin_with("a", &[], &[]);
        let settings = ctx.settings();
        assert_eq!((ctx.name(), ctx.game_id()), ("a", "SDEZ"));
        assert_eq!(ctx.version(), SRS_VERSION);
        assert_eq!(settings.get("port"), Some("COM3".to_string()));
        assert_eq!(settings.get::<String>("name"), None);
        assert_eq!((settings.get::<bool>("led"), settings.get("led")), (None, Some(1u8)));
        assert_eq!(settings.section("sub").get("n"), Some(5));
        assert_eq!(settings.keys(), ["led", "port", "sub.n"]);
        assert_eq!(settings.section("sub").keys(), ["n"]);
    }

    #[test]
    fn abi_enumeration_descriptors_and_dotted_find_roundtrip() {
        use srs_plugin::control::{Control, ControlKind, Level};
        use srs_plugin::graph::MemberKind;

        let t = TestBus::new("", "");
        let (_p_raw, raw_ctx) = t.plugin_with("raw", &["raw"], &[]);
        let raw_exp = raw_ctx.provide("raw").unwrap();
        let _pin = raw_exp.state("switch.0.2").unwrap();
        raw_exp
            .describe(
                "switch.0.2",
                &Control::button().advanced().group("pins").order(2).text("en", "Pin 0.2", ""),
            )
            .unwrap();

        let (_p_game, game_ctx) = t.plugin_with("game", &["game"], &["raw"]);
        let game_exp = game_ctx.provide("game").unwrap();
        let raw_iface = game_ctx.service("raw").unwrap();
        game_exp
            .control(
                "btn.1",
                raw_iface.target("switch.0.2"),
                Control::button().group("1P").order(0).text("en", "Button 1", "Main"),
            )
            .unwrap();

        let (p_user, user_ctx) = t.plugin_with("user", &[], &["game"]);
        let graph = user_ctx.graph();
        let services = graph.services();
        assert_eq!(services.len(), 2);

        let btn = graph.find("game.btn.1").unwrap();
        assert_eq!(btn.kind, MemberKind::State);
        assert_eq!(btn.ref_target, Some(("raw".into(), "switch.0.2".into())));
        assert!(btn.readable);
        let ctrl = btn.control().unwrap();
        assert_eq!(
            (ctrl.kind, ctrl.level, ctrl.group.as_str(), ctrl.order),
            (ControlKind::Button, Level::Normal, "1P", 0)
        );

        let pin = graph.find("raw.switch.0.2").unwrap();
        assert_eq!(pin.control().unwrap().level, Level::Advanced);
        assert_eq!(graph.resolve_root("game", "btn.1").unwrap().id(), "raw.switch.0.2");

        let w1 = user_ctx.service("game").unwrap().writer("btn.1", "KeyW").unwrap();
        let w2 = user_ctx.service("game").unwrap().writer("btn.1", "KeyUp").unwrap();
        w1.set(&[1]);
        w2.set(&[0]);
        let mut rows = Vec::new();
        _pin.for_each_connection(|pid, cid, label, _, data| {
            rows.push((pid, cid, label.to_string(), data.to_vec()))
        });
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].0, p_user.id as u32);
        assert_eq!(rows[0].2, "KeyUp");
        assert_eq!(rows[0].3, [0]);
        assert_eq!(rows[1].2, "KeyW");
        assert_eq!(rows[1].3, [1]);

        let conns = graph.connections();
        assert_eq!(conns.len(), 2);
        assert!(conns
            .iter()
            .any(|c| c.label == "KeyW" && c.via_service == "game" && c.via_member == "btn.1"));
        assert!(conns
            .iter()
            .any(|c| c.label == "KeyUp" && c.via_service == "game" && c.via_member == "btn.1"));

        drop(w2);
        assert_eq!(graph.connections().len(), 1);
        let mut after_drop = Vec::new();
        _pin.for_each_connection(|_, _, label, _, data| {
            after_drop.push((label.to_string(), data.to_vec()))
        });
        assert_eq!(after_drop, [("KeyW".to_string(), vec![1])]);
    }

    #[test]
    fn event_ref_preserves_caller_identity_and_label_and_decodes_across_abi() {
        let t = TestBus::new("", "");
        let (p_io4, io4_ctx) = t.plugin_with("io4", &["io4"], &[]);
        let io4_exp = io4_ctx.provide("io4").unwrap();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let seen_clone = seen.clone();
        io4_exp
            .on("coin", move |sender, label, data| {
                seen_clone.lock().unwrap().push((sender, label.to_string(), data.to_vec()));
            })
            .unwrap();

        let (_p_game, game_ctx) = t.plugin_with("game", &["mai2"], &["io4"]);
        let game_exp = game_ctx.provide("mai2").unwrap();
        let io4_iface = game_ctx.service("io4").unwrap();
        game_exp
            .reference_with(
                "coin",
                io4_iface.target("coin"),
                |d| Some(if d.is_empty() { vec![0, 1, 0] } else { d.to_vec() }),
                |d| match *d {
                    [0, n, 0] if n > 0 => Some(vec![n]),
                    _ => None,
                },
            )
            .unwrap();

        let (p_sub, sub_ctx) = t.plugin_with("sub", &[], &["mai2"]);
        let decoded = Arc::new(Mutex::new(Vec::new()));
        let decoded_clone = decoded.clone();
        sub_ctx
            .service("mai2")
            .unwrap()
            .event("coin")
            .unwrap()
            .subscribe_sourced(move |sender, label, data| {
                decoded_clone.lock().unwrap().push((sender, label.to_string(), data.to_vec()));
            })
            .unwrap();

        let (p_kbd, kbd_ctx) = t.plugin_with("kbd", &[], &["mai2"]);
        let pub_h = kbd_ctx.service("mai2").unwrap().publisher("coin", "F3").unwrap();
        assert_eq!(pub_h.publish(&[]), 2);
        assert_eq!(pub_h.publish(&[1, 9, 0]), 2);
        p_io4.flush();
        p_sub.flush();

        assert_eq!(
            *seen.lock().unwrap(),
            [
                (p_kbd.id as u32, "F3".to_string(), vec![0, 1, 0]),
                (p_kbd.id as u32, "F3".to_string(), vec![1, 9, 0]),
            ]
        );
        assert_eq!(*decoded.lock().unwrap(), [(p_kbd.id as u32, "F3".to_string(), vec![1])]);
    }

    #[test]
    fn own_state_handles_are_shared_lazy_and_outlive_drops() {
        let t = TestBus::new("", "");
        let (_owner, owner_ctx) = t.plugin_with("owner", &["svc"], &[]);
        let slot = owner_ctx.provide("svc").unwrap().state("slot").unwrap();
        let (_user, user_ctx) = t.plugin_with("user", &[], &["svc"]);
        let svc = user_ctx.service("svc").unwrap();

        // Reading, however often, connects nothing.
        for _ in 0..3 {
            svc.state("slot").unwrap().for_each(|_| {});
        }
        assert!(t.bus.connections().is_empty());

        // Every unlabelled handle is the same one, connected once on the first write.
        let (a, b) = (svc.state("slot").unwrap(), svc.state("slot").unwrap());
        assert!(a.is_same(&b));
        a.set(&[1]);
        b.set(&[2]);
        assert_eq!(t.bus.connections().len(), 1);
        drop((a, b));
        let mut values = Vec::new();
        slot.for_each(|v| values.push(v.to_vec()));
        assert_eq!(values, [vec![2]]);

        // A labelled writer is a connection of its own, gone with the handle.
        let w = svc.writer("slot", "W").unwrap();
        assert_eq!(t.bus.connections().len(), 2);
        w.set(&[3]);
        drop(w);
        assert_eq!(t.bus.connections().len(), 1);
        values.clear();
        slot.for_each(|v| values.push(v.to_vec()));
        assert_eq!(values, [vec![2]]);
    }

    #[test]
    fn own_event_handles_are_shared_lazy_and_show_in_connections_and_describe() {
        let t = TestBus::new("", "");
        let (owner, owner_ctx) = t.plugin_with("owner", &["svc"], &[]);
        let received = Arc::new(Mutex::new(Vec::new()));
        let log = received.clone();
        let own_ev = owner_ctx
            .provide("svc")
            .unwrap()
            .on("ping", move |sender, label, data| {
                log.lock().unwrap().push((sender, label.to_string(), data.to_vec()));
            })
            .unwrap();
        let (user, user_ctx) = t.plugin_with("user", &[], &["svc"]);
        let svc = user_ctx.service("svc").unwrap();

        // Opening the unlabelled handle connects nothing until the first publish.
        let a = svc.event("ping").unwrap();
        let b = svc.publisher("ping", "").unwrap();
        assert!(a.is_same(&b));
        assert!(t.bus.connections().is_empty());

        assert_eq!(a.publish(&[1]), 1);
        owner.flush();
        assert_eq!(t.bus.connections().len(), 1);
        assert!(t.bus.describe().contains("conn ping <- user"));
        drop((a, b));
        // Unlabelled handle stays connected across drops until the plugin stops.
        assert_eq!(t.bus.connections().len(), 1);
        assert_eq!(svc.event("ping").unwrap().publish(&[2]), 1);
        owner.flush();

        // Labelled publisher opens a separate connection immediately and closes on drop.
        let labelled = svc.publisher("ping", "F3").unwrap();
        assert_eq!(t.bus.connections().len(), 2);
        assert!(t.bus.describe().contains("conn ping <- user [F3]"));
        assert_eq!(labelled.publish(&[3]), 1);
        owner.flush();
        drop(labelled);
        assert_eq!(t.bus.connections().len(), 1);

        assert_eq!(
            *received.lock().unwrap(),
            [
                (user.id as u32, "".to_string(), vec![1]),
                (user.id as u32, "".to_string(), vec![2]),
                (user.id as u32, "F3".to_string(), vec![3]),
            ]
        );
        t.bus.remove_plugin(&user);
        assert!(t.bus.connections().is_empty());
        // With no subscribers, publish returns 0.
        let (_other, other_ctx) = t.plugin_with("other", &["svc2"], &[]);
        let quiet = other_ctx.provide("svc2").unwrap().event("quiet").unwrap();
        assert_eq!(quiet.publish(&[9]), 0);
        drop(own_ev);
    }

    #[test]
    fn closing_labelled_handles_frees_bookkeeping_and_keeps_stale_handles_safe() {
        let t = TestBus::new("", "");
        let (_owner, owner_ctx) = t.plugin_with("owner", &["svc"], &[]);
        let exp = owner_ctx.provide("svc").unwrap();
        let _slot = exp.state("slot").unwrap();
        exp.on("ping", |_, _, _| {}).unwrap();

        let (user, user_ctx) = t.plugin_with("user", &[], &["svc"]);
        let svc = user_ctx.service("svc").unwrap();
        let baseline = user.owned_handle_count();

        for _ in 0..500 {
            let w = svc.writer("slot", "w").unwrap();
            assert!(w.set(&[1]) > 0);
            assert_eq!(user.owned_handle_count(), baseline + 1);
            drop(w);
            assert_eq!(user.owned_handle_count(), baseline);

            let p = svc.publisher("ping", "p").unwrap();
            assert_eq!(p.publish(&[2]), 1);
            assert_eq!(user.owned_handle_count(), baseline + 1);
            drop(p);
            assert_eq!(user.owned_handle_count(), baseline);
        }

        // Stale raw handles remain valid memory and safely return dead values after close.
        let raw_iface = unsafe { std::mem::transmute::<srs_plugin::Interface, *mut Handle>(svc) };
        let c_slot = CString::new("slot").unwrap();
        let c_ping = CString::new("ping").unwrap();
        let c_lbl = CString::new("lbl").unwrap();
        unsafe {
            let w_raw = (API.open_writer)(raw_iface, c_slot.as_ptr(), c_lbl.as_ptr());
            assert!(!w_raw.is_null());
            assert!((API.state_set)(w_raw, [9u8].as_ptr(), 1) > 0);
            assert_eq!(user.owned_handle_count(), baseline + 1);
            (API.state_close)(w_raw);
            assert_eq!(user.owned_handle_count(), baseline);
            assert_eq!((API.state_set)(w_raw, [9u8].as_ptr(), 1), 0);
            (API.state_release)(w_raw);
            (API.state_for_each)(w_raw, None, std::ptr::null_mut());

            let p_raw = (API.open_publisher)(raw_iface, c_ping.as_ptr(), c_lbl.as_ptr());
            assert!(!p_raw.is_null());
            assert_eq!((API.publish)(p_raw, [9u8].as_ptr(), 1), 1);
            assert_eq!(user.owned_handle_count(), baseline + 1);
            (API.event_close)(p_raw);
            assert_eq!(user.owned_handle_count(), baseline);
            assert_eq!((API.publish)(p_raw, [9u8].as_ptr(), 1), 0);
        }
    }
}
