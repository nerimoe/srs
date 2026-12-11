//! Built-in `emulate.handler.*` plugins: default command implementations and simple abstractions
//! (`io4`, `nfc`, `led15070`, `vfd`, `nusec`, `hwmon`, `net`).

mod hwmon;
mod io4;
pub(crate) mod keys;
mod led15070;
mod net;
mod net_wire;
mod nfc;
mod nusec;
mod vfd;

use std::sync::Mutex;

use srs_plugin::abi::HResult;
use srs_plugin::{
    CommandChannel, Config, Devices, Export, Flow, Host, Protocol, RawDevice, Registrar, Request,
    Result, TypedService,
};

type ModuleInit = fn(Host, CommandChannel, Export, TypedService<Config>) -> Result<()>;

#[cfg(test)]
const MODULES: [(&str, &str, ModuleInit); 7] = [
    ("hwmon", "hwmon", hwmon::init),
    ("io4", "io4", io4::init),
    ("led15070", "led15070", led15070::init),
    ("net", "net", net::init),
    ("nfc", "nfc", nfc::init),
    ("nusec", "nusec", nusec::init),
    ("vfd", "vfd", vfd::init),
];

/// Claims a direct IOCTL/Net raw device and forwards `on_ioctl` into a service's `CommandChannel`.
struct IoctlChannelRaw(CommandChannel);

impl RawDevice for IoctlChannelRaw {
    fn on_write(&self, _data: &[u8]) -> HResult {
        srs_plugin::abi::S_OK
    }

    fn on_read(&self, _out: &mut [u8]) -> std::result::Result<usize, HResult> {
        Ok(0)
    }

    fn on_ioctl(
        &self,
        code: u32,
        data: &[u8],
        out: &mut [u8],
    ) -> Option<std::result::Result<usize, HResult>> {
        let res = self.0.dispatch_into(0, code, data, out, 0, true);
        if !res.handled {
            return None;
        }
        if res.status != 0 {
            return Some(Err(winhook::hr_from_win32(res.status)));
        }
        Some(Ok(res.out_len))
    }
}

/// Registers a handler for a framed device: obtains the command channel from `protocol.<dev>`.
fn register_framed(reg: &mut Registrar<'_>, dev_name: &'static str, init: ModuleInit) {
    let plugin_name = format!("emulate.handler.{dev_name}");
    let proto_name = format!("protocol.{dev_name}");
    reg.name(&plugin_name);
    let prov = reg.provides(dev_name);
    let cfg = reg.uses_as::<Config>();
    let proto = reg.uses(&proto_name);
    reg.on_init(move |host| {
        let proto = Protocol::new(proto.get(&host)?)?;
        let export = prov.open(&host)?;
        init(host, proto.channel(), export, cfg)
    });
}

/// Registers a handler for a direct-command device (`nusec`, `hwmon`, `net`): exports a
/// `"commands"` `CommandChannel` on its own service and claims the raw device from `devices`.
fn register_direct(
    reg: &mut Registrar<'_>,
    dev_name: &'static str,
    commands: &'static [(u32, &'static str)],
    init: ModuleInit,
) {
    let plugin_name = format!("emulate.handler.{dev_name}");
    reg.name(&plugin_name);
    let prov = reg.provides(dev_name);
    let cfg = reg.uses_as::<Config>();
    let devices = reg.uses_as::<Devices>();
    reg.on_init(move |host| {
        let export = prov.open(&host)?;
        let ch = export.command_channel("commands")?;
        ch.set_command_names(commands);
        if let Ok(device) = devices.get(&host)?.get(dev_name) {
            device.claim(IoctlChannelRaw(ch))?;
        }
        init(host, ch, export, cfg)
    });
}

pub fn register_all() -> Vec<Box<dyn FnOnce(&mut Registrar<'_>)>> {
    vec![
        Box::new(|r| register_direct(r, "hwmon", hwmon::COMMANDS, hwmon::init)),
        Box::new(|r| register_framed(r, "io4", io4::init)),
        Box::new(|r| register_framed(r, "led15070", led15070::init)),
        Box::new(|r| register_direct(r, "net", net_wire::COMMANDS, net::init)),
        Box::new(|r| register_framed(r, "nfc", nfc::init)),
        Box::new(|r| register_direct(r, "nusec", nusec::COMMANDS, nusec::init)),
        Box::new(|r| register_framed(r, "vfd", vfd::init)),
    ]
}

fn handle_state<S: Send + 'static>(
    channel: CommandChannel,
    state: S,
    f: fn(&mut S, &mut Request) -> Flow,
) -> Result<()> {
    let state = Mutex::new(state);
    channel.on_command(move |cmd| f(&mut state.lock().unwrap(), cmd))
}

#[cfg(test)]
pub mod test {
    use std::sync::{Arc, Mutex};

    use bus::Plugin;
    use srs_plugin::{
        CommandChannel, Config, Host, Import, Interface, ProvideHandle, ServiceHandle,
    };

    use crate::host::test::TestBus;

    const ALL_SERVICES: &[&str] = &[
        "config",
        "devices",
        "hwmon",
        "io4",
        "led15070",
        "net",
        "nfc",
        "nusec",
        "vfd",
        "protocol.io4",
        "protocol.led15070",
        "protocol.nfc",
        "protocol.vfd",
    ];

    pub struct Rig<D> {
        pub device: D,
        pub plugin: Arc<Plugin>,
        pub host: Host,
        pub builtin: Arc<Plugin>,
    }

    pub type Log = Arc<Mutex<Vec<(String, Vec<u8>)>>>;

    pub(crate) fn init_io4_for_test(t: &TestBus) -> CommandChannel {
        let (_, ph) = t.plugin_with("emulate.protocol.io4", &["protocol.io4"], &[]);
        let ch = ph.open(ProvideHandle(1)).unwrap().command_channel("commands").unwrap();
        let (_, h) = t.plugin_with("emulate.handler.io4", &["io4"], &["config"]);
        let export = h.open(ProvideHandle(1)).unwrap();
        let cfg = unsafe { std::mem::transmute::<u32, srs_plugin::TypedService<Config>>(1) };
        super::io4::init(h, ch, export, cfg).unwrap();
        ch
    }

    impl<D> Rig<D> {
        pub fn new(
            dev_name: &str,
            config: &str,
            game_id: &str,
            make_device: impl FnOnce(CommandChannel) -> D,
        ) -> Self {
            let t = TestBus::new(game_id, config);
            let proto_svc = format!("protocol.{dev_name}");
            let (_, ph) = t.plugin_with(&format!("emulate.protocol.{dev_name}"), &[&proto_svc], &[]);
            let ch = ph.open(ProvideHandle(1)).unwrap().command_channel("commands").unwrap();
            let device = make_device(ch);

            let (_, svc_name, init) = super::MODULES
                .iter()
                .copied()
                .find(|(name, _, _)| *name == dev_name)
                .expect("unknown test module");
            let plugin_name = format!("emulate.handler.{dev_name}");
            let (builtin, h) = t.plugin_with(&plugin_name, &[svc_name], &["config"]);
            let export = h.open(ProvideHandle(1)).unwrap();
            let cfg = unsafe { std::mem::transmute::<u32, srs_plugin::TypedService<Config>>(1) };
            init(h, ch, export, cfg).unwrap();

            let (plugin, host) = t.plugin_with("test", &[], ALL_SERVICES);
            Self { device, plugin, host, builtin }
        }

        pub fn service(&self, name: &str) -> Interface {
            let idx = ALL_SERVICES.iter().position(|&s| s == name).expect("unknown test service");
            self.host.resolve(ServiceHandle((idx + 1) as u32)).unwrap()
        }

        pub fn service_as<T: Import>(&self) -> T {
            T::new(self.service(T::INTERFACE)).unwrap()
        }

        pub fn record(&self, interface: &str, events: &[&str]) -> Log {
            let log = Log::default();
            let interface = self.service(interface);
            for event in events {
                let (log, name) = (log.clone(), event.to_string());
                let push = move |data: &[u8]| log.lock().unwrap().push((name.clone(), data.to_vec()));
                interface.subscribe(event, push).unwrap();
            }
            log
        }

        pub fn recorded(&self, log: &Log) -> Vec<(String, Vec<u8>)> {
            self.plugin.flush();
            std::mem::take(&mut log.lock().unwrap())
        }
    }
}