//! Host side of the plugin interface: turns C calls into bus calls.

use std::ffi::{c_char, c_void, CStr, CString};
use std::sync::{Arc, Mutex, RwLock};

use windows_sys::core::HRESULT;
use windows_sys::Win32::Foundation::{E_HANDLE, E_INVALIDARG, S_FALSE, S_OK};

use bus::{
    Bus, Command, CommandChannel, DeviceHook, DeviceRef, Event, Hook, HookBuf, HookFlow,
    HookOutcome, Interface, MapFn, Member, Plugin, RawDevice, State, Transport,
};
use srs_plugin::abi::{
    DEV_HOOK_COMMAND, DEV_HOOK_REPLY,
    Api, CCommand, CRawDevice, CommandFn, DataFn, Handle, HookFn, InitFn, LoaderFn, MapStateFn,
    SourceDataFn, SourcedDataFn, StopFn, UpdateFn, WriteBytesFn, ABI_VERSION, HOOK_OUT_MODIFIED, HOOK_OUT_STOPPED,
    HOOK_STOP, TRANSPORT_FLAG_THROTTLE_ASYNC_READ, TRANSPORT_HID, TRANSPORT_IOCTL,
    TRANSPORT_NET, TRANSPORT_SERIAL, TRANSPORT_VIRTUAL,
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
    update: Mutex<Option<(UpdateFn, Ctx)>>,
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
        update.is_some_and(|(cb, ctx)| unsafe { cb(ctx.get()) } == S_OK)
    }
}

/// Turns files into plugins, see `add_loader`.
#[derive(Clone)]
pub struct Loader {
    pub plugin: Arc<Plugin>,
    pub callback: LoaderFn,
    pub ctx: Ctx,
}

static API: Api = Api {
    struct_size: std::mem::size_of::<Api>() as u32,
    abi_version: ABI_VERSION,
    srs_version: version_code(SRS_VERSION),
    log,
    game_id,
    plugin_name,
    get_state,
    send,
    subscribe,
    add_state,
    on_input,
    add_event,
    state_set,
    state_release,
    state_for_each,
    publish,
    get_device,
    claim_device,
    add_loader,
    plugin_id,
    state_set_rev,
    state_for_each_source,
    add_mapped_state,
    open_service,
    resolve_service,
    service_provider,
    add_hook,
    get_hook,
    hook_attach,
    hook_is_empty,
    hook_run,
    hook_call_provider,
    get_event,
    event_subscribe_sourced,
    event_has_subscribers,
    register_transport,
    add_command_channel,
    get_command_channel,
    set_command_name,
    channel_hook,
    channel_event,
    channel_dispatch,
    has_member,
    on_stop,
    is_stopping,
    when,
    get_setting,
    setting_keys,
    on_update,
};

/// A handle together with what it stands for and whose it is.
#[repr(C)]
struct Object<T> {
    owner: Owner,
    /// `None` once the owner has stopped. Plugins may keep handles, and their threads may use them
    /// at the wrong time, so these few bytes are never freed.
    inner: RwLock<Option<T>>,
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
    }));
    plugin.own_handle(move || drop(object.inner.write().unwrap().take()));
    (object as *const Object<T>).cast_mut().cast()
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
pub struct HostState {
    pub context: &'static Context,
    pub live: Arc<Live>,
    /// Services it has declared.
    pub provides: Arc<[String]>,
    pub imports: Arc<[String]>,
    /// If it is another instance of this plugin, see `Spec`.
    pub copy_of: Option<Arc<str>>,
}

pub fn make_host(
    plugin: &Arc<Plugin>,
    context: &'static Context,
    live: Arc<Live>,
    spec: &Spec,
) -> *mut Handle {
    let state = HostState {
        context,
        live,
        provides: spec.provides.clone().into(),
        imports: spec.uses.clone().into(),
        copy_of: spec.copy_of.as_deref().map(Arc::from),
    };
    make(plugin, state)
}

type HostObject = HostState;
#[derive(Clone)]
struct InterfaceState {
    interface: Arc<Interface>,
    bus: &'static Bus,
}

impl std::ops::Deref for InterfaceState {
    type Target = Arc<Interface>;
    fn deref(&self) -> &Self::Target {
        &self.interface
    }
}

type InterfaceObject = InterfaceState;
type StateObject = Arc<State>;
type EventObject = Arc<Event>;
type HookObject = Arc<Hook>;
type DeviceObject = DeviceRef;
type CommandChannelObject = Arc<CommandChannel>;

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
pub struct Ctx(pub *mut c_void);
unsafe impl Send for Ctx {}
unsafe impl Sync for Ctx {}

impl Ctx {
    pub fn get(self) -> *mut c_void {
        self.0
    }
}

fn data_callback(cb: DataFn, ctx: *mut c_void) -> bus::DataFn {
    let ctx = Ctx(ctx);
    Arc::new(move |data| unsafe { cb(ctx.get(), data.as_ptr(), data.len()) })
}

fn sourced_data_callback(cb: SourcedDataFn, ctx: *mut c_void) -> bus::SourcedDataFn {
    let ctx = Ctx(ctx);
    Arc::new(move |sender, data| unsafe { cb(ctx.get(), sender, data.as_ptr(), data.len()) })
}

unsafe extern "C" fn host_write_hook_buf(ctx: *mut c_void, data: *const u8, len: usize) {
    let buf = &mut *(ctx as *mut HookBuf<'_>);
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

unsafe extern "C" fn plugin_id(host: *mut Handle) -> u32 {
    (&*host.cast::<Owner>()).plugin.id as u32
}

unsafe extern "C" fn plugin_name(host: *mut Handle) -> *const c_char {
    (&*host.cast::<Owner>()).plugin.c_name.as_ptr()
}

unsafe extern "C" fn game_id(host: *mut Handle) -> *const c_char {
    match get::<HostObject>(host) {
        Some(host) => host.inner.context.game_id.read().unwrap().as_ptr(),
        None => c"".as_ptr(),
    }
}

unsafe extern "C" fn open_service(host: *mut Handle, name: *const c_char) -> *mut Handle {
    let host = live!(HostObject, host);
    let mut name = text(name);
    // The plugin does not know that it is another instance, so it uses its own name.
    if host.inner.copy_of.as_deref() == Some(name) {
        name = &host.plugin.name;
    }
    if !host.inner.provides.iter().any(|s| s == name) {
        dprintf!("Plugins: {} has not declared to provide '{name}'\n", host.plugin.file);
        return std::ptr::null_mut();
    }
    match host.inner.context.bus.provide_service(&host.plugin, name) {
        Some(interface) => make(&host.plugin, InterfaceState { interface, bus: host.inner.context.bus }),
        None => std::ptr::null_mut(),
    }
}

unsafe extern "C" fn resolve_service(host: *mut Handle, name: *const c_char) -> *mut Handle {
    let host = live!(HostObject, host);
    let name = text(name);
    if !host.inner.imports.iter().any(|s| s == name) {
        dprintf!("Plugins: {} has not declared to use '{name}'\n", host.plugin.file);
        return std::ptr::null_mut();
    }
    match host.inner.context.bus.service(name) {
        Some(interface) => make(&host.plugin, InterfaceState { interface, bus: host.inner.context.bus }),
        None => std::ptr::null_mut(),
    }
}

unsafe extern "C" fn service_provider(
    host: *mut Handle,
    name: *const c_char,
    out: *mut c_char,
    cap: usize,
) -> usize {
    let host = live!(HostObject, host);
    match host.inner.context.bus.service_provider(text(name)) {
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

/// Whatever the plugin sets through the handle goes away with the plugin.
fn make_state(plugin: &Arc<Plugin>, state: Arc<State>) -> *mut Handle {
    let (target, owner) = (state.clone(), plugin.clone());
    plugin.own(move || target.release(&owner));
    make(plugin, state)
}

unsafe extern "C" fn get_state(interface: *mut Handle, name: *const c_char) -> *mut Handle {
    let (interface, name) = (live!(InterfaceObject, interface), text(name));
    if let Some(Member::State(state)) = interface.inner.member(name) {
        return make_state(&interface.plugin, state);
    }
    missing(&interface, "state", name);
    std::ptr::null_mut()
}

unsafe extern "C" fn get_event(interface: *mut Handle, name: *const c_char) -> *mut Handle {
    let (interface, name) = (live!(InterfaceObject, interface), text(name));
    if let Some(Member::Event(event)) = interface.inner.member(name) {
        return make(&interface.plugin, event);
    }
    missing(&interface, "event", name);
    std::ptr::null_mut()
}

unsafe extern "C" fn get_hook(interface: *mut Handle, name: *const c_char) -> *mut Handle {
    let (interface, name) = (live!(InterfaceObject, interface), text(name));
    if let Some(Member::Hook(hook)) = interface.inner.member(name) {
        return make(&interface.plugin, hook);
    }
    missing(&interface, "hook", name);
    std::ptr::null_mut()
}

unsafe extern "C" fn send(
    interface: *mut Handle,
    input: *const c_char,
    data: *const u8,
    len: usize,
) -> HRESULT {
    let (interface, input) = (live!(InterfaceObject, interface, E_HANDLE), text(input));
    let sent = interface.inner.send(input, bytes(data, len));
    if !sent {
        missing(&interface, "input", input);
    }
    result(sent)
}

unsafe extern "C" fn subscribe(
    interface: *mut Handle,
    event: *const c_char,
    cb: Option<DataFn>,
    ctx: *mut c_void,
) -> HRESULT {
    let (interface, name) = (live!(InterfaceObject, interface, E_HANDLE), text(event));
    let (Some(Member::Event(event)), Some(cb)) = (interface.inner.member(name), cb) else {
        missing(&interface, "event", name);
        return E_INVALIDARG;
    };
    event.subscribe(&interface.plugin, data_callback(cb, ctx));
    S_OK
}

unsafe extern "C" fn event_subscribe_sourced(
    event: *mut Handle,
    cb: Option<SourcedDataFn>,
    ctx: *mut c_void,
) -> HRESULT {
    let Some(cb) = cb else {
        return E_INVALIDARG;
    };
    let ev = live!(EventObject, event, E_HANDLE);
    ev.inner.subscribe_sourced(&ev.plugin, sourced_data_callback(cb, ctx));
    S_OK
}

unsafe extern "C" fn event_has_subscribers(event: *mut Handle) -> i32 {
    live!(EventObject, event).inner.has_subscribers() as i32
}


unsafe extern "C" fn add_state(export: *mut Handle, name: *const c_char) -> *mut Handle {
    let (export, state) = (live!(InterfaceObject, export), StateObject::default());
    match export.inner.add(text(name), Member::State(state.clone())) {
        true => make_state(&export.plugin, state),
        false => std::ptr::null_mut(),
    }
}

unsafe extern "C" fn add_hook(export: *mut Handle, name: *const c_char) -> *mut Handle {
    let (export, hook) = (live!(InterfaceObject, export), HookObject::default());
    match export.inner.add(text(name), Member::Hook(hook.clone())) {
        true => make(&export.plugin, hook),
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
    ctx: *mut c_void,
) -> HRESULT {
    let Some(cb) = cb else {
        return E_INVALIDARG;
    };
    let hook = live!(HookObject, hook, E_HANDLE);
    let ctx = Ctx(ctx);
    let handler: bus::HookFn = Arc::new(move |buf: &mut HookBuf<'_>| {
        let slice = buf.as_slice();
        let (ptr, len) = (slice.as_ptr(), slice.len());
        let code = unsafe {
            cb(
                ctx.get(),
                ptr,
                len,
                host_write_hook_buf,
                buf as *mut HookBuf<'_> as *mut c_void,
            )
        };
        if code == HOOK_STOP { HookFlow::Stop } else { HookFlow::Continue }
    });
    hook.inner.attach(&hook.plugin, handler);
    S_OK
}

unsafe extern "C" fn hook_is_empty(hook: *mut Handle) -> i32 {
    live!(HookObject, hook).inner.is_empty() as i32
}

unsafe extern "C" fn hook_run(
    hook: *mut Handle,
    input: *const u8,
    input_len: usize,
    out_provider: *mut u32,
    write_out: WriteBytesFn,
    write_ctx: *mut c_void,
) -> i32 {
    let hook = live!(HookObject, hook);
    let mut buf = HookBuf::small(bytes(input, input_len));
    let outcome = hook.inner.run_buf(&mut buf);
    if outcome.modified || outcome.stopped_by.is_some() {
        let out = buf.as_slice();
        write_out(write_ctx, out.as_ptr(), out.len());
    }
    encode_outcome(outcome, out_provider)
}

unsafe extern "C" fn hook_call_provider(
    hook: *mut Handle,
    provider: u32,
    input: *const u8,
    input_len: usize,
    write_out: WriteBytesFn,
    write_ctx: *mut c_void,
) -> i32 {
    let hook = live!(HookObject, hook);
    let (outcome, out) = hook.inner.call_provider(provider, bytes(input, input_len));
    if outcome.modified || outcome.stopped_by.is_some() {
        write_out(write_ctx, out.as_ptr(), out.len());
    }
    encode_outcome(outcome, std::ptr::null_mut())
}

unsafe extern "C" fn on_input(
    export: *mut Handle,
    name: *const c_char,
    cb: Option<DataFn>,
    ctx: *mut c_void,
) -> HRESULT {
    let Some(cb) = cb else {
        return E_INVALIDARG;
    };
    let member = Member::Input(data_callback(cb, ctx));
    result(live!(InterfaceObject, export, E_HANDLE).inner.add(text(name), member))
}

unsafe extern "C" fn add_event(export: *mut Handle, name: *const c_char) -> *mut Handle {
    let (export, event) = (live!(InterfaceObject, export), EventObject::default());
    match export.inner.add(text(name), Member::Event(event.clone())) {
        true => make(&export.plugin, event),
        false => std::ptr::null_mut(),
    }
}

unsafe extern "C" fn add_mapped_state(
    export: *mut Handle,
    name: *const c_char,
    target: *mut Handle,
    cb: Option<MapStateFn>,
    ctx: *mut c_void,
) -> *mut Handle {
    if target.is_null() {
        return std::ptr::null_mut();
    }
    let export = live!(InterfaceObject, export);
    let target = live!(StateObject, target).inner.clone();
    let map: Option<MapFn> = cb.map(|cb| {
        let ctx = Ctx(ctx);
        Arc::new(move |data: &[u8]| {
            let cap = data.len().max(256);
            let mut out = vec![0u8; cap];
            let mut out_len = 0usize;
            let ok = unsafe {
                cb(ctx.get(), data.as_ptr(), data.len(), out.as_mut_ptr(), cap, &mut out_len)
            };
            if ok == 0 {
                return None;
            }
            out.truncate(out_len.min(cap));
            Some(out)
        }) as MapFn
    });
    let map = map.map(|map| (export.plugin.clone(), map));
    let state = Arc::new(State::mapped(target, map));
    match export.inner.add(text(name), Member::State(state.clone())) {
        true => make_state(&export.plugin, state),
        false => std::ptr::null_mut(),
    }
}

unsafe extern "C" fn state_set(state: *mut Handle, data: *const u8, len: usize) {
    let state = live!(StateObject, state);
    state.inner.set(&state.plugin, bytes(data, len));
}

unsafe extern "C" fn state_set_rev(state: *mut Handle, data: *const u8, len: usize) -> u64 {
    let state = live!(StateObject, state);
    state.inner.set(&state.plugin, bytes(data, len))
}

unsafe extern "C" fn state_release(state: *mut Handle) {
    let state = live!(StateObject, state);
    state.inner.release(&state.plugin);
}

unsafe extern "C" fn state_for_each(state: *mut Handle, cb: Option<DataFn>, ctx: *mut c_void) {
    if let Some(cb) = cb {
        live!(StateObject, state).inner.for_each(|_, _, value| cb(ctx, value.as_ptr(), value.len()));
    }
}

unsafe extern "C" fn state_for_each_source(
    state: *mut Handle,
    cb: Option<SourceDataFn>,
    ctx: *mut c_void,
) {
    if let Some(cb) = cb {
        live!(StateObject, state)
            .inner
            .for_each(|source, rev, value| cb(ctx, source, rev, value.as_ptr(), value.len()));
    }
}

unsafe extern "C" fn publish(event: *mut Handle, data: *const u8, len: usize) {
    let ev = live!(EventObject, event);
    ev.inner.publish_from(ev.plugin.id as u32, bytes(data, len));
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
    match iface.inner.bus.device(&iface.plugin, &name) {
        Some(device) => make(&iface.plugin, device),
        None => std::ptr::null_mut(),
    }
}

unsafe extern "C" fn register_transport(
    host: *mut Handle,
    id: *const c_char,
    kind: u32,
    path: *const c_char,
    port: u32,
    baud: u32,
    flags: u32,
) -> *mut Handle {
    let host = live!(HostObject, host);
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
    host.inner.context.bus.register_device_of(&host.plugin, id, transport);
    match host.inner.context.bus.device(&host.plugin, id) {
        Some(device) => make(&host.plugin, device),
        None => std::ptr::null_mut(),
    }
}

unsafe extern "C" fn has_member(interface: *mut Handle, name: *const c_char) -> i32 {
    live!(InterfaceObject, interface).inner.member(text(name)).is_some() as i32
}

unsafe extern "C" fn add_command_channel(export: *mut Handle, name: *const c_char) -> *mut Handle {
    let export = live!(InterfaceObject, export);
    let member_name = text(name);
    let svc_short = &export.inner.name;
    let ch_name = if member_name == "commands" {
        svc_short.to_string()
    } else {
        format!("{svc_short}.{member_name}")
    };
    let ch = Arc::new(CommandChannel::new(&ch_name));
    match export.inner.add(member_name, Member::Command(ch.clone())) {
        true => make(&export.plugin, ch),
        false => std::ptr::null_mut(),
    }
}

unsafe extern "C" fn get_command_channel(
    interface: *mut Handle,
    name: *const c_char,
) -> *mut Handle {
    let (interface, name) = (live!(InterfaceObject, interface), text(name));
    if let Some(Member::Command(ch)) = interface.inner.member(name) {
        return make(&interface.plugin, ch);
    }
    missing(&interface, "command channel", name);
    std::ptr::null_mut()
}

unsafe extern "C" fn set_command_name(channel: *mut Handle, opcode: u32, name: *const c_char) {
    live!(CommandChannelObject, channel).inner.set_command_name(opcode, text(name));
}

unsafe extern "C" fn channel_hook(
    channel: *mut Handle,
    which: u8,
    cb: Option<CommandFn>,
    ctx: *mut c_void,
) -> HRESULT {
    let (ch, ctx) = (live!(CommandChannelObject, channel, E_HANDLE), Ctx(ctx));
    let Some(cb) = cb else {
        return E_INVALIDARG;
    };
    let kind = match which {
        DEV_HOOK_COMMAND => DeviceHook::Command,
        DEV_HOOK_REPLY => DeviceHook::Reply,
        _ => return E_INVALIDARG,
    };
    let handler = move |cmd: &mut Command| unsafe { call_command(cb, ctx.get(), cmd) };
    ch.inner.attach_hook(kind, &ch.plugin, Arc::new(handler));
    S_OK
}

unsafe extern "C" fn channel_event(channel: *mut Handle) -> *mut Handle {
    let ch = live!(CommandChannelObject, channel);
    make(&ch.plugin, ch.inner.command_event())
}

thread_local! {
    static DISPATCH_BUF: std::cell::RefCell<Vec<u8>> =
        std::cell::RefCell::new(Vec::with_capacity(256));
}

unsafe extern "C" fn channel_dispatch(channel: *mut Handle, c_cmd: *mut CCommand) -> i32 {
    if c_cmd.is_null() {
        return 0;
    }
    let ch = live!(CommandChannelObject, channel);
    let c = &mut *c_cmd;
    let data = bytes(c.data, c.len);
    let buf = DISPATCH_BUF
        .with(|cell| cell.try_borrow_mut().ok().map(|mut v| std::mem::take(&mut *v)))
        .unwrap_or_default();
    let mut cmd = Command::with_buffer(data, c.out_cap, buf);
    cmd.status = c.status;
    cmd.reply = c.reply != 0;
    let handled = ch.inner.dispatch(c.unit, c.opcode, &mut cmd);
    c.status = cmd.status;
    c.reply = cmd.reply as u32;
    c.handled = handled as u32;
    let n = cmd.out.len().min(c.out_cap);
    if n > 0 && !c.out.is_null() {
        std::ptr::copy_nonoverlapping(cmd.out.as_ptr(), c.out, n);
    }
    c.out_len = n;
    let returned = cmd.into_out();
    DISPATCH_BUF.with(|cell| {
        if let Ok(mut v) = cell.try_borrow_mut() {
            if returned.capacity() >= v.capacity() {
                *v = returned;
            }
        }
    });
    handled as i32
}
unsafe fn call_command(cb: CommandFn, ctx: *mut c_void, cmd: &mut Command) -> HookFlow {
    let out_len = cmd.out.len();
    cmd.out.resize(cmd.out_cap, 0);
    let mut c = CCommand {
        struct_size: std::mem::size_of::<CCommand>() as u32,
        opcode: cmd.opcode,
        unit: cmd.unit,
        status: cmd.status,
        reply: cmd.reply as u32,
        handled: cmd.handled() as u32,
        data: cmd.data.as_ptr(),
        len: cmd.data.len(),
        out: cmd.out.as_mut_ptr(),
        out_cap: cmd.out_cap,
        out_len,
    };
    let flow = cb(ctx, &mut c);
    cmd.out.truncate(c.out_len.min(cmd.out_cap));
    cmd.status = c.status;
    cmd.reply = c.reply != 0;
    if flow == HOOK_STOP { HookFlow::Stop } else { HookFlow::Continue }
}

unsafe extern "C" fn claim_device(device: *mut Handle, raw: *const CRawDevice) -> HRESULT {
    if raw.is_null() || ((*raw).struct_size as usize) < std::mem::size_of::<CRawDevice>() {
        return E_INVALIDARG;
    }
    let device = live!(DeviceObject, device, E_HANDLE);
    result(device.inner.claim(&device.plugin, Arc::new(Raw(*raw))))
}

unsafe extern "C" fn add_loader(
    host: *mut Handle,
    cb: Option<LoaderFn>,
    ctx: *mut c_void,
) -> HRESULT {
    let host = live!(HostObject, host, E_HANDLE);
    let Some(callback) = cb else {
        return E_INVALIDARG;
    };
    let (plugin, ctx) = (host.plugin.clone(), Ctx(ctx));
    let context = host.inner.context;
    let owner = plugin.clone();
    context.loaders.lock().unwrap().push(Loader { plugin, callback, ctx });
    owner.clone().own(move || {
        context.loaders.lock().unwrap().retain(|loader| !Arc::ptr_eq(&loader.plugin, &owner));
    });
    S_OK
}

unsafe extern "C" fn on_stop(
    handle: *mut Handle,
    cb: Option<StopFn>,
    ctx: *mut c_void,
) -> HRESULT {
    let (Some(owner), Some(cb)) = (handle.cast::<Owner>().as_ref(), cb) else {
        return E_INVALIDARG;
    };
    let ctx = Ctx(ctx);
    match owner.plugin.on_stop(move || unsafe { cb(ctx.get()) } >= 0) {
        true => S_OK,
        false => E_HANDLE,
    }
}

unsafe extern "C" fn when(
    host: *mut Handle,
    services: *const *const c_char,
    count: usize,
    init: Option<InitFn>,
    ctx: *mut c_void,
) -> HRESULT {
    let host = live!(HostObject, host, E_HANDLE);
    let Some(init) = init else {
        return E_INVALIDARG;
    };
    if services.is_null() || count == 0 {
        return E_INVALIDARG;
    }
    let services = std::slice::from_raw_parts(services, count);
    let spec = Spec {
        order: host.plugin.order,
        file: host.plugin.file.clone(),
        name: host.plugin.name.clone(),
        copy_of: None,
        settings: Arc::new([]),
        version: String::new(),
        games: Vec::new(),
        min_srs: String::new(),
        provides: Vec::new(),
        uses: services.iter().map(|s| text(*s).to_string()).collect(),
        resident: false,
        init,
        init_ctx: Ctx(ctx),
    };
    host.inner.context.instances.when(host.plugin, spec);
    S_OK
}

unsafe extern "C" fn get_setting(
    host: *mut Handle,
    key: *const c_char,
    write_out: WriteBytesFn,
    write_ctx: *mut c_void,
) -> i32 {
    let host = live!(HostObject, host);
    let values = host.inner.live.values.read().unwrap().clone();
    let Some(value) = values.get(text(key)).map(|value| value.encode()) else {
        return 0;
    };
    write_out(write_ctx, value.as_ptr(), value.len());
    1
}

unsafe extern "C" fn setting_keys(
    host: *mut Handle,
    write_out: WriteBytesFn,
    write_ctx: *mut c_void,
) {
    let host = live!(HostObject, host);
    let values = host.inner.live.values.read().unwrap().clone();
    let keys = values.keys().map(String::as_str).collect::<Vec<_>>().join("\n");
    write_out(write_ctx, keys.as_ptr(), keys.len());
}

unsafe extern "C" fn on_update(
    host: *mut Handle,
    cb: Option<UpdateFn>,
    ctx: *mut c_void,
) -> HRESULT {
    let host = live!(HostObject, host, E_HANDLE);
    *host.inner.live.update.lock().unwrap() = cb.map(|cb| (cb, Ctx(ctx)));
    S_OK
}

unsafe extern "C" fn is_stopping(handle: *mut Handle) -> i32 {
    handle.cast::<Owner>().as_ref().is_none_or(|owner| !owner.plugin.alive()) as i32
}

struct Raw(CRawDevice);

// The plugin promises that `ctx` and the callbacks may be used from any thread.
unsafe impl Send for Raw {}
unsafe impl Sync for Raw {}

impl RawDevice for Raw {
    fn on_open(&self) -> HRESULT {
        self.0.on_open.map_or(S_OK, |f| unsafe { f(self.0.ctx) })
    }

    fn on_close(&self) {
        if let Some(f) = self.0.on_close {
            unsafe { f(self.0.ctx) }
        }
    }

    fn on_write(&self, data: &[u8]) -> HRESULT {
        let ctx = self.0.ctx;
        self.0.on_write.map_or(S_OK, |f| unsafe { f(ctx, data.as_ptr(), data.len()) })
    }

    fn on_read(&self, out: &mut [u8]) -> Result<usize, HRESULT> {
        let Some(f) = self.0.on_read else {
            return Ok(0);
        };
        let mut n = 0;
        match unsafe { f(self.0.ctx, out.as_mut_ptr(), out.len(), &mut n) } {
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
        match unsafe { f(self.0.ctx, code, din, data.len(), dout, cap, &mut n) } {
            hr if hr < 0 || hr == S_FALSE => Err(hr),
            _ => Ok(n.min(cap)),
        }
    }
}

/// Runs plugins written with the SDK against a bus of their own.
pub mod test {
    use super::*;
    use crate::config::{self, Setting};
    use srs_plugin::Host;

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

        pub fn plugin(&self, name: &str) -> (Arc<Plugin>, Host) {
            self.plugin_with(name, &[], &[])
        }

        pub fn plugin_with(
            &self,
            name: &str,
            provides: &[&str],
            imports: &[&str],
        ) -> (Arc<Plugin>, Host) {
            let plugin = self.bus.add_plugin(name, name).unwrap();
            let host = unsafe {
                // Whatever is in its section, as it has not described its settings.
                let any = Setting {
                    key: "*".into(),
                    doc: String::new(),
                    kind: srs_plugin::abi::VALUE_ANY,
                    default: None,
                    hidden: false,
                    range: (i64::MIN, i64::MAX),
                };
                let names = [name.to_string()].into();
                let values = config::resolve(name, &[any], &self.context.doc(), &names).0;
                let mut spec = crate::loader::builtin_spec(|reg| reg.on_init(|_| Ok(())));
                spec.provides = provides.iter().map(|s| s.to_string()).collect();
                spec.uses = imports.iter().map(|s| s.to_string()).collect();
                Host::from_raw(make_host(
                    &plugin,
                    self.context,
                    Arc::new(Live::new(values)),
                    &spec,
                ))
            };
            (plugin, host)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::test::TestBus;
    use super::*;
    use srs_plugin::{Flow as SdkFlow, HookOutcome as SdkOutcome};

    #[test]
    fn plugins_offer_services_to_each_other() {
        let t = TestBus::new("", "");
        let (phone, phone_host) = t.plugin_with("phone", &["remote"], &[]);
        let (user, user_host) = t.plugin_with("user", &[], &["remote"]);
        let log = Arc::new(Mutex::new(Vec::new()));

        let export = phone_host.provide("remote").unwrap();
        let seen = log.clone();
        export.input("vibrate", move |data| seen.lock().unwrap().push(data.to_vec())).unwrap();
        let connected = export.event("connected").unwrap();
        let mode = export.state("mode").unwrap();

        let remote = user_host.service("remote").unwrap();
        let seen = log.clone();
        remote.subscribe("connected", move |data| seen.lock().unwrap().push(data.to_vec())).unwrap();
        remote.send("vibrate", &[1]).unwrap();
        phone.flush();
        connected.publish(&[2]);
        user.flush();
        assert_eq!(*log.lock().unwrap(), [[1], [2]]);

        let rev = remote.state("mode").unwrap().set(&[7]);
        assert!(rev > 0);
        let mut values = Vec::new();
        mode.for_each(|data| values.push(data.to_vec()));
        assert_eq!(values, [[7]]);

        let mut sourced = Vec::new();
        mode.for_each_source(|src, r, data| sourced.push((src, r, data.to_vec())));
        assert_eq!(sourced, [(user_host.id(), rev, vec![7])]);

        let (mid, mid_host) = t.plugin_with("mid", &["view"], &["remote"]);
        let mid_export = mid_host.provide("view").unwrap();
        let target = mid_host.service("remote").unwrap().state("mode").unwrap();
        mid_export
            .map_state("doubled", target, |d| Some(vec![d.first().copied().unwrap_or(0) * 2]))
            .unwrap();
        let (top, top_host) = t.plugin_with("top", &[], &["view"]);
        let _ = (mid, top);
        let doubled = top_host.service("view").unwrap().state("doubled").unwrap();
        let rev2 = doubled.set(&[11]);
        let mut sourced = Vec::new();
        mode.for_each_source(|src, r, data| sourced.push((src, r, data.to_vec())));
        assert_eq!(sourced, [(top_host.id(), rev2, vec![22]), (user_host.id(), rev, vec![7])]);
        doubled.release();
        let mut sourced = Vec::new();
        mode.for_each_source(|src, r, data| sourced.push((src, r, data.to_vec())));
        assert_eq!(sourced, [(user_host.id(), rev, vec![7])]);

        assert!(remote.send("connected", &[]).is_err());
        assert!(remote.subscribe("vibrate", |_| {}).is_err());
        assert!(remote.state("nope").is_err());
        assert!(phone_host.service("nothing").is_err());
    }

    #[test]
    fn services_hooks_and_open_events_work_across_c_abi() {
        let t = TestBus::new("", "");
        let (owner, owner_host) = t.plugin_with("shell", &["demo"], &[]);
        let (p1, p1_host) = t.plugin_with("p1", &["demo"], &["demo"]);
        let (p2, p2_host) = t.plugin_with("p2", &[], &["demo"]);

        let svc = owner_host.provide("demo").unwrap();
        // Undeclared token 2 fails, and duplicate provide by p1 fails.
        assert!(owner_host.provide("other").is_err());
        assert!(p1_host.provide("demo").is_err());
        assert!(owner_host.service("demo").is_err());
        assert_eq!(p1_host.service_provider("demo").as_deref(), Some("shell"));

        let work = svc.hook("work").unwrap();
        assert!(work.is_empty());
        let ev = svc.event("broadcast").unwrap();

        // Any plugin can subscribe AND publish on an open event, with sender ID tracked.
        let seen = Arc::new(Mutex::new(Vec::new()));
        let s1 = seen.clone();
        ev.subscribe_sourced(move |sender, data| {
            s1.lock().unwrap().push((sender, data.to_vec()));
        })
        .unwrap();

        let p1_svc = p1_host.service("demo").unwrap();
        p1_svc.event("broadcast").unwrap().publish(b"from-p1");
        owner.flush();
        assert_eq!(*seen.lock().unwrap(), vec![(p1_host.id(), b"from-p1".to_vec())]);

        // Single-chain hook across C ABI (p2 -> p1 -> default) with call_provider.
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
        p2_host.service("demo")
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
            (SdkOutcome { stopped_by: Some(owner_host.id()), modified: true }, vec![13, 15, 17])
        );
        assert_eq!(
            work.call_provider(owner_host.id(), &[9, 9]),
            (SdkOutcome { stopped_by: Some(owner_host.id()), modified: true }, vec![19, 19])
        );
        let _ = (p1, p2);
    }

    #[test]
    fn requests_go_through_the_c_interface() {
        let t = TestBus::new("", "");
        let (_, proto_host) = t.plugin_with("proto", &["protocol.x"], &[]);
        let proto_svc = proto_host.provide("protocol.x").unwrap();
        let ch = proto_svc.command_channel("commands").unwrap();
        ch.set_command_names(&[(1, "echo"), (2, "base")]);

        let (_, base_host) = t.plugin_with("base", &[], &["protocol.x"]);
        srs_plugin::Protocol::new(base_host.service("protocol.x").unwrap())
            .unwrap()
            .on_command(|cmd| match cmd.opcode {
                1 => {
                    cmd.reply(&[0xEE]);
                    srs_plugin::Flow::Stop
                }
                2 => {
                    cmd.reply(&[0xBB]);
                    srs_plugin::Flow::Stop
                }
                _ => srs_plugin::Flow::Continue,
            })
            .unwrap();

        let (_, host) = t.plugin_with("a", &[], &["protocol.x"]);
        let x = srs_plugin::Protocol::new(host.service("protocol.x").unwrap())
            .unwrap();
        x.on_command(|cmd| match cmd.opcode {
            1 if cmd.data.is_empty() => srs_plugin::Flow::Continue,
            1 => {
                cmd.reply(cmd.data);
                cmd.set_status(5u8);
                cmd.set_reply(false);
                srs_plugin::Flow::Stop
            }
            3 => srs_plugin::Flow::Continue,
            _ => srs_plugin::Flow::Stop,
        })
        .unwrap();
        x.on_reply(|cmd| {
            if cmd.opcode == 1 && cmd.data.is_empty() && !cmd.out().is_empty() {
                cmd.out_mut()[0] ^= 0x0F;
            }
            srs_plugin::Flow::Continue
        })
        .unwrap();

        let (tx, rx) = std::sync::mpsc::channel();
        x.command_event()
            .unwrap()
            .subscribe(move |data| {
                let cmd = srs_plugin::CommandRecord::from_bytes(data).unwrap();
                let (request, reply) = (cmd.request.to_vec(), cmd.reply.to_vec());
                let _ = tx.send((cmd.opcode, cmd.unit, cmd.status, cmd.handled, request, reply));
            })
            .unwrap();
        ch.dispatch_into(7, 1, &[1, 2, 3], &mut [0; 8], 0, true);
        assert_eq!(rx.recv().unwrap(), (1, 7, 5, true, vec![1, 2, 3], vec![1, 2, 3]));
        assert_eq!(srs_plugin::CommandRecord::from_bytes(&[0; 14]), None);

        let mut out = [0u8; 2];
        let res = ch.dispatch_into(0, 1, &[1, 2, 3], &mut out, 0, true);
        assert!(res.handled);
        assert_eq!((&out[..res.out_len], res.status, res.reply), (&[1u8, 2][..], 5, false));

        let res = ch.dispatch_into(0, 1, &[], &mut out, 0, true);
        assert!(res.handled);
        assert_eq!(&out[..res.out_len], &[0xE1]);

        let res = ch.dispatch_into(0, 2, &[], &mut out, 0, true);
        assert!(res.handled);
        assert_eq!(res.out_len, 0);

        let res = ch.dispatch_into(0, 3, &[], &mut [], 0, true);
        assert!(!res.handled);
    }
    #[test]
    fn plugins_read_their_own_section() {
        let config = "[plugin.a]\nport = 'COM3'\nled = 1\n[plugin.a.sub]\nn = 5\n[plugin.b]\nx = 1";
        let t = TestBus::new("SDEZ", config);
        let (_, host) = t.plugin_with("a", &[], &[]);
        let settings = host.settings();
        assert_eq!((host.name(), host.game_id()), ("a", "SDEZ"));
        assert_eq!(host.version(), SRS_VERSION);
        assert_eq!(settings.get("port"), Some("COM3".to_string()));
        assert_eq!(settings.get::<String>("name"), None);
        assert_eq!((settings.get::<bool>("led"), settings.get("led")), (None, Some(1u8)));
        assert_eq!(settings.section("sub").get("n"), Some(5));
        assert_eq!(settings.keys(), ["led", "port", "sub.n"]);
        assert_eq!(settings.section("sub").keys(), ["n"]);
    }
}
