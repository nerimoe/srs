//! Built-in `emulate.*` plugins (`hwmon`, `io4`, `led15070`, `led15093`, `net`, `nfc`, `nusec`,
//! `slider`, `vfd`).
//!
//! Each answers the commands of one device, and offers a service through which other plugins can
//! take part without knowing any of them, e.g. by pressing a button. To `mux.*` they are like any
//! other plugin.

mod hwmon;
mod io4;
mod led15070;
mod led15093;
mod net;
#[cfg(test)]
mod net_wire;
mod nfc;
mod nusec;
mod slider;
mod vfd;

use std::marker::PhantomData;
use std::sync::Mutex;

use srs_plugin::command::{Handlers, HasCommands, Mux, Request};
use srs_plugin::plugin::register;
use srs_plugin::settings::Config;
use srs_plugin::{Ctx, Export, Flow, Plugin, Registrar, Result};

/// A device of the cabinet. Becomes a plugin as [`Emulate`].
pub trait Emulator: 'static {
    /// Name of the service
    const NAME: &'static str;
    /// `emulate.<NAME>`
    const PLUGIN: &'static str;
    type Device: HasCommands;
    type Config: Config;

    /// Handles the commands, and offers the rest of the service.
    fn init(ctx: Ctx, commands: Handlers, svc: Export, config: Self::Config) -> Result<()>;
}

pub struct Emulate<E>(PhantomData<fn() -> E>);

impl<E: Emulator> Plugin for Emulate<E> {
    const NAME: &'static str = E::PLUGIN;
    const PROVIDES: &'static [&'static str] = &[E::NAME];
    type Config = E::Config;
    type Uses = Mux<E::Device>;

    fn start(ctx: Ctx, config: E::Config, commands: Mux<E::Device>) -> Result<Self> {
        E::init(ctx, (*commands).clone(), ctx.provide(E::NAME)?, config)?;
        Ok(Self(PhantomData))
    }
}

pub const ALL: [fn(&mut Registrar<'_>); 9] = [
    register::<Emulate<hwmon::Hwmon>>,
    register::<Emulate<io4::Io4Board>>,
    register::<Emulate<led15070::Led15070>>,
    register::<Emulate<led15093::Led15093>>,
    register::<Emulate<net::Net>>,
    register::<Emulate<nfc::NfcReader>>,
    register::<Emulate<nusec::Nusec>>,
    register::<Emulate<slider::Slider>>,
    register::<Emulate<vfd::Vfd>>,
];

fn handle_state<S: Send + 'static>(
    commands: Handlers,
    state: S,
    f: fn(&mut S, &mut Request) -> Flow,
) -> Result<()> {
    let state = Mutex::new(state);
    commands.on_command(move |cmd| f(&mut state.lock().unwrap(), cmd))
}

/// Spawns a snapshot watcher that triggers `mux.<dev>.snapshot` rebuilds whenever any state or
/// hook on `iface` changes (plus a 50 ms refresh tick fallback).
pub(super) fn spawn_snapshot_watcher(ctx: Ctx, iface: Export, commands: &Handlers) -> Result<()> {
    let snapshots = commands.snapshot_publisher();
    ctx.spawn("snapshot", move |stop| {
        while !stop.is_set() && !iface.is_stopping() {
            let seq = iface.change_seq();
            snapshots.publish();
            if stop.is_set() || iface.is_stopping() {
                break;
            }
            let _ = iface.wait_changed(seq, std::time::Duration::from_millis(50));
        }
        snapshots.clear();
    })
}

#[cfg(test)]
pub mod test {
    use std::sync::{Arc, Mutex};

    use bus::Plugin;
    use srs_plugin::command::{serve_mux, Commands, Dispatcher, HasCommands, Mux};
    use srs_plugin::settings::Config;
    use srs_plugin::{Ctx, Import, Interface, Result};

    use super::Emulator;
    use crate::host::test::TestBus;

    const ALL_SERVICES: &[&str] = &[
        "hwmon", "io4", "led15070", "led15093", "net", "nfc", "nusec", "slider", "vfd", "mux.io4",
        "mux.nfc",
    ];

    pub struct Rig<D> {
        pub device: D,
        pub plugin: Arc<Plugin>,
        pub ctx: Ctx,
        pub builtin: Arc<Plugin>,
        bus: TestBus,
    }

    pub type Log = Arc<Mutex<Vec<(String, Vec<u8>)>>>;

    /// Starts a device without a game that has it.
    fn init<E: Emulator>(t: &TestBus) -> Result<(Arc<Plugin>, Dispatcher)> {
        let (frame, mux) = (E::Device::FRAME, E::Device::MUX);
        let device = Dispatcher::provide(t.plugin_with(frame, &[frame], &[]).1, frame, &[])?;
        let (_, ctx) = t.plugin_with(mux, &[mux], &[frame]);
        serve_mux(ctx, mux, Commands::new(ctx.service(frame)?)?)?;
        let (plugin, ctx) = t.plugin_with(E::PLUGIN, &[E::NAME], &[mux]);
        let commands = ctx.service_as::<Mux<E::Device>>()?;
        E::init(ctx, (*commands).clone(), ctx.provide(E::NAME)?, E::Config::read(&ctx.settings()))?;
        Ok((plugin, device))
    }

    pub(crate) fn init_io4_for_test(t: &TestBus) -> Dispatcher {
        init::<super::io4::Io4Board>(t).unwrap().1
    }

    pub(crate) fn init_slider_for_test(t: &TestBus) -> Dispatcher {
        init::<super::slider::Slider>(t).unwrap().1
    }

    impl<D> Rig<D> {
        pub fn new(
            dev_name: &str,
            config: &str,
            game_id: &str,
            make_device: impl FnOnce(Dispatcher) -> D,
        ) -> Self {
            let t = TestBus::new(game_id, config);
            let init = match dev_name {
                "io4" => init::<super::io4::Io4Board>,
                "led15070" => init::<super::led15070::Led15070>,
                "led15093" => init::<super::led15093::Led15093>,
                "slider" => init::<super::slider::Slider>,
                "net" => init::<super::net::Net>,
                "nfc" => init::<super::nfc::NfcReader>,
                "vfd" => init::<super::vfd::Vfd>,
                other => panic!("unknown test module {other}"),
            };
            let (builtin, commands) = init(&t).unwrap();
            let device = make_device(commands);

            let (plugin, ctx) = t.plugin_with("test", &[], ALL_SERVICES);
            Self { device, plugin, ctx, builtin, bus: t }
        }

        /// Another plugin, which uses `services`.
        pub fn plugin_using(&self, name: &str, services: &[&str]) -> (Arc<Plugin>, Ctx) {
            self.bus.plugin_with(name, &[], services)
        }

        pub fn service(&self, name: &str) -> Interface {
            self.ctx.service(name).unwrap()
        }

        pub fn service_as<T: Import>(&self) -> T {
            T::new(self.service(T::INTERFACE)).unwrap()
        }

        pub fn record(&self, interface: &str, states: &[&str]) -> Log {
            let log = Log::default();
            let interface = self.service(interface);
            for member in states {
                let (log, name) = (log.clone(), member.to_string());
                interface
                    .state(member)
                    .unwrap()
                    .subscribe(false, move |u| {
                        if let Some(data) = u.data {
                            log.lock().unwrap().push((name.clone(), data.to_vec()));
                        }
                    })
                    .unwrap();
            }
            log
        }

        pub fn recorded(&self, log: &Log) -> Vec<(String, Vec<u8>)> {
            self.plugin.flush();
            std::mem::take(&mut log.lock().unwrap())
        }
    }
}
