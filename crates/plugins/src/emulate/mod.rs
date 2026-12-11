//! Built-in `emulate.*` plugins (`hwmon`, `io4`, `led15070`, `net`, `nfc`, `nusec`, `vfd`).
//!
//! Each plugin claims its raw OS transport(s) from `devices`, decodes the wire protocol into a
//! `"commands"` [`CommandChannel`] on its own flat service (`provides("<dev>")`), and attaches
//! its default command handler plus simple `State`/`Input`/`Hook`/`Event` abstractions.

mod hwmon;
mod io4;
pub(crate) mod keys;
mod led15070;
mod net;
mod net_wire;
mod nfc;
mod nusec;
mod vfd;
pub mod wire;

use std::sync::Mutex;

use srs_plugin::abi::HResult;
use srs_plugin::{
    CommandChannel, Config, Devices, Export, Flow, Host, RawDevice, Registrar, Request, Result,
    TypedService,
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

fn register_single<R: RawDevice>(
    reg: &mut Registrar<'_>,
    dev_name: &'static str,
    commands: &'static [(u32, &'static str)],
    make: fn(CommandChannel) -> R,
    init: ModuleInit,
) {
    let plugin_name = format!("emulate.{dev_name}");
    reg.name(&plugin_name);
    let prov = reg.provides(dev_name);
    let cfg = reg.uses_as::<Config>();
    let devices = reg.uses_as::<Devices>();
    reg.on_init(move |host| {
        let export = prov.open(&host)?;
        let ch = export.command_channel("commands")?;
        ch.set_command_names(commands);
        init(host, ch, export, cfg)?;
        if let Ok(dev) = devices.get(&host)?.get(dev_name) {
            dev.claim(make(ch))?;
        }
        Ok(())
    });
}

fn register_multi<R: RawDevice>(
    reg: &mut Registrar<'_>,
    kind_name: &'static str,
    commands: &'static [(u32, &'static str)],
    make: fn(CommandChannel, u32) -> R,
    init: ModuleInit,
) {
    let plugin_name = format!("emulate.{kind_name}");
    reg.name(&plugin_name);
    let prov = reg.provides(kind_name);
    let cfg = reg.uses_as::<Config>();
    let devices = reg.uses_as::<Devices>();
    reg.on_init(move |host| {
        let export = prov.open(&host)?;
        let ch = export.command_channel("commands")?;
        ch.set_command_names(commands);
        init(host, ch, export, cfg)?;
        let devices = devices.get(&host)?;
        for unit in 0..8u32 {
            if let Ok(dev) = devices.get(&format!("{kind_name}.{unit}")) {
                dev.claim(make(ch, unit))?;
            }
        }
        Ok(())
    });
}

pub fn register_all() -> Vec<Box<dyn FnOnce(&mut Registrar<'_>)>> {
    vec![
        Box::new(|r| register_single(r, "hwmon", hwmon::COMMANDS, IoctlChannelRaw, hwmon::init)),
        Box::new(|r| register_single(r, "io4", wire::io4::COMMANDS, wire::io4::Board::new, io4::init)),
        Box::new(|r| register_multi(r, "led15070", wire::led15070::COMMANDS, wire::led15070::Board::new, led15070::init)),
        Box::new(|r| register_single(r, "net", net_wire::COMMANDS, IoctlChannelRaw, net::init)),
        Box::new(|r| register_single(r, "nfc", wire::nfc::COMMANDS, wire::nfc::Reader::new, nfc::init)),
        Box::new(|r| register_single(r, "nusec", nusec::COMMANDS, IoctlChannelRaw, nusec::init)),
        Box::new(|r| register_single(r, "vfd", wire::vfd::COMMANDS, wire::vfd::Display::new, vfd::init)),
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
        "config", "devices", "hwmon", "io4", "led15070", "net", "nfc", "nusec", "vfd",
    ];

    pub struct Rig<D> {
        pub device: D,
        pub plugin: Arc<Plugin>,
        pub host: Host,
        pub builtin: Arc<Plugin>,
    }

    pub type Log = Arc<Mutex<Vec<(String, Vec<u8>)>>>;

    pub(crate) fn init_io4_for_test(t: &TestBus) -> CommandChannel {
        let (_, h) = t.plugin_with("emulate.io4", &["io4"], &["config"]);
        let export = h.open(ProvideHandle(1)).unwrap();
        let ch = export.command_channel("commands").unwrap();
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
            let (_, svc_name, init) = super::MODULES
                .iter()
                .copied()
                .find(|(name, _, _)| *name == dev_name)
                .expect("unknown test module");
            let plugin_name = format!("emulate.{dev_name}");
            let (builtin, h) = t.plugin_with(&plugin_name, &[svc_name], &["config"]);
            let export = h.open(ProvideHandle(1)).unwrap();
            let ch = export.command_channel("commands").unwrap();
            let device = make_device(ch);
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
