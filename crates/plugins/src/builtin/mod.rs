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

use srs_plugin::{Device, Flow, Host, Request, Result};

pub(crate) const MODULES: [(&str, fn(Host, Device) -> Result<()>); 7] = [
    ("hwmon", hwmon::init),
    ("io4", io4::init),
    ("led15070", led15070::init),
    ("net", net::init),
    ("nfc", nfc::init),
    ("nusec", nusec::init),
    ("vfd", vfd::init),
];

pub fn init(host: Host) -> Result<()> {
    // A device that is disabled in the config does not exist, and its interface neither.
    for (name, init) in MODULES {
        if let Ok(device) = host.device(name) {
            init(host, device)?;
        }
    }
    Ok(())
}

/// Attaches a default (tail) device command handler that owns mutable state.
fn handle_state<S: Send + 'static>(
    device: Device,
    state: S,
    f: fn(&mut S, &mut Request) -> Flow,
) -> Result<()> {
    let state = Mutex::new(state);
    device.on_command_default(move |cmd| f(&mut state.lock().unwrap(), cmd))
}

/// Runs `builtin` behind the real command parsers.
#[cfg(test)]
pub mod test {
    use std::sync::{Arc, Mutex};

    use bus::{Bus, Plugin};
    use srs_plugin::Host;

    use crate::host::test::TestBus;

    pub struct Rig<D> {
        pub device: D,
        /// A plugin next to `builtin`.
        pub plugin: Arc<Plugin>,
        pub host: Host,
        pub builtin: Arc<Plugin>,
    }

    pub type Log = Arc<Mutex<Vec<(String, Vec<u8>)>>>;

    impl<D> Rig<D> {
        pub fn new(config: &str, game_id: &str, device: impl FnOnce(&Bus) -> D) -> Self {
            let t = TestBus::new(game_id, config);
            let device = device(t.bus);
            let (builtin, host) = t.plugin("builtin");
            super::init(host).unwrap();
            let (plugin, host) = t.plugin("test");
            Self { device, plugin, host, builtin }
        }

        /// Records events of an interface.
        pub fn record(&self, interface: &str, events: &[&str]) -> Log {
            let log = Log::default();
            let interface = self.host.plugin("builtin").interface(interface).unwrap();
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
