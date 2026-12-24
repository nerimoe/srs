//! Host side of the plugin interface: turns C calls into bus calls.

use std::collections::HashMap;
use std::ffi::{c_char, c_void, CStr, CString};
use std::sync::{Arc, LazyLock, Mutex, RwLock};
use std::time::Duration;

use windows_sys::core::HRESULT;
use windows_sys::Win32::Foundation::{E_HANDLE, E_INVALIDARG, S_FALSE, S_OK};

use bus::{
    Bus, ChecksumKind, Connection, CopyPatch, DeviceRef, EscapeMode, FramingMode, HandleToken,
    Hook, HookBuf, HookFlow, HookOutcome, Interface, Member, MergeMode, MirrorEvent, MirrorKind,
    MirrorSpec, Plugin, RawDevice, RefTransform, State, StateSource, StateUpdate, Transport,
    WireFraming,
};
use srs_plugin::abi::{
    Api, CBitMap, CMirrorEvent, CMirrorSpec, CRawDevice, CSetting, CSettingText, CTransform,
    CWireFraming, ConnectionEnumFn, DropFn, Handle, HookFn, InitFn, ListenerEnumFn, LoaderFn,
    MemberEnumFn, ServiceEnumFn, SourceFn, StateUpdateFn, StopFn, TopologyFn, UpdateFn, ValueFn,
    WriteBytesFn, ABI_VERSION, CHECKSUM_NEG_SUM, CHECKSUM_NONE, CHECKSUM_SUM, CHECKSUM_XOR,
    ESCAPE_ADD, ESCAPE_NONE, ESCAPE_SUB, ESCAPE_XOR, FRAMING_DELIMITED, FRAMING_RAW,
    HOOK_OUT_MODIFIED, HOOK_OUT_STOPPED, HOOK_STOP, MIRROR_EVENT_FLAG_WRITE_BEHIND,
    MIRROR_HID_READ, MIRROR_IOCTL, MIRROR_NONE, MIRROR_SERIAL_REQ_REPLY, MIRROR_SERIAL_STREAM,
    MIRROR_WRITE_BEHIND, NOBODY, TRANSFORM_BIT_REMAP, TRANSFORM_IDENTITY, TRANSFORM_INT_CONVERT,
    TRANSPORT_HID, TRANSPORT_IOCTL, TRANSPORT_SERIAL, TRANSPORT_VIRTUAL,
};
use winhook::dprintf;
use winhook::toml::TomlDoc;

use crate::config::Setting;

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

/// Runs once the configured instances have settled.
type OnSettled = Arc<dyn Fn(&Context) + Send + Sync>;

/// What all plugins share.
pub struct Context {
    pub bus: &'static Bus,
    pub doc: RwLock<Arc<TomlDoc>>,
    pub game_id: RwLock<&'static CStr>,
    pub loaders: Mutex<Vec<Loader>>,
    pub instances: Instances,
    on_settled: Mutex<Option<OnSettled>>,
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
            on_settled: Mutex::default(),
        }
    }

    pub fn set_on_settled(&self, f: impl Fn(&Context) + Send + Sync + 'static) {
        *self.on_settled.lock().unwrap() = Some(Arc::new(f));
    }

    pub(crate) fn notify_settled(&self) {
        let cb = self.on_settled.lock().unwrap().clone();
        if let Some(cb) = cb {
            cb(self);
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
    /// The settings that it has described while it runs, see `describe_settings`.
    described: Mutex<Arc<[Setting]>>,
    /// The services that it has opened while it runs, under a name declared with `.*`.
    offered: Mutex<std::collections::BTreeSet<String>>,
}

impl Live {
    pub(crate) fn offer(&self, service: &str) {
        self.offered.lock().unwrap().insert(service.to_string());
    }

    /// False if it has not opened that service while it runs.
    pub(crate) fn withdraw(&self, service: &str) -> bool {
        self.offered.lock().unwrap().remove(service)
    }

    pub(crate) fn offers(&self, service: &str) -> bool {
        self.offered.lock().unwrap().contains(service)
    }

    pub fn new(values: Values) -> Self {
        Self {
            values: RwLock::new(Arc::new(values)),
            update: Mutex::default(),
            described: Mutex::new(Arc::new([])),
            offered: Mutex::default(),
        }
    }

    pub fn described(&self) -> Arc<[Setting]> {
        self.described.lock().unwrap().clone()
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
    close_service,
    resolve_service,
    service_provider,
    has_member,
    add_state,
    open_state,
    state_close,
    state_set,
    state_release,
    state_value,
    state_sources,
    state_subscribe,
    state_has_subscribers,
    state_unsubscribe,
    subscription_feeds,
    state_forward,
    state_unforward,
    add_ref,
    set_descriptor,
    add_hook,
    add_exclusive_hook,
    get_hook,
    hook_attach,
    hook_is_empty,
    hook_count,
    hook_rev,
    hook_run,
    hook_detach_stuck,
    register_transport,
    get_device,
    claim_device,
    release_device,
    device_mirror,
    add_loader,
    on_stop,
    is_stopping,
    when,
    get_setting,
    setting_keys,
    on_update,
    wait_for_changes,
    enum_services,
    enum_members,
    enum_connections,
    on_topology,
    describe_settings,
    enum_listeners,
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
    // What it may open: a part of a plugin that runs while services are there (`when`) opens
    // what the plugin has declared.
    provides: &[String],
) -> *mut Handle {
    let state = CtxState {
        context,
        live,
        provides: provides.to_vec().into(),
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
/// A state handle. Unlabelled ones (`state`) stay lazy until first `set` and live until the
/// plugin stops. Labelled ones (`open_state` with non-empty label) are separate connections that
/// close with the handle.
#[derive(Clone)]
struct StateObject {
    state: Arc<State>,
    iface: Arc<Interface>,
    member: Arc<str>,
    bus: &'static Bus,
    conn: Arc<Mutex<Option<Arc<Connection>>>>,
    closable: bool,
}

/// Owns a bus subscription; dropping it unsubscribes on the bus.
type SubscriptionObject = Arc<bus::Subscription>;

/// Owns a forward between states; dropping it removes the forward.
type ForwardObject = Arc<bus::Forward>;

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

static EMPTY_BYTES: [u8; 1] = [0];

fn opt_bytes_ptr(opt: Option<&[u8]>) -> (*const u8, usize) {
    match opt {
        None => (std::ptr::null(), 0),
        Some([]) => (EMPTY_BYTES.as_ptr(), 0),
        Some(slice) => (slice.as_ptr(), slice.len()),
    }
}

unsafe fn decode_transform(raw: *const CTransform) -> RefTransform {
    if raw.is_null() {
        return RefTransform::Identity;
    }
    let t = &*raw;
    match t.kind {
        TRANSFORM_BIT_REMAP => {
            let pairs = if t.pairs.is_null() || t.pair_count == 0 {
                Arc::from([])
            } else {
                std::slice::from_raw_parts(t.pairs, t.pair_count)
                    .iter()
                    .map(|p| (p.src_bit, p.dst_bit))
                    .collect()
            };
            RefTransform::BitRemap {
                src_len: t.src_len.min(u8::MAX as u32) as u8,
                dst_len: t.dst_len.min(u8::MAX as u32) as u8,
                pairs,
            }
        }
        TRANSFORM_INT_CONVERT => {
            RefTransform::IntConvert { offset: t.offset, invert: t.invert != 0 }
        }
        _ => RefTransform::Identity,
    }
}

struct UserDataBox {
    user_data: UserData,
    drop_fn: Mutex<Option<DropFn>>,
}

impl Drop for UserDataBox {
    fn drop(&mut self) {
        if let Some(f) = self.drop_fn.get_mut().unwrap().take() {
            unsafe { f(self.user_data.get()) };
        }
    }
}

fn state_update_callback(cb: StateUpdateFn, cleanup: Arc<UserDataBox>) -> bus::StateUpdateFn {
    Arc::new(move |u: StateUpdate<'_>| {
        let (dp, dl) = opt_bytes_ptr(u.data);
        let (vp, vl) = opt_bytes_ptr(u.value);
        unsafe {
            cb(
                cleanup.user_data.get(),
                u.plugin_id,
                u.plugin_name.as_ptr(),
                u.conn_id,
                u.label.as_ptr(),
                dp,
                dl,
                vp,
                vl,
                i32::from(u.changed),
            );
        }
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
    if !ctx.inner.provides.iter().any(|s| crate::instances::offers(s, name)) {
        dprintf!("Plugins: {} has not declared to provide '{name}'\n", ctx.plugin.file);
        return std::ptr::null_mut();
    };
    let Some(interface) = ctx.inner.context.bus.provide_service(ctx.plugin, name) else {
        return std::ptr::null_mut();
    };
    // A service is there while it is open, whenever the plugin opens it: as it starts, in a
    // part of it that only runs while other services are there, or while it runs. It is gone
    // with whoever has opened it.
    ctx.inner.live.offer(name);
    let (live, context, gone) = (ctx.inner.live.clone(), ctx.inner.context, name.to_string());
    ctx.plugin.own(move || {
        if live.withdraw(&gone) {
            context.instances.offers_changed();
        }
    });
    context.instances.offers_changed();
    make_once(ctx.plugin, Arc::as_ptr(&interface).cast(), || InterfaceState {
        interface,
        context: ctx.inner.context,
    })
}

unsafe extern "C" fn close_service(export: *mut Handle) -> HRESULT {
    let export = live!(InterfaceObject, export, E_HANDLE);
    let (context, name) = (export.inner.context, &export.inner.interface.name);
    if !context.instances.withdraw(export.plugin, name) {
        return E_INVALIDARG;
    }
    context.bus.withdraw_service(export.plugin, name);
    context.instances.offers_changed();
    S_OK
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

unsafe extern "C" fn open_state(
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

unsafe extern "C" fn add_state(
    export: *mut Handle,
    name: *const c_char,
    merge_mode: u32,
) -> *mut Handle {
    let mode = MergeMode::from_u32(merge_mode).unwrap_or_default();
    let (export, state, name_str) =
        (live!(InterfaceObject, export), Arc::new(State::new(mode)), text(name));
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

unsafe extern "C" fn hook_rev(hook: *mut Handle) -> u64 {
    live!(HookObject, hook).inner.hook.rev()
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

unsafe extern "C" fn add_ref(
    export: *mut Handle,
    name: *const c_char,
    target_service: *mut Handle,
    target_member: *const c_char,
    transform: *const CTransform,
    descriptor: *const u8,
    descriptor_len: usize,
) -> HRESULT {
    if target_service.is_null() {
        return E_INVALIDARG;
    }
    let export = live!(InterfaceObject, export, E_HANDLE);
    let target = live!(InterfaceObject, target_service, E_HANDLE);
    let Some(Member::State(s)) = target.inner.member(text(target_member)) else {
        missing(&target, "state", text(target_member));
        return E_INVALIDARG;
    };
    let member = Member::State(Arc::new(State::reference(s, decode_transform(transform))));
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

/// The connection of a state handle, made on first use for an unlabelled one.
fn connection(state: &InUse<StateObject>) -> Option<Arc<Connection>> {
    let mut guard = state.inner.conn.lock().unwrap();
    if guard.is_none() {
        let iface = &state.inner.iface;
        let (_, conn) =
            state.inner.bus.connect_state(state.plugin, iface, &state.inner.member, "")?;
        *guard = Some(conn);
    }
    guard.clone()
}

unsafe extern "C" fn state_set(state: *mut Handle, data: *const u8, len: usize) -> u64 {
    let state = live!(StateObject, state);
    let Some(conn) = connection(&state) else {
        return 0;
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

unsafe extern "C" fn state_value(
    state: *mut Handle,
    cb: Option<ValueFn>,
    user_data: *mut c_void,
) -> i32 {
    let Some(state) = get::<StateObject>(state) else {
        if let Some(cb) = cb {
            cb(user_data, std::ptr::null(), 0);
        }
        return 0;
    };
    state.inner.state.with_value(|val| {
        if let Some(cb) = cb {
            let (ptr, len) = opt_bytes_ptr(val);
            cb(user_data, ptr, len);
        }
        i32::from(val.is_some())
    })
}

unsafe extern "C" fn state_sources(
    state: *mut Handle,
    cb: Option<SourceFn>,
    user_data: *mut c_void,
) {
    if let Some(cb) = cb {
        live!(StateObject, state).inner.state.for_each_source(|s: StateSource<'_>| {
            cb(
                user_data,
                s.plugin_id,
                s.plugin_name.as_ptr(),
                s.conn_id,
                s.label.as_ptr(),
                s.rev,
                s.changed_rev,
                s.data.as_ptr(),
                s.data.len(),
            );
        });
    }
}

unsafe extern "C" fn state_subscribe(
    state: *mut Handle,
    replay: i32,
    cb: Option<StateUpdateFn>,
    user_data: *mut c_void,
    drop_user_data: Option<DropFn>,
) -> *mut Handle {
    let Some(cb) = cb else {
        return std::ptr::null_mut();
    };
    let state = live!(StateObject, state);
    let cleanup = Arc::new(UserDataBox {
        user_data: UserData(user_data),
        drop_fn: Mutex::new(drop_user_data),
    });
    let callback = state_update_callback(cb, Arc::clone(&cleanup));
    match state.inner.state.subscribe(state.plugin, replay != 0, callback) {
        Some(subscription) => {
            drop(cleanup);
            make(state.plugin, Arc::new(subscription))
        }
        None => {
            *cleanup.drop_fn.lock().unwrap() = None;
            std::ptr::null_mut()
        }
    }
}

unsafe extern "C" fn state_has_subscribers(state: *mut Handle) -> i32 {
    live!(StateObject, state).inner.state.has_subscribers() as i32
}

unsafe extern "C" fn state_unsubscribe(sub: *mut Handle) {
    drop(take_closable::<SubscriptionObject>(sub, |_| true));
}

unsafe extern "C" fn subscription_feeds(sub: *mut Handle, target: *mut Handle) -> HRESULT {
    let sub = live!(SubscriptionObject, sub, E_HANDLE);
    let target = live!(StateObject, target, E_HANDLE);
    if !Arc::ptr_eq(sub.plugin, target.plugin) {
        return E_INVALIDARG;
    }
    sub.inner.feeds(&target.inner.state);
    S_OK
}

unsafe extern "C" fn state_forward(
    state: *mut Handle,
    target: *mut Handle,
    payload: *const u8,
    len: usize,
) -> *mut Handle {
    let source = live!(StateObject, state);
    let target = live!(StateObject, target);
    if !Arc::ptr_eq(source.plugin, target.plugin) {
        return std::ptr::null_mut();
    }
    let Some(conn) = connection(&target) else {
        return std::ptr::null_mut();
    };
    let forward = source.inner.state.forward(conn, target.inner.state.clone(), bytes(payload, len));
    match forward {
        Some(forward) => make(target.plugin, Arc::new(forward)),
        None => std::ptr::null_mut(),
    }
}

unsafe extern "C" fn state_unforward(forward: *mut Handle) {
    drop(take_closable::<ForwardObject>(forward, |_| true));
}

unsafe extern "C" fn get_device(
    iface: *mut Handle,
    resolver: *const c_char,
    name: *const c_char,
) -> *mut Handle {
    let (iface, mut name) = (live!(InterfaceObject, iface), text(name).to_string());
    // The service may alias names or make devices on demand, as its own hook says.
    if !resolver.is_null() {
        if let Some(Member::Hook(resolve)) = iface.inner.member(text(resolver)) {
            let (_, resolved) = resolve.run(name.as_bytes());
            if let Some(resolved) = String::from_utf8(resolved).ok().filter(|r| !r.is_empty()) {
                name = resolved;
            }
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
    param0: u32,
    param1: u32,
) -> *mut Handle {
    let ctx = live!(CtxObject, ctx);
    let id = text(id);
    if id.is_empty() {
        return std::ptr::null_mut();
    }
    let transport = match kind {
        TRANSPORT_VIRTUAL => Transport::Virtual,
        TRANSPORT_SERIAL => Transport::Serial { port: param0, baud_rate: param1 },
        TRANSPORT_HID => {
            Transport::Hid { path: text(path).to_string(), report_len: param0, period_us: param1 }
        }
        TRANSPORT_IOCTL => Transport::Ioctl { path: text(path).to_string() },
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

unsafe extern "C" fn device_mirror(
    device: *mut Handle,
    name: *const c_char,
    spec: *const CMirrorSpec,
    state: *mut Handle,
) -> HRESULT {
    let device = live!(DeviceObject, device, E_HANDLE);
    let name = text(name);
    if state.is_null() {
        return match device.inner.set_mirror(device.plugin, name, &MirrorSpec::default(), None) {
            Ok(()) => S_OK,
            Err(msg) => {
                dprintf!("Plugins: {}: {msg}\n", device.plugin.name);
                E_INVALIDARG
            }
        };
    }
    if spec.is_null() || ((*spec).struct_size as usize) < std::mem::size_of::<CMirrorSpec>() {
        return E_INVALIDARG;
    }
    let s = &*spec;
    let kind = match s.kind {
        MIRROR_NONE => MirrorKind::None,
        MIRROR_HID_READ => MirrorKind::HidRead,
        MIRROR_IOCTL => MirrorKind::Ioctl,
        MIRROR_SERIAL_REQ_REPLY => MirrorKind::SerialReqReply,
        MIRROR_SERIAL_STREAM => MirrorKind::SerialStream,
        MIRROR_WRITE_BEHIND => MirrorKind::WriteBehind,
        _ => return E_INVALIDARG,
    };
    let mode = match s.framing.mode {
        FRAMING_RAW => FramingMode::Raw,
        FRAMING_DELIMITED => FramingMode::Delimited,
        _ => return E_INVALIDARG,
    };
    let escape = match s.framing.escape {
        ESCAPE_NONE => EscapeMode::None,
        ESCAPE_ADD => EscapeMode::Add,
        ESCAPE_SUB => EscapeMode::Sub,
        ESCAPE_XOR => EscapeMode::Xor,
        _ => return E_INVALIDARG,
    };
    let checksum = match s.framing.checksum {
        CHECKSUM_NONE => ChecksumKind::None,
        CHECKSUM_SUM => ChecksumKind::Sum,
        CHECKSUM_NEG_SUM => ChecksumKind::NegSum,
        CHECKSUM_XOR => ChecksumKind::Xor,
        _ => return E_INVALIDARG,
    };
    if s.framing.struct_size != 0
        && (s.framing.struct_size as usize) < std::mem::size_of::<CWireFraming>()
    {
        return E_INVALIDARG;
    }
    let framing = WireFraming {
        mode,
        sync: s.framing.sync,
        escape,
        esc: s.framing.esc,
        esc_arg: s.framing.esc_arg,
        include_sync: s.framing.include_sync != 0,
        len_offset: s.framing.len_offset,
        len_bias: s.framing.len_bias,
        min_body_len: s.framing.min_body_len,
        checksum,
        checksum_start: s.framing.checksum_start,
    };
    let key_bytes = bytes(s.key_bytes, s.key_len).to_vec();
    let key_mask =
        if s.key_mask.is_null() { Vec::new() } else { bytes(s.key_mask, s.key_len).to_vec() };
    let patches = if s.patches.is_null() || s.patch_count == 0 {
        Vec::new()
    } else {
        std::slice::from_raw_parts(s.patches, s.patch_count)
            .iter()
            .map(|p| CopyPatch { src_offset: p.src_offset, dst_offset: p.dst_offset, len: p.len })
            .collect()
    };
    let mirror_spec = MirrorSpec {
        kind,
        framing,
        code: s.code,
        exact_len: s.exact_len as u8,
        key_bytes,
        key_mask,
        patches,
    };
    let state_obj = live!(StateObject, state, E_HANDLE);
    match device.inner.set_mirror(device.plugin, name, &mirror_spec, Some(&state_obj.inner.state)) {
        Ok(()) => S_OK,
        Err(msg) => {
            dprintf!("Plugins: {}: {msg}\n", device.plugin.name);
            E_INVALIDARG
        }
    }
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
        update_url: String::new(),
        former: Vec::new(),
        game_files: Vec::new(),
        category: Default::default(),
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

unsafe extern "C" fn describe_settings(
    ctx: *mut Handle,
    settings: *const CSetting,
    count: usize,
    texts: *const CSettingText,
    text_count: usize,
) -> HRESULT {
    let ctx = live!(CtxObject, ctx, E_HANDLE);
    unsafe fn list<'a, T>(at: *const T, count: usize) -> &'a [T] {
        match at.is_null() {
            true => &[],
            false => std::slice::from_raw_parts(at, count),
        }
    }
    let mut described = Vec::new();
    for setting in list(settings, count) {
        crate::loader::add_setting(&mut described, setting);
    }
    for text in list(texts, text_count) {
        crate::loader::add_text(&mut described, text.key, text.lang, text.name, text.doc);
    }
    *ctx.inner.live.described.lock().unwrap() = described.into();
    // Whoever writes the config hears of them as of a plugin that has started. While plugins
    // start, they are told when that is done, with all that was described until then.
    if !ctx.inner.context.bus.is_changing() {
        ctx.inner.context.notify_settled();
    }
    S_OK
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
        let (ref_svc, ref_mem) = ref_c
            .as_ref()
            .map_or((std::ptr::null(), std::ptr::null()), |(s, mem)| (s.as_ptr(), mem.as_ptr()));
        let (desc_ptr, desc_len) = if m.descriptor.is_empty() {
            (std::ptr::null(), 0)
        } else {
            (m.descriptor.as_ptr(), m.descriptor.len())
        };
        let mut c_pairs: Vec<CBitMap> = Vec::new();
        let c_transform = m.transform.map(|t| match t {
            RefTransform::Identity => CTransform {
                struct_size: size_of::<CTransform>() as u32,
                kind: TRANSFORM_IDENTITY,
                src_len: 0,
                dst_len: 0,
                invert: 0,
                offset: 0,
                pairs: std::ptr::null(),
                pair_count: 0,
            },
            RefTransform::BitRemap { src_len, dst_len, pairs } => {
                c_pairs =
                    pairs.iter().map(|&(src_bit, dst_bit)| CBitMap { src_bit, dst_bit }).collect();
                CTransform {
                    struct_size: size_of::<CTransform>() as u32,
                    kind: TRANSFORM_BIT_REMAP,
                    src_len: src_len as u32,
                    dst_len: dst_len as u32,
                    invert: 0,
                    offset: 0,
                    pairs: c_pairs.as_ptr(),
                    pair_count: c_pairs.len(),
                }
            }
            RefTransform::IntConvert { offset, invert } => CTransform {
                struct_size: size_of::<CTransform>() as u32,
                kind: TRANSFORM_INT_CONVERT,
                src_len: 0,
                dst_len: 0,
                invert: u32::from(invert),
                offset,
                pairs: std::ptr::null(),
                pair_count: 0,
            },
        });
        cb(
            user_data,
            svc.as_ptr(),
            name.as_ptr(),
            m.kind as u32,
            m.merge_mode.map_or(0, |mode| mode as u32),
            ref_svc,
            ref_mem,
            c_transform.as_ref().map_or(std::ptr::null(), std::ptr::from_ref),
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

unsafe extern "C" fn enum_listeners(
    ctx: *mut Handle,
    cb: Option<ListenerEnumFn>,
    user_data: *mut c_void,
) {
    let Some(cb) = cb else {
        return;
    };
    let ctx = live!(CtxObject, ctx);
    for one in ctx.inner.context.bus.listeners() {
        let plugin = CString::new(one.plugin_name).unwrap_or_default();
        let service = CString::new(one.service).unwrap_or_default();
        let member = CString::new(one.member).unwrap_or_default();
        cb(user_data, one.plugin_id, plugin.as_ptr(), service.as_ptr(), member.as_ptr());
    }
}

unsafe extern "C" fn on_topology(
    ctx: *mut Handle,
    cb: Option<TopologyFn>,
    user_data: *mut c_void,
) -> HRESULT {
    let ctx = live!(CtxObject, ctx, E_HANDLE);
    let Some(cb) = cb else { return E_INVALIDARG };
    let user_data = UserData(user_data);
    let told = move |seq| {
        // The whole of it, which may go to another thread, and not the pointer in it.
        let user_data = &user_data;
        unsafe { cb(user_data.0, seq) }
    };
    ctx.inner.context.bus.on_topology(ctx.plugin, told);
    S_OK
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

    fn on_write_behind(&self, data: &[u8]) -> HRESULT {
        let user_data = self.0.user_data;
        match self.0.on_write_behind {
            Some(f) => unsafe { f(user_data, data.as_ptr(), data.len()) },
            None => self.on_write(data),
        }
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

    fn on_mirror_event(&self, event: &MirrorEvent<'_>) {
        let Some(f) = self.0.on_mirror_event else {
            return;
        };
        let mut name_buf = [0u8; 65];
        let n = event.slot_name.len().min(64);
        name_buf[..n].copy_from_slice(&event.slot_name.as_bytes()[..n]);
        name_buf[n] = 0;
        let kind = match event.kind {
            MirrorKind::None => MIRROR_NONE,
            MirrorKind::HidRead => MIRROR_HID_READ,
            MirrorKind::Ioctl => MIRROR_IOCTL,
            MirrorKind::SerialReqReply => MIRROR_SERIAL_REQ_REPLY,
            MirrorKind::SerialStream => MIRROR_SERIAL_STREAM,
            MirrorKind::WriteBehind => MIRROR_WRITE_BEHIND,
        };
        let ev = CMirrorEvent {
            struct_size: std::mem::size_of::<CMirrorEvent>() as u32,
            kind,
            code: event.code,
            flags: if event.write_behind { MIRROR_EVENT_FLAG_WRITE_BEHIND } else { 0 },
            slot_name: name_buf.as_ptr().cast(),
            req: event.req.as_ptr(),
            req_len: event.req.len(),
            reply: event.reply.as_ptr(),
            reply_len: event.reply.len(),
        };
        unsafe { f(self.0.user_data, &ev) };
    }

    fn on_mirror_overflow(&self, delta: u64, total: u64) {
        if let Some(f) = self.0.on_mirror_overflow {
            unsafe { f(self.0.user_data, delta, total) };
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
            static NEXT_EXT: std::sync::atomic::AtomicUsize =
                std::sync::atomic::AtomicUsize::new(0);
            let pos = NEXT_EXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let plugin = self
                .bus
                .add_plugin_ordered(name, name, bus::PluginOrder::external(1, pos))
                .unwrap();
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
                let live = Arc::new(Live::new(values));
                Ctx::from_raw(make_ctx(&plugin, self.context, live, &spec, &spec.provides))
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
        use srs_plugin::{MergeMode, RefTransform};

        let t = TestBus::new("", "");
        let (phone, phone_ctx) = t.plugin_with("phone", &["remote"], &[]);
        let (user, user_ctx) = t.plugin_with("user", &[], &["remote"]);
        let log = Arc::new(Mutex::new(Vec::new()));

        let export = phone_ctx.provide("remote").unwrap();
        let vibrate = export.state("vibrate", MergeMode::Latest).unwrap();
        let seen = log.clone();
        vibrate
            .subscribe(false, move |u| {
                if let Some(data) = u.data {
                    seen.lock().unwrap().push(data.to_vec());
                }
            })
            .unwrap();
        let connected = export.state("connected", MergeMode::Latest).unwrap();
        let mode = export.state("mode", MergeMode::Highest).unwrap();

        let remote = user_ctx.service("remote").unwrap();
        let seen = log.clone();
        remote
            .state("connected")
            .unwrap()
            .subscribe(false, move |u| {
                if let Some(data) = u.data {
                    seen.lock().unwrap().push(data.to_vec());
                }
            })
            .unwrap();
        remote.state("vibrate").unwrap().set(&[1]);
        phone.flush();
        connected.set(&[2]);
        user.flush();
        assert_eq!(*log.lock().unwrap(), [[1], [2]]);
        assert!(t
            .bus
            .connections()
            .iter()
            .any(|c| c.via_service == "remote" && c.via_member == "vibrate" && c.label.is_empty()));
        assert!(t.bus.describe().contains("vibrate = 01  <- user"));

        let mode_conn = remote.state("mode").unwrap();
        let rev = mode_conn.set(&32768u16.to_le_bytes());
        assert!(rev > 0);
        assert_eq!(mode.value(|v| v.map(|b| b.to_vec())), Some(32768u16.to_le_bytes().to_vec()));

        let mut sourced = Vec::new();
        mode.sources(|s| sourced.push((s.plugin_id, s.rev, s.data.to_vec())));
        assert_eq!(sourced, [(user_ctx.id(), rev, 32768u16.to_le_bytes().to_vec())]);

        let (mid, mid_ctx) = t.plugin_with("mid", &["view"], &["remote"]);
        let mid_export = mid_ctx.provide("view").unwrap();
        let target_svc = mid_ctx.service("remote").unwrap();
        mid_export
            .reference(
                "lever",
                target_svc.target("mode"),
                RefTransform::IntConvert { offset: 32768, invert: false },
            )
            .unwrap();
        let (top, top_ctx) = t.plugin_with("top", &[], &["view"]);
        let _ = (mid, top);
        let lever = top_ctx.service("view").unwrap().state_as("lever", "top_w").unwrap();
        let rev2 = lever.set(&(-1000i16).to_le_bytes());
        let mut sourced = Vec::new();
        mode.sources(|s| sourced.push((s.plugin_id, s.label.to_string(), s.rev, s.data.to_vec())));
        assert_eq!(
            sourced,
            [
                (top_ctx.id(), "top_w".to_string(), rev2, 31768u16.to_le_bytes().to_vec()),
                (user_ctx.id(), "".to_string(), rev, 32768u16.to_le_bytes().to_vec()),
            ]
        );
        // Bidirectional decode reads back signed value through the ref.
        assert_eq!(lever.value(|v| v.map(|b| b.to_vec())), Some((-1000i16).to_le_bytes().to_vec()));
        let mut decoded = Vec::new();
        lever.sources(|s| decoded.push(s.data.to_vec()));
        assert_eq!(decoded, [(-1000i16).to_le_bytes().to_vec(), 0i16.to_le_bytes().to_vec()]);
        lever.release();
        let mut sourced = Vec::new();
        mode.sources(|s| sourced.push((s.plugin_id, s.rev, s.data.to_vec())));
        assert_eq!(sourced, [(user_ctx.id(), rev, 32768u16.to_le_bytes().to_vec())]);
        drop(lever);

        assert!(remote.state("nope").is_err());
        assert!(remote.state_as("nope", "lbl").is_err());
        assert!(phone_ctx.service("nothing").is_err());
    }

    #[test]
    fn state_updates_tell_connections_with_the_same_label_apart() {
        use srs_plugin::MergeMode;

        let t = TestBus::new("", "");
        let (owner, owner_ctx) = t.plugin_with("shell", &["demo"], &[]);
        let (_writer, writer_ctx) = t.plugin_with("writer", &[], &["demo"]);
        let svc = owner_ctx.provide("demo").unwrap();
        let keys = svc.state("keys", MergeMode::Or).unwrap();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let s = seen.clone();
        keys.subscribe(false, move |u| {
            s.lock().unwrap().push((u.plugin_id, u.conn, u.label.to_string(), u.data.is_some()));
        })
        .unwrap();

        let demo = writer_ctx.service("demo").unwrap();
        let (a, b) = (demo.state_as("keys", "pad").unwrap(), demo.state_as("keys", "pad").unwrap());
        a.set(&[1]);
        b.set(&[2]);
        let mut sources = Vec::new();
        keys.sources(|src| sources.push((src.conn, src.data.to_vec())));
        sources.sort();
        assert_eq!(sources.len(), 2);
        assert_ne!(sources[0].0, sources[1].0);
        let conn_of = |data: u8| sources.iter().find(|(_, d)| d == &[data]).unwrap().0;
        drop(b);
        owner.flush();

        let id = writer_ctx.id();
        let pad = || "pad".to_string();
        assert_eq!(
            *seen.lock().unwrap(),
            [
                (id, conn_of(1), pad(), true),
                (id, conn_of(2), pad(), true),
                (id, conn_of(2), pad(), false)
            ],
            "which of the two set, and which one went away"
        );
        let mut connections = owner_ctx.graph().connections();
        connections.retain(|c| c.via_member == "keys");
        assert_eq!(connections.iter().map(|c| c.id).collect::<Vec<_>>(), [conn_of(1)]);
        drop(a);
    }

    #[test]
    fn services_hooks_and_states_work_across_c_abi() {
        use srs_plugin::MergeMode;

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
        let broadcast = svc.state("broadcast", MergeMode::Latest).unwrap();

        // Any plugin can subscribe AND write on a state, with source ID and label tracked.
        let seen = Arc::new(Mutex::new(Vec::new()));
        let s1 = seen.clone();
        broadcast
            .subscribe(false, move |u| {
                s1.lock().unwrap().push((
                    u.plugin_id,
                    u.label.to_string(),
                    u.data.map(|d| d.to_vec()),
                ));
            })
            .unwrap();

        let p1_svc = p1_ctx.service("demo").unwrap();
        assert!(p1_svc.state("broadcast").unwrap().set(b"from-p1") > 0);
        owner.flush();
        assert_eq!(
            *seen.lock().unwrap(),
            vec![(p1_ctx.id(), String::new(), Some(b"from-p1".to_vec()))]
        );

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
            let record = (
                r.opcode,
                r.unit,
                r.status,
                r.answered,
                r.mirrored,
                r.request.to_vec(),
                r.reply.to_vec(),
            );
            let _ = tx.send(record);
        })
        .unwrap();
        ask(1, &[1, 2, 3]);
        assert_eq!(rx.recv().unwrap(), (1, 7, 5, true, false, vec![1, 2, 3], vec![1, 2]));
        ask(3, &[]);
        assert_eq!(rx.recv().unwrap(), (3, 7, 1, false, false, vec![], vec![]));
        let mirror_rec = CommandRecord {
            opcode: 0xFE,
            unit: 0,
            addr: 0,
            status: 0,
            answered: true,
            mirrored: true,
            request: &[0x30],
            reply: &[0x01, 0x02],
        };
        assert_eq!(CommandRecord::from_bytes(&mirror_rec.to_bytes()), Some(mirror_rec));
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
        use srs_plugin::{MergeMode, RefTransform};

        let t = TestBus::new("", "");
        let (_p_raw, raw_ctx) = t.plugin_with("raw", &["raw"], &[]);
        let raw_exp = raw_ctx.provide("raw").unwrap();
        let pin_state = raw_exp.state("switch.0.2", MergeMode::Or).unwrap();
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
                RefTransform::Identity,
                Control::button().group("1P").order(0).text("en", "Button 1", "Main"),
            )
            .unwrap();

        let (p_user, user_ctx) = t.plugin_with("user", &[], &["game"]);
        let graph = user_ctx.graph();
        let services = graph.services();
        assert_eq!(services.len(), 2);

        let btn = graph.find("game.btn.1").unwrap();
        assert_eq!(btn.kind, MemberKind::State);
        assert_eq!(btn.merge_mode, Some(MergeMode::Or));
        assert_eq!(btn.ref_target, Some(("raw".into(), "switch.0.2".into())));
        assert_eq!(btn.transform, Some(RefTransform::Identity));
        let ctrl = btn.control().unwrap();
        assert_eq!(
            (ctrl.kind, ctrl.level, ctrl.group.as_str(), ctrl.order),
            (ControlKind::Button, Level::Normal, "1P", 0)
        );

        let pin = graph.find("raw.switch.0.2").unwrap();
        assert_eq!(pin.control().unwrap().level, Level::Advanced);
        assert_eq!(graph.resolve_root("game", "btn.1").unwrap().id(), "raw.switch.0.2");

        let w1 = user_ctx.service("game").unwrap().state_as("btn.1", "KeyW").unwrap();
        let w2 = user_ctx.service("game").unwrap().state_as("btn.1", "KeyUp").unwrap();
        w1.set(&[1]);
        w2.set(&[0]);
        let mut rows = Vec::new();
        pin_state
            .sources(|s| rows.push((s.plugin_id, s.conn, s.label.to_string(), s.data.to_vec())));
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
        pin_state.sources(|s| after_drop.push((s.label.to_string(), s.data.to_vec())));
        assert_eq!(after_drop, [("KeyW".to_string(), vec![1])]);
    }

    #[test]
    fn state_ref_preserves_caller_identity_and_label_and_transforms_across_abi() {
        use srs_plugin::{BitMap, MergeMode, RefTransform};

        let t = TestBus::new("", "");
        let (p_io4, io4_ctx) = t.plugin_with("io4", &["io4"], &[]);
        let io4_exp = io4_ctx.provide("io4").unwrap();
        let switches = io4_exp.state("switches", MergeMode::Or).unwrap();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let seen_clone = seen.clone();
        switches
            .subscribe(false, move |u| {
                seen_clone.lock().unwrap().push((
                    u.plugin_id,
                    u.plugin_name.to_string(),
                    u.label.to_string(),
                    u.data.map(|d| d.to_vec()),
                    u.value.map(|v| v.to_vec()),
                    u.changed,
                ));
            })
            .unwrap();

        let (_p_game, game_ctx) = t.plugin_with("game", &["mai2"], &["io4"]);
        let game_exp = game_ctx.provide("mai2").unwrap();
        let io4_iface = game_ctx.service("io4").unwrap();
        game_exp
            .reference(
                "buttons",
                io4_iface.target("switches"),
                RefTransform::BitRemap {
                    src_len: 4,
                    dst_len: 4,
                    pairs: vec![BitMap { src_bit: 0, dst_bit: 2 }],
                },
            )
            .unwrap();

        let (p_sub, sub_ctx) = t.plugin_with("sub", &[], &["mai2"]);
        let decoded = Arc::new(Mutex::new(Vec::new()));
        let decoded_clone = decoded.clone();
        sub_ctx
            .service("mai2")
            .unwrap()
            .state("buttons")
            .unwrap()
            .subscribe(false, move |u| {
                decoded_clone.lock().unwrap().push((
                    u.plugin_id,
                    u.label.to_string(),
                    u.data.map(|d| d.to_vec()),
                    u.value.map(|v| v.to_vec()),
                    u.changed,
                ));
            })
            .unwrap();

        let (p_kbd, kbd_ctx) = t.plugin_with("kbd", &[], &["mai2"]);
        let btn_h = kbd_ctx.service("mai2").unwrap().state_as("buttons", "KeyW").unwrap();
        assert!(btn_h.set(&1u32.to_le_bytes()) > 0);
        assert!(btn_h.set(&0u32.to_le_bytes()) > 0);
        p_io4.flush();
        p_sub.flush();

        assert_eq!(
            *seen.lock().unwrap(),
            [
                (
                    p_kbd.id as u32,
                    "kbd".to_string(),
                    "KeyW".to_string(),
                    Some(vec![4, 0, 0, 0]),
                    Some(vec![4, 0, 0, 0]),
                    true,
                ),
                (
                    p_kbd.id as u32,
                    "kbd".to_string(),
                    "KeyW".to_string(),
                    Some(vec![0, 0, 0, 0]),
                    Some(vec![0, 0, 0, 0]),
                    true,
                ),
            ]
        );
        assert_eq!(
            *decoded.lock().unwrap(),
            [
                (
                    p_kbd.id as u32,
                    "KeyW".to_string(),
                    Some(vec![1, 0, 0, 0]),
                    Some(vec![1, 0, 0, 0]),
                    true,
                ),
                (
                    p_kbd.id as u32,
                    "KeyW".to_string(),
                    Some(vec![0, 0, 0, 0]),
                    Some(vec![0, 0, 0, 0]),
                    true,
                ),
            ]
        );
    }

    #[test]
    fn own_state_handles_are_shared_lazy_and_outlive_drops() {
        use srs_plugin::MergeMode;

        let t = TestBus::new("", "");
        let (_owner, owner_ctx) = t.plugin_with("owner", &["svc"], &[]);
        let slot = owner_ctx.provide("svc").unwrap().state("slot", MergeMode::Highest).unwrap();
        let (user, user_ctx) = t.plugin_with("user", &[], &["svc"]);
        let svc = user_ctx.service("svc").unwrap();

        // Reading, however often, connects nothing.
        for _ in 0..3 {
            assert_eq!(svc.state("slot").unwrap().value(|v| v.map(|b| b.to_vec())), None);
        }
        assert!(t.bus.connections().is_empty());

        // Every unlabelled handle is the same one, connected once on the first write.
        let (a, b) = (svc.state("slot").unwrap(), svc.state_as("slot", "").unwrap());
        assert!(a.is_same(&b));
        a.set(&[1]);
        b.set(&[2]);
        assert_eq!(t.bus.connections().len(), 1);
        assert!(t.bus.describe().contains("slot = 02  <- user"));
        drop((a, b));
        assert_eq!(slot.value(|v| v.map(|b| b.to_vec())), Some(vec![2]));

        // A labelled connection is a connection of its own, gone with the handle.
        let w = svc.state_as("slot", "W").unwrap();
        assert_eq!(t.bus.connections().len(), 2);
        assert!(t.bus.describe().contains("conn slot <- user [W]"));
        w.set(&[3]);
        assert_eq!(slot.value(|v| v.map(|b| b.to_vec())), Some(vec![3]));
        drop(w);
        assert_eq!(t.bus.connections().len(), 1);
        assert_eq!(slot.value(|v| v.map(|b| b.to_vec())), Some(vec![2]));

        t.bus.remove_plugin(&user);
        assert!(t.bus.connections().is_empty());
        assert_eq!(slot.value(|v| v.map(|b| b.to_vec())), None);
    }

    #[test]
    fn closing_labelled_handles_frees_bookkeeping_and_keeps_stale_handles_safe() {
        use srs_plugin::MergeMode;

        let t = TestBus::new("", "");
        let (_owner, owner_ctx) = t.plugin_with("owner", &["svc"], &[]);
        let exp = owner_ctx.provide("svc").unwrap();
        let _slot = exp.state("slot", MergeMode::Highest).unwrap();

        let (user, user_ctx) = t.plugin_with("user", &[], &["svc"]);
        let svc = user_ctx.service("svc").unwrap();
        let baseline = user.owned_handle_count();

        for _ in 0..500 {
            let w = svc.state_as("slot", "w").unwrap();
            assert!(w.set(&[1]) > 0);
            assert_eq!(user.owned_handle_count(), baseline + 1);
            drop(w);
            assert_eq!(user.owned_handle_count(), baseline);
        }

        // Stale raw handles remain valid memory and safely return dead values after close.
        let raw_iface = unsafe { std::mem::transmute::<srs_plugin::Interface, *mut Handle>(svc) };
        let c_slot = CString::new("slot").unwrap();
        let c_lbl = CString::new("lbl").unwrap();
        unsafe {
            let w_raw = (API.open_state)(raw_iface, c_slot.as_ptr(), c_lbl.as_ptr());
            assert!(!w_raw.is_null());
            assert!((API.state_set)(w_raw, [9u8].as_ptr(), 1) > 0);
            assert_eq!(user.owned_handle_count(), baseline + 1);
            (API.state_close)(w_raw);
            assert_eq!(user.owned_handle_count(), baseline);
            assert_eq!((API.state_set)(w_raw, [9u8].as_ptr(), 1), 0);
            (API.state_release)(w_raw);
            assert_eq!((API.state_value)(w_raw, None, std::ptr::null_mut()), 0);
            (API.state_sources)(w_raw, None, std::ptr::null_mut());
            assert_eq!((API.state_has_subscribers)(w_raw), 0);
        }
    }

    #[test]
    fn subscribe_drop_keeps_alive_cancel_ends_and_frees_user_data_safely() {
        use srs_plugin::{MergeMode, Subscription};
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct DropCounter(Arc<AtomicUsize>);
        impl Drop for DropCounter {
            fn drop(&mut self) {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
        }

        let t = TestBus::new("", "");
        let (_owner, owner_ctx) = t.plugin_with("owner", &["svc"], &[]);
        let exp = owner_ctx.provide("svc").unwrap();
        let slot = exp.state("slot", MergeMode::Latest).unwrap();

        let (user, user_ctx) = t.plugin_with("user", &[], &["svc"]);
        let svc = user_ctx.service("svc").unwrap();
        let st = svc.state("slot").unwrap();
        let baseline = user.owned_handle_count();

        // 1. Dropping Subscription does NOT cancel; stopping the plugin ends it and frees once.
        let hits = Arc::new(AtomicUsize::new(0));
        let drops = Arc::new(AtomicUsize::new(0));
        {
            let hits = Arc::clone(&hits);
            let guard = DropCounter(Arc::clone(&drops));
            let sub = st
                .subscribe(false, move |_| {
                    let _ = &guard;
                    hits.fetch_add(1, Ordering::SeqCst);
                })
                .unwrap();
            let _ = sub;
        }
        assert!(slot.has_subscribers());
        assert!(user.owned_handle_count() > baseline);
        slot.set(&[1]);
        user.flush();
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        assert_eq!(drops.load(Ordering::SeqCst), 0);

        // 2. Over many subscribe/cancel cycles, bookkeeping returns to baseline and drops == cycles.
        let (user2, user2_ctx) = t.plugin_with("user2", &[], &["svc"]);
        let st2 = user2_ctx.service("svc").unwrap().state("slot").unwrap();
        let base2 = user2.owned_handle_count();
        let cycle_drops = Arc::new(AtomicUsize::new(0));
        let cycle_hits = Arc::new(AtomicUsize::new(0));
        for round in 0..200u8 {
            let guard = DropCounter(Arc::clone(&cycle_drops));
            let hits = Arc::clone(&cycle_hits);
            let sub = st2
                .subscribe(false, move |_| {
                    let _ = &guard;
                    hits.fetch_add(1, Ordering::SeqCst);
                })
                .unwrap();
            assert!(user2.owned_handle_count() > base2);
            slot.set(&[round]);
            user2.flush();
            sub.cancel();
            assert_eq!(user2.owned_handle_count(), base2);
            assert_eq!(cycle_drops.load(Ordering::SeqCst), round as usize + 1);
        }
        assert_eq!(cycle_hits.load(Ordering::SeqCst), 200);

        // 3. Cancel waits for a callback running on another thread and frees once it finishes.
        let state = Arc::new(AtomicUsize::new(0));
        let state_cb = Arc::clone(&state);
        let wait_drops = Arc::new(AtomicUsize::new(0));
        let wait_guard = DropCounter(Arc::clone(&wait_drops));
        let sub = st2
            .subscribe(false, move |_| {
                let _ = &wait_guard;
                state_cb.store(1, Ordering::SeqCst);
                std::thread::sleep(Duration::from_millis(80));
                state_cb.store(2, Ordering::SeqCst);
            })
            .unwrap();
        slot.set(&[3]);
        while state.load(Ordering::SeqCst) == 0 {
            std::thread::yield_now();
        }
        sub.cancel();
        assert_eq!(state.load(Ordering::SeqCst), 2);
        assert_eq!(wait_drops.load(Ordering::SeqCst), 1);
        assert_eq!(user2.owned_handle_count(), base2);

        // 4. Cancel from inside the callback is safe and frees only after callback returns.
        let self_drops = Arc::new(AtomicUsize::new(0));
        let self_guard = DropCounter(Arc::clone(&self_drops));
        let sub_slot: Arc<Mutex<Option<Subscription>>> = Arc::new(Mutex::new(None));
        let sub_slot_cb = Arc::clone(&sub_slot);
        let (tx, rx) = std::sync::mpsc::channel();
        let drops_in_cb = Arc::clone(&self_drops);
        let sub = st2
            .subscribe(false, move |_| {
                let _ = &self_guard;
                if let Some(sub) = sub_slot_cb.lock().unwrap().take() {
                    sub.cancel();
                }
                let _ = tx.send(drops_in_cb.load(Ordering::SeqCst));
            })
            .unwrap();
        *sub_slot.lock().unwrap() = Some(sub);
        slot.set(&[4]);
        assert_eq!(rx.recv().unwrap(), 0, "user data must stay alive until callback returns");
        user2.flush();
        assert_eq!(self_drops.load(Ordering::SeqCst), 1);
        assert_eq!(user2.owned_handle_count(), base2);

        // 5. Raw C ABI drop_user_data is called once at plugin stop (without cancel) and 0 times
        //    if state_subscribe fails.
        unsafe extern "C" fn noop_cb(
            _: *mut c_void,
            _: u32,
            _: *const c_char,
            _: u64,
            _: *const c_char,
            _: *const u8,
            _: usize,
            _: *const u8,
            _: usize,
            _: i32,
        ) {
        }
        struct RawDropCheck(Arc<AtomicUsize>);
        let raw_counter = Arc::new(AtomicUsize::new(0));
        unsafe extern "C" fn inc_drop(ud: *mut c_void) {
            let b = Box::from_raw(ud as *mut RawDropCheck);
            b.0.fetch_add(1, Ordering::SeqCst);
        }
        let raw_iface = unsafe {
            std::mem::transmute::<srs_plugin::Interface, *mut Handle>(
                user2_ctx.service("svc").unwrap(),
            )
        };
        let c_slot = CString::new("slot").unwrap();
        let raw_st = unsafe { (API.open_state)(raw_iface, c_slot.as_ptr(), c"".as_ptr()) };
        assert!(!raw_st.is_null());
        let ud = Box::into_raw(Box::new(RawDropCheck(Arc::clone(&raw_counter)))).cast::<c_void>();
        let raw_sub =
            unsafe { (API.state_subscribe)(raw_st, 0, Some(noop_cb), ud, Some(inc_drop)) };
        assert!(!raw_sub.is_null());

        // Stop both plugins without cancelling the remaining dropped & raw subscriptions.
        assert!(t.bus.remove_plugin(&user));
        assert_eq!(drops.load(Ordering::SeqCst), 1);
        assert_eq!(user.owned_handle_count(), 0);

        assert!(t.bus.remove_plugin(&user2));
        assert_eq!(raw_counter.load(Ordering::SeqCst), 1);
        assert!(!slot.has_subscribers());

        // Calling state_subscribe after plugin stop returns null without invoking drop_user_data.
        let fail_counter = Arc::new(AtomicUsize::new(0));
        let fail_ud =
            Box::into_raw(Box::new(RawDropCheck(Arc::clone(&fail_counter)))).cast::<c_void>();
        let failed_sub =
            unsafe { (API.state_subscribe)(raw_st, 0, Some(noop_cb), fail_ud, Some(inc_drop)) };
        assert!(failed_sub.is_null());
        assert_eq!(fail_counter.load(Ordering::SeqCst), 0);
        unsafe { drop(Box::from_raw(fail_ud as *mut RawDropCheck)) };
    }

    #[test]
    fn command_prebuild_flag_reaches_command_and_reply_handlers_without_packing_keep() {
        let t = TestBus::new("", "");
        let disp = Dispatcher::provide(t.plugin_with("frame", &["frame.x"], &[]).1, "frame.x", &[])
            .unwrap();
        let (_mux_plugin, mux) = t.plugin_with("mux", &["mux.x"], &["frame.x"]);
        serve_mux(mux, "mux.x", Commands::new(mux.service("frame.x").unwrap()).unwrap()).unwrap();

        let seen = Arc::new(Mutex::new(Vec::<(&'static str, bool)>::new()));
        let seen_cmd = Arc::clone(&seen);
        let seen_rep = Arc::clone(&seen);
        let (_handler, hctx) = t.plugin_with("handler", &[], &["mux.x"]);
        let handlers = Handlers::new(hctx.service("mux.x").unwrap()).unwrap();
        handlers
            .on_command(move |cmd| {
                seen_cmd.lock().unwrap().push(("cmd", cmd.is_prebuild()));
                cmd.reply(&[if cmd.is_prebuild() { 0xAA } else { 0xBB }]);
                cmd.keep();
                SdkFlow::Stop
            })
            .unwrap();
        handlers
            .on_reply(move |cmd| {
                seen_rep.lock().unwrap().push(("rep", cmd.is_prebuild()));
                SdkFlow::Continue
            })
            .unwrap();

        let mut out = [0u8; 4];
        let pre = disp.dispatch_mirror_build(0, 0, 1, &[], &mut out, 0, true);
        assert!(pre.answered);
        assert_eq!(&out[..pre.len], &[0xAA]);

        let live = disp.dispatch(0, 1, &[], &mut out, 0, true);
        assert!(live.answered);
        assert_eq!(&out[..live.len], &[0xBB]);

        assert_eq!(
            *seen.lock().unwrap(),
            vec![("cmd", true), ("rep", true), ("cmd", false), ("rep", false)]
        );
    }

    #[test]
    fn mirror_telemetry_uses_dedicated_states_leaving_commands_hook_clean() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let t = TestBus::new("", "");
        let disp = Dispatcher::provide(t.plugin_with("frame", &["frame.x"], &[]).1, "frame.x", &[])
            .unwrap();
        let (_mux_plugin, mux) = t.plugin_with("mux", &["mux.x"], &["frame.x"]);
        serve_mux(mux, "mux.x", Commands::new(mux.service("frame.x").unwrap()).unwrap()).unwrap();

        let (_obs, obs_ctx) = t.plugin_with("obs", &[], &["mux.x"]);
        let handlers = Handlers::new(obs_ctx.service("mux.x").unwrap()).unwrap();
        let command_calls = Arc::new(AtomicUsize::new(0));
        let cmd_calls = Arc::clone(&command_calls);
        handlers
            .on_command(move |_| {
                cmd_calls.fetch_add(1, Ordering::SeqCst);
                SdkFlow::Continue
            })
            .unwrap();

        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let _sub = handlers
            .on_done(move |r| {
                let _ = done_tx.send((
                    r.opcode,
                    r.unit,
                    r.addr,
                    r.status,
                    r.answered,
                    r.mirrored,
                    r.request.to_vec(),
                    r.reply.to_vec(),
                ));
            })
            .unwrap();

        let (drop_tx, drop_rx) = std::sync::mpsc::channel();
        let _drop_sub = obs_ctx
            .service("mux.x")
            .unwrap()
            .state("commands.dropped")
            .unwrap()
            .subscribe(false, move |u| {
                if let Some(bytes) = u.data.and_then(|d| <[u8; 8]>::try_from(d).ok()) {
                    let _ = drop_tx.send(u64::from_le_bytes(bytes));
                }
            })
            .unwrap();

        disp.record_mirrored(2, 0x08, 0x30, &[1, 2], &[3, 4], 7);
        assert_eq!(
            done_rx.recv_timeout(Duration::from_secs(2)).unwrap(),
            (0x30, 2, 0x08, 7, true, true, vec![1, 2], vec![3, 4])
        );

        disp.record_mirror_overflow(5, 5);
        assert_eq!(drop_rx.recv_timeout(Duration::from_secs(2)).unwrap(), 5);
        assert_eq!(command_calls.load(Ordering::SeqCst), 0);
    }
}
