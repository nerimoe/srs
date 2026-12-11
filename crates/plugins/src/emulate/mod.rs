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

use std::marker::PhantomData;
use std::sync::Mutex;

use srs_plugin::abi::HResult;
use srs_plugin::plugin::register;
use srs_plugin::settings::Config;
use srs_plugin::{
    CommandChannel, Devices, Export, Flow, Host, Plugin, RawDevice, Registrar, Request, Result,
};

/// A device of the cabinet. Becomes a plugin as [`Emulate`].
pub trait Emulator: 'static {
    /// Name of the service, and of the device
    const NAME: &'static str;
    /// `emulate.<NAME>`
    const PLUGIN: &'static str;
    const COMMANDS: &'static [(u32, &'static str)];
    /// Whether there may be several, called `<NAME>.0` and so on.
    const UNITS: bool = false;
    type Config: Config;
    type Raw: RawDevice;

    /// Translates between what the game reads and writes, and commands.
    fn raw(commands: CommandChannel, unit: u32) -> Self::Raw;

    /// Handles the commands, and offers the rest of the service.
    fn init(host: Host, commands: CommandChannel, svc: Export, config: Self::Config) -> Result<()>;
}

pub struct Emulate<E>(PhantomData<fn() -> E>);

impl<E: Emulator> Plugin for Emulate<E> {
    const NAME: &'static str = E::PLUGIN;
    const PROVIDES: &'static [&'static str] = &[E::NAME];
    type Config = E::Config;
    type Uses = Devices;

    fn start(host: &Host, config: E::Config, devices: Devices) -> Result<Self> {
        let svc = host.provide(E::NAME)?;
        let commands = svc.command_channel("commands")?;
        commands.set_command_names(E::COMMANDS);
        E::init(*host, commands, svc, config)?;
        let names = match E::UNITS {
            true => (0..8).map(|unit| format!("{}.{unit}", E::NAME)).collect(),
            false => vec![E::NAME.to_string()],
        };
        for (unit, name) in names.iter().enumerate() {
            if let Ok(device) = devices.get(name) {
                device.claim(E::raw(commands, unit as u32))?;
            }
        }
        Ok(Self(PhantomData))
    }
}

pub const ALL: [fn(&mut Registrar<'_>); 7] = [
    register::<Emulate<hwmon::Hwmon>>,
    register::<Emulate<io4::Io4Board>>,
    register::<Emulate<led15070::Led15070>>,
    register::<Emulate<net::Net>>,
    register::<Emulate<nfc::NfcReader>>,
    register::<Emulate<nusec::Nusec>>,
    register::<Emulate<vfd::Vfd>>,
];

/// Claims a direct IOCTL/Net raw device and forwards `on_ioctl` into a service's `CommandChannel`.
pub struct IoctlChannelRaw(CommandChannel);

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
    use srs_plugin::settings::Config;
    use srs_plugin::{CommandChannel, Host, Import, Interface, Result};

    use super::Emulator;
    use crate::host::test::TestBus;

    const ALL_SERVICES: &[&str] = &[
        "devices", "hwmon", "io4", "led15070", "net", "nfc", "nusec", "vfd",
    ];

    pub struct Rig<D> {
        pub device: D,
        pub plugin: Arc<Plugin>,
        pub host: Host,
        pub builtin: Arc<Plugin>,
    }

    pub type Log = Arc<Mutex<Vec<(String, Vec<u8>)>>>;

    /// Starts a device without a game that has it.
    fn init<E: Emulator>(t: &TestBus) -> Result<(Arc<Plugin>, CommandChannel)> {
        let (plugin, host) = t.plugin_with(E::PLUGIN, &[E::NAME], &[]);
        let svc = host.provide(E::NAME)?;
        let commands = svc.command_channel("commands")?;
        E::init(host, commands, svc, E::Config::read(&host.settings()))?;
        Ok((plugin, commands))
    }

    pub(crate) fn init_io4_for_test(t: &TestBus) -> CommandChannel {
        init::<super::io4::Io4Board>(t).unwrap().1
    }

    impl<D> Rig<D> {
        pub fn new(
            dev_name: &str,
            config: &str,
            game_id: &str,
            make_device: impl FnOnce(CommandChannel) -> D,
        ) -> Self {
            let t = TestBus::new(game_id, config);
            let init = match dev_name {
                "io4" => init::<super::io4::Io4Board>,
                "led15070" => init::<super::led15070::Led15070>,
                "net" => init::<super::net::Net>,
                "nfc" => init::<super::nfc::NfcReader>,
                "vfd" => init::<super::vfd::Vfd>,
                other => panic!("unknown test module {other}"),
            };
            let (builtin, commands) = init(&t).unwrap();
            let device = make_device(commands);

            let (plugin, host) = t.plugin_with("test", &[], ALL_SERVICES);
            Self { device, plugin, host, builtin }
        }

        pub fn service(&self, name: &str) -> Interface {
            self.host.service(name).unwrap()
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
