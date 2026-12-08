//! The plugin every other one builds on. It handles each command the way a cabinet without
//! extras would, and exports interfaces to feed it and listen to it.

mod hwmon;
mod io4;
mod keys;
mod led15070;
mod nfc;
mod nusec;
mod vfd;

use std::sync::{Arc, Mutex};

use srs_plugin::{Device, Host, Outcome, Request, Result};

pub fn init(host: Host) -> Result<()> {
    // A device that is disabled in the config does not exist, and its interface neither.
    let modules: [(&str, fn(Host, Device) -> Result<()>); 6] = [
        ("hwmon", hwmon::init),
        ("io4", io4::init),
        ("led15070", led15070::init),
        ("nfc", nfc::init),
        ("nusec", nusec::init),
        ("vfd", vfd::init),
    ];
    for (name, init) in modules {
        if let Ok(device) = host.device(name) {
            init(host, device)?;
        }
    }
    Ok(())
}

/// Registers handlers that work on shared state.
struct Commands<S> {
    device: Device,
    state: Arc<Mutex<S>>,
}

impl<S: Send + 'static> Commands<S> {
    fn new(device: Device, state: S) -> Self {
        Self {
            device,
            state: Arc::new(Mutex::new(state)),
        }
    }

    fn on(&self, command: &str, f: fn(&mut S, &mut Request) -> Outcome) -> Result<()> {
        let state = self.state.clone();
        self.device.on_request(command, move |cmd| f(&mut state.lock().unwrap(), cmd))
    }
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
