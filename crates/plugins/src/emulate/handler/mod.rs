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

use bus::{Bus, CommandNames};
use srs_plugin::{
    Config, Device, Devices, Flow, Host, Protocol, ProvideHandle, Registrar, Request, Result,
    TypedService,
};

type ModuleInit = fn(Host, Device, ProvideHandle, TypedService<Config>) -> Result<()>;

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
        match proto.device() {
            Ok(device) => init(host, device, prov, cfg),
            Err(_) => Ok(()),
        }
    });
}

/// Registers a handler for a direct-command device (`nusec`, `hwmon`, `net`): obtains the device
/// directly from `devices` and attaches its command names.
fn register_direct(
    reg: &mut Registrar<'_>,
    bus: &'static Bus,
    dev_name: &'static str,
    commands: CommandNames,
    init: ModuleInit,
) {
    let plugin_name = format!("emulate.handler.{dev_name}");
    reg.name(&plugin_name);
    let prov = reg.provides(dev_name);
    let cfg = reg.uses_as::<Config>();
    let devices = reg.uses_as::<Devices>();
    reg.on_init(move |host| {
        if let Some(raw_dev) = bus.find_device(dev_name) {
            raw_dev.set_command_names(commands);
        }
        match devices.get(&host)?.get(dev_name) {
            Ok(device) => init(host, device, prov, cfg),
            Err(_) => Ok(()),
        }
    });
}

pub fn register_all(bus: &'static Bus) -> Vec<Box<dyn FnOnce(&mut Registrar<'_>)>> {
    vec![
        Box::new(move |r| register_direct(r, bus, "hwmon", hwmon::COMMANDS, hwmon::init)),
        Box::new(|r| register_framed(r, "io4", io4::init)),
        Box::new(|r| register_framed(r, "led15070", led15070::init)),
        Box::new(move |r| register_direct(r, bus, "net", net_wire::COMMANDS, net::init)),
        Box::new(|r| register_framed(r, "nfc", nfc::init)),
        Box::new(move |r| register_direct(r, bus, "nusec", nusec::COMMANDS, nusec::init)),
        Box::new(|r| register_framed(r, "vfd", vfd::init)),
    ]
}

fn handle_state<S: Send + 'static>(
    device: Device,
    state: S,
    f: fn(&mut S, &mut Request) -> Flow,
) -> Result<()> {
    let state = Mutex::new(state);
    device.on_command(move |cmd| f(&mut state.lock().unwrap(), cmd))
}

#[cfg(test)]
pub mod test {
    use std::sync::{Arc, Mutex};

    use bus::{Bus, Plugin};
    use srs_plugin::{Config, Devices, Host, Import, Interface, ProvideHandle, ServiceHandle};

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
    ];

    pub struct Rig<D> {
        pub device: D,
        pub plugin: Arc<Plugin>,
        pub host: Host,
        pub builtin: Arc<Plugin>,
    }

    pub type Log = Arc<Mutex<Vec<(String, Vec<u8>)>>>;

    fn ensure_devices_service(t: &TestBus) {
        if t.bus.service("devices").is_none() {
            let (_, dh) = t.plugin_with("devices", &["devices"], &[]);
            let _ = dh.open(ProvideHandle(1)).unwrap();
        }
    }

    pub(crate) fn init_io4_for_test(t: &TestBus) {
        ensure_devices_service(t);
        let (_, h) = t.plugin_with("emulate.handler.io4", &["io4"], &["config", "devices"]);
        let devs = Devices::new(h.resolve(ServiceHandle(2)).unwrap()).unwrap();
        let dev = devs.get("io4").unwrap();
        let cfg = unsafe { std::mem::transmute::<u32, srs_plugin::TypedService<Config>>(1) };
        super::io4::init(h, dev, ProvideHandle(1), cfg).unwrap();
    }

    impl<D> Rig<D> {
        pub fn new(config: &str, game_id: &str, device: impl FnOnce(&Bus) -> D) -> Self {
            let t = TestBus::new(game_id, config);
            let device = device(t.bus);
            ensure_devices_service(&t);
            let mut first = None;
            for (dev_name, svc_name, init) in super::MODULES {
                let plugin_name = format!("emulate.handler.{dev_name}");
                let (p, h) = t.plugin_with(&plugin_name, &[svc_name], &["config", "devices"]);
                let devs = Devices::new(h.resolve(ServiceHandle(2)).unwrap()).unwrap();
                if let Ok(dev) = devs.get(dev_name) {
                    let cfg =
                        unsafe { std::mem::transmute::<u32, srs_plugin::TypedService<Config>>(1) };
                    init(h, dev, ProvideHandle(1), cfg).unwrap();
                    if first.is_none() {
                        first = Some(p);
                    }
                }
            }
            let (plugin, host) = t.plugin_with("test", &[], ALL_SERVICES);
            Self { device, plugin, host, builtin: first.unwrap() }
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