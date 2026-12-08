//! Host side of the plugin interface: turns C calls into bus calls.

use std::ffi::{c_char, c_void, CStr, CString};
use std::sync::{Arc, Mutex};

use windows_sys::core::HRESULT;
use windows_sys::Win32::Foundation::{E_INVALIDARG, S_FALSE, S_OK};

use bus::{Bus, Command, DeviceRef, Event, Interface, Member, Plugin, RawDevice, State};
use srs_plugin::abi::{Api, CCommand, CRawDevice, CommandFn, DataFn, Handle, LoaderFn, ABI_VERSION};
use winhook::dprintf;
use winhook::toml::{TomlDoc, TomlValue};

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
    pub doc: &'static TomlDoc,
    pub game_id: CString,
    pub loaders: Mutex<Vec<Loader>>,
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
    config_bool,
    config_int,
    config_string,
    import_interface,
    get_state,
    send,
    subscribe,
    export_interface,
    add_state,
    on_input,
    add_event,
    state_set,
    state_clear,
    state_for_each,
    publish,
    get_device,
    on_request,
    claim_device,
    add_loader,
};

/// A handle together with what it stands for and whose it is.
#[repr(C)]
struct Object<T> {
    handle: Handle,
    plugin: Arc<Plugin>,
    inner: T,
}

/// Plugins may keep handles forever, so they are never freed.
fn make<T>(plugin: &Arc<Plugin>, inner: T) -> *mut Handle {
    let object = Object {
        handle: Handle { api: &API },
        plugin: plugin.clone(),
        inner,
    };
    Box::into_raw(Box::new(object)).cast()
}

unsafe fn get<'a, T>(handle: *mut Handle) -> &'a Object<T> {
    &*handle.cast()
}

pub fn make_host(plugin: &Arc<Plugin>, context: &'static Context) -> *mut Handle {
    make(plugin, context)
}

type HostObject = &'static Context;
type InterfaceObject = Arc<Interface>;
type StateObject = Arc<State>;
type EventObject = Arc<Event>;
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

fn result(ok: bool) -> HRESULT {
    if ok {
        S_OK
    } else {
        E_INVALIDARG
    }
}

unsafe extern "C" fn log(host: *mut Handle, message: *const c_char) {
    if !message.is_null() {
        let message = CStr::from_ptr(message).to_string_lossy();
        dprintf!("{}: {message}\n", get::<HostObject>(host).plugin.name);
    }
}

unsafe extern "C" fn game_id(host: *mut Handle) -> *const c_char {
    get::<HostObject>(host).inner.game_id.as_ptr()
}

unsafe fn config<T>(
    host: *mut Handle,
    key: *const c_char,
    default: T,
    expected: &str,
    convert: impl FnOnce(&TomlValue) -> Option<T>,
) -> T {
    let host = get::<HostObject>(host);
    let key = format!("plugin.{}.{}", host.plugin.name, text(key));
    let Some(value) = host.inner.doc.get(&key) else {
        return default;
    };
    convert(value).unwrap_or_else(|| {
        dprintf!("Config: {key} should be {expected}, using the default\n");
        default
    })
}

unsafe extern "C" fn config_bool(host: *mut Handle, key: *const c_char, default: i32) -> i32 {
    config(host, key, default, "true or false", |v| match v {
        TomlValue::Bool(b) => Some(*b as i32),
        _ => None,
    })
}

unsafe extern "C" fn config_int(host: *mut Handle, key: *const c_char, default: i64) -> i64 {
    config(host, key, default, "a number", |v| match v {
        TomlValue::Int(n) => Some(*n),
        _ => None,
    })
}

unsafe extern "C" fn config_string(
    host: *mut Handle,
    key: *const c_char,
    default: *const c_char,
    out: *mut c_char,
    cap: usize,
) -> usize {
    let value = config(host, key, text(default).to_string(), "a \"string\"", |v| match v {
        TomlValue::Str(s) => Some(s.clone()),
        _ => None,
    });
    if !out.is_null() && cap > 0 {
        let mut n = value.len().min(cap - 1);
        while !value.is_char_boundary(n) {
            n -= 1;
        }
        std::ptr::copy_nonoverlapping(value.as_ptr(), out.cast(), n);
        *out.add(n) = 0;
    }
    value.len()
}

unsafe extern "C" fn import_interface(
    host: *mut Handle,
    plugin: *const c_char,
    name: *const c_char,
) -> *mut Handle {
    let host = get::<HostObject>(host);
    match host.inner.bus.import(&host.plugin, text(plugin), text(name)) {
        Some(interface) => make(&host.plugin, interface),
        None => std::ptr::null_mut(),
    }
}

/// Logs what a plugin looked for in vain.
fn missing(interface: &Object<InterfaceObject>, what: &str, name: &str) {
    let (who, from) = (&interface.plugin.file, &interface.inner);
    dprintf!("Plugins: {who}: {}.{} has no {what} '{name}'\n", from.owner.name, from.name);
}

unsafe extern "C" fn get_state(interface: *mut Handle, name: *const c_char) -> *mut Handle {
    let (interface, name) = (get::<InterfaceObject>(interface), text(name));
    if let Some(Member::State(state)) = interface.inner.member(name) {
        return make(&interface.plugin, state);
    }
    missing(interface, "state", name);
    std::ptr::null_mut()
}

unsafe extern "C" fn send(
    interface: *mut Handle,
    input: *const c_char,
    data: *const u8,
    len: usize,
) -> HRESULT {
    let (interface, input) = (get::<InterfaceObject>(interface), text(input));
    let sent = interface.inner.send(input, bytes(data, len));
    if !sent {
        missing(interface, "input", input);
    }
    result(sent)
}

unsafe extern "C" fn subscribe(
    interface: *mut Handle,
    event: *const c_char,
    cb: Option<DataFn>,
    ctx: *mut c_void,
) -> HRESULT {
    let (interface, name) = (get::<InterfaceObject>(interface), text(event));
    let (Some(Member::Event(event)), Some(cb)) = (interface.inner.member(name), cb) else {
        missing(interface, "event", name);
        return E_INVALIDARG;
    };
    event.subscribe(&interface.plugin, data_callback(cb, ctx));
    S_OK
}

unsafe extern "C" fn export_interface(host: *mut Handle, name: *const c_char) -> *mut Handle {
    let host = get::<HostObject>(host);
    match host.inner.bus.export(&host.plugin, text(name)) {
        Some(interface) => make(&host.plugin, interface),
        None => std::ptr::null_mut(),
    }
}

unsafe extern "C" fn add_state(export: *mut Handle, name: *const c_char) -> *mut Handle {
    let (export, state) = (get::<InterfaceObject>(export), StateObject::default());
    match export.inner.add(text(name), Member::State(state.clone())) {
        true => make(&export.plugin, state),
        false => std::ptr::null_mut(),
    }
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
    result(get::<InterfaceObject>(export).inner.add(text(name), member))
}

unsafe extern "C" fn add_event(export: *mut Handle, name: *const c_char) -> *mut Handle {
    let (export, event) = (get::<InterfaceObject>(export), EventObject::default());
    match export.inner.add(text(name), Member::Event(event.clone())) {
        true => make(&export.plugin, event),
        false => std::ptr::null_mut(),
    }
}

unsafe extern "C" fn state_set(state: *mut Handle, data: *const u8, len: usize) {
    let state = get::<StateObject>(state);
    state.inner.set(&state.plugin, bytes(data, len));
}

unsafe extern "C" fn state_clear(state: *mut Handle) {
    let state = get::<StateObject>(state);
    state.inner.clear(&state.plugin);
}

unsafe extern "C" fn state_for_each(state: *mut Handle, cb: Option<DataFn>, ctx: *mut c_void) {
    if let Some(cb) = cb {
        for value in get::<StateObject>(state).inner.values() {
            cb(ctx, value.as_ptr(), value.len());
        }
    }
}

unsafe extern "C" fn publish(event: *mut Handle, data: *const u8, len: usize) {
    get::<EventObject>(event).inner.publish(bytes(data, len));
}

unsafe extern "C" fn get_device(host: *mut Handle, name: *const c_char) -> *mut Handle {
    let host = get::<HostObject>(host);
    match host.inner.bus.device(&host.plugin, text(name)) {
        Some(device) => make(&host.plugin, device),
        None => std::ptr::null_mut(),
    }
}

unsafe extern "C" fn on_request(
    device: *mut Handle,
    command: *const c_char,
    cb: Option<CommandFn>,
    ctx: *mut c_void,
) -> HRESULT {
    let (device, ctx) = (get::<DeviceObject>(device), Ctx(ctx));
    let Some(cb) = cb else {
        return E_INVALIDARG;
    };
    let handler = move |cmd: &mut Command| unsafe { call_command(cb, ctx.get(), cmd) };
    result(device.inner.on_request(&device.plugin, text(command), Arc::new(handler)))
}

unsafe fn call_command(cb: CommandFn, ctx: *mut c_void, cmd: &mut Command) -> HRESULT {
    cmd.out.resize(cmd.out_cap, 0);
    let mut c = CCommand {
        struct_size: std::mem::size_of::<CCommand>() as u32,
        unit: cmd.unit,
        data: cmd.data.as_ptr(),
        len: cmd.data.len(),
        out: cmd.out.as_mut_ptr(),
        out_cap: cmd.out_cap,
        out_len: 0,
        status: cmd.status,
        reply: cmd.reply as u32,
    };
    let hr = cb(ctx, &mut c);
    cmd.out.truncate(c.out_len);
    cmd.status = c.status;
    cmd.reply = c.reply != 0;
    hr
}

unsafe extern "C" fn claim_device(device: *mut Handle, raw: *const CRawDevice) -> HRESULT {
    if raw.is_null() || ((*raw).struct_size as usize) < std::mem::size_of::<CRawDevice>() {
        return E_INVALIDARG;
    }
    let device = get::<DeviceObject>(device);
    result(device.inner.claim(&device.plugin, Arc::new(Raw(*raw))))
}

unsafe extern "C" fn add_loader(
    host: *mut Handle,
    cb: Option<LoaderFn>,
    ctx: *mut c_void,
) -> HRESULT {
    let host = get::<HostObject>(host);
    let Some(callback) = cb else {
        return E_INVALIDARG;
    };
    let (plugin, ctx) = (host.plugin.clone(), Ctx(ctx));
    host.inner.loaders.lock().unwrap().push(Loader { plugin, callback, ctx });
    S_OK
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
#[cfg(test)]
pub mod test {
    use super::*;
    use srs_plugin::Host;

    pub struct TestBus {
        pub bus: &'static Bus,
        pub context: &'static Context,
    }

    impl TestBus {
        pub fn new(game_id: &str, config: &str) -> Self {
            let bus: &'static Bus = Box::leak(Box::default());
            let context = Box::leak(Box::new(Context {
                bus,
                doc: Box::leak(Box::new(TomlDoc::parse(config))),
                game_id: CString::new(game_id).unwrap(),
                loaders: Mutex::default(),
            }));
            Self { bus, context }
        }

        pub fn plugin(&self, name: &str) -> (Arc<Plugin>, Host) {
            let plugin = self.bus.add_plugin(name, name).unwrap();
            let host = unsafe { Host::from_raw(make_host(&plugin, self.context)) };
            (plugin, host)
        }
    }
}

#[cfg(test)]
mod tests {
    use srs_plugin::{Failed, Handled, Pass};

    use super::test::TestBus;
    use super::*;

    #[test]
    fn plugins_offer_interfaces_to_each_other() {
        let t = TestBus::new("", "");
        let (phone, phone_host) = t.plugin("phone");
        let (user, user_host) = t.plugin("user");
        let log = Arc::new(Mutex::new(Vec::new()));

        let export = phone_host.export("remote").unwrap();
        let seen = log.clone();
        export.input("vibrate", move |data| seen.lock().unwrap().push(data.to_vec())).unwrap();
        let connected = export.event("connected").unwrap();
        let mode = export.state("mode").unwrap();

        let remote = user_host.plugin("phone").interface("remote").unwrap();
        let seen = log.clone();
        remote.subscribe("connected", move |data| seen.lock().unwrap().push(data.to_vec())).unwrap();
        remote.send("vibrate", &[1]).unwrap();
        phone.flush();
        connected.publish(&[2]);
        user.flush();
        assert_eq!(*log.lock().unwrap(), [[1], [2]]);

        remote.state("mode").unwrap().set(&[7]);
        let mut values = Vec::new();
        mode.for_each(|data| values.push(data.to_vec()));
        assert_eq!(values, [[7]]);

        assert!(remote.send("connected", &[]).is_err());
        assert!(remote.subscribe("vibrate", |_| {}).is_err());
        assert!(remote.state("nope").is_err());
        assert!(phone_host.plugin("user").interface("remote").is_err());
    }

    #[test]
    fn requests_go_through_the_c_interface() {
        let t = TestBus::new("", "");
        let device = t.bus.add_device("x", None, &[(1, "echo"), (2, "fail")]);
        let (_, host) = t.plugin("a");
        let x = host.device("x").unwrap();
        x.on_request("echo", |cmd| {
            if cmd.data.is_empty() {
                return Pass;
            }
            cmd.reply(cmd.data);
            cmd.set_status(5);
            cmd.set_reply(false);
            Handled
        })
        .unwrap();
        x.on_request("fail", |_| Failed(E_INVALIDARG)).unwrap();
        assert!(x.on_request("nope", |_| Handled).is_err());

        let mut cmd = Command::new(&[1, 2, 3], 2);
        assert_eq!(device.dispatch(1, &mut cmd), Some(S_OK));
        assert_eq!((&cmd.out[..], cmd.status, cmd.reply), (&[1u8, 2][..], 5, false));
        assert_eq!(device.dispatch(1, &mut Command::new(&[], 0)), None);
        assert_eq!(device.dispatch(2, &mut Command::new(&[], 0)), Some(E_INVALIDARG));
    }

    #[test]
    fn plugins_read_their_own_section() {
        let config = "[plugin.a]\nport = 'COM3'\nled = 1\n[plugin.a.sub]\nn = 5\n[plugin.b]\nx = 1";
        let t = TestBus::new("SDEZ", config);
        let (_, host) = t.plugin("a");
        let cfg = host.config();
        assert_eq!(host.game_id(), "SDEZ");
        assert_eq!(host.version(), SRS_VERSION);
        assert_eq!(cfg.string("port", "COM5"), "COM3");
        assert_eq!(cfg.string("name", "é"), "é");
        assert!(!cfg.bool("led", false));
        assert_eq!(cfg.section("sub").int("n", 0), 5);
        assert_eq!(t.context.doc.unused_keys(), ["plugin.b.x"]);
    }
}
