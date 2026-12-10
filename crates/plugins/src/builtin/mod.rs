//! The plugin every other one builds on. It handles each command the way a cabinet without
//! extras would, and exports interfaces to feed it and listen to it.

mod hwmon;
mod io4;
pub(crate) mod keys;
mod led15070;
mod net;
mod nfc;
mod nusec;
mod vfd;

use std::sync::Mutex;

use srs_plugin::{Config, Device, Flow, Host, ProvideHandle, Registrar, Request, Result, TypedService};

type ModuleInit = fn(Host, Device, ProvideHandle, TypedService<Config>) -> Result<()>;

#[cfg(test)]
const MODULES: [(&str, ModuleInit); 7] = [
    ("hwmon", hwmon::init),
    ("io4", io4::init),
    ("led15070", led15070::init),
    ("net", net::init),
    ("nfc", nfc::init),
    ("nusec", nusec::init),
    ("vfd", vfd::init),
];

fn register_module(reg: &mut Registrar<'_>, name: &'static str, init: ModuleInit) {
    reg.name(name);
    let prov = reg.provides(name);
    let cfg = reg.uses_as::<Config>();
    let _emulate = reg.uses("emulate");
    reg.on_init(move |host| match host.device(name) {
        Ok(device) => init(host, device, prov, cfg),
        Err(_) => Ok(()),
    });
}

pub(crate) const REGISTERS: [fn(&mut Registrar<'_>); 7] = [
    |r| register_module(r, "hwmon", hwmon::init),
    |r| register_module(r, "io4", io4::init),
    |r| register_module(r, "led15070", led15070::init),
    |r| register_module(r, "net", net::init),
    |r| register_module(r, "nfc", nfc::init),
    |r| register_module(r, "nusec", nusec::init),
    |r| register_module(r, "vfd", vfd::init),
];

/// Attaches a default (tail) device command handler that owns mutable state.
fn handle_state<S: Send + 'static>(
    device: Device,
    state: S,
    f: fn(&mut S, &mut Request) -> Flow,
) -> Result<()> {
    let state = Mutex::new(state);
    device.on_command(move |cmd| f(&mut state.lock().unwrap(), cmd))
}

/// Runs built-in hardware plugins behind the real protocol codecs.
#[cfg(test)]
pub mod test {
    use std::sync::{Arc, Mutex};

    use bus::{Bus, Plugin};
    use srs_plugin::{Config, Host, Import, Interface, ProvideHandle, ServiceHandle};

    use crate::host::test::TestBus;

    const ALL_SERVICES: &[&str] = &[
        "config", "hwmon", "io4", "led15070", "net", "nfc", "nusec", "vfd",
    ];

    pub struct Rig<D> {
        pub device: D,
        /// A test plugin running alongside the built-in plugin.
        pub plugin: Arc<Plugin>,
        pub host: Host,
        pub builtin: Arc<Plugin>,
    }

    pub type Log = Arc<Mutex<Vec<(String, Vec<u8>)>>>;

    pub(crate) fn init_io4_for_test(t: &TestBus) {
        let (_, h) = t.plugin_with("io4", &["io4"], &["config"]);
        let dev = h.device("io4").unwrap();
        let cfg = unsafe { std::mem::transmute::<u32, srs_plugin::TypedService<Config>>(1) };
        super::io4::init(h, dev, ProvideHandle(1), cfg).unwrap();
    }

    impl<D> Rig<D> {
        pub fn new(config: &str, game_id: &str, device: impl FnOnce(&Bus) -> D) -> Self {
            let t = TestBus::new(game_id, config);
            let device = device(t.bus);
            let mut first = None;
            for (name, init) in super::MODULES {
                let (p, h) = t.plugin_with(name, &[name], &["config"]);
                if let Ok(dev) = h.device(name) {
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

        /// Records events of an interface.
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
