//! Connects plugins with devices and with each other.
//!
//! Devices decode what the game sends into commands. Plugins handle commands, and offer
//! interfaces to other plugins. One order rules everything: the order plugins are loaded in,
//! starting with `builtin`. Later plugins come first when handling commands, and can only use
//! interfaces of earlier ones.

mod command;
mod device;
mod interface;
mod plugin;

use std::collections::BTreeMap;
use std::sync::{Arc, OnceLock, RwLock};

use winhook::dprintf;

pub use command::{Command, CommandFn};
pub use device::{CommandNames, Device, RawDevice};
pub use interface::{DataFn, Event, Interface, Member, State};
pub use plugin::Plugin;

use device::Kind;

/// Creates a device for a COM port nothing else emulates.
pub type PortFactory = fn(&Bus, u32) -> Option<Arc<Device>>;

#[derive(Default)]
pub struct Bus {
    plugins: RwLock<Vec<Arc<Plugin>>>,
    interfaces: RwLock<Vec<Arc<Interface>>>,
    kinds: RwLock<BTreeMap<String, Arc<Kind>>>,
    devices: RwLock<BTreeMap<String, Arc<Device>>>,
    port_factory: OnceLock<PortFactory>,
}

/// A device as plugins see it.
pub struct DeviceRef {
    kind: Arc<Kind>,
    /// `None` for all units of a kind.
    device: Option<Arc<Device>>,
}

impl Bus {
    // ---- Devices ----

    /// `unit` is for kinds that can exist more than once.
    pub fn add_device(&self, kind: &str, unit: Option<u32>, names: CommandNames) -> Arc<Device> {
        let mut kinds = self.kinds.write().unwrap();
        let kind = kinds
            .entry(kind.to_string())
            .or_insert_with(|| Arc::new(Kind::new(kind, names)))
            .clone();
        let id = match unit {
            Some(unit) => format!("{}.{unit}", kind.name),
            None => kind.name.clone(),
        };
        let device = Arc::new(Device::new(id.clone(), kind, unit.unwrap_or(0)));
        self.devices.write().unwrap().insert(id, device.clone());
        device
    }

    pub fn set_port_factory(&self, factory: PortFactory) {
        let _ = self.port_factory.set(factory);
    }

    /// Finds `nfc`, `led15070` (all boards), `led15070.0`, or any unused port like `com5`.
    pub fn device(&self, plugin: &Plugin, name: &str) -> Option<DeviceRef> {
        let mut device = self.devices.read().unwrap().get(name).cloned();
        if device.is_none() {
            if let Some(kind) = self.kinds.read().unwrap().get(name).cloned() {
                return Some(DeviceRef { kind, device: None });
            }
            let port = name.strip_prefix("com").and_then(|n| n.parse().ok());
            device = port.and_then(|port| self.port_factory.get()?(self, port));
        }
        let Some(device) = device else {
            // `builtin` just tries everything it knows.
            if plugin.id != 0 {
                dprintf!("Plugins: {}: there is no device '{name}', or it is disabled\n", plugin.file);
            }
            return None;
        };
        Some(DeviceRef {
            kind: device.kind.clone(),
            device: Some(device),
        })
    }

    // ---- Plugins ----

    /// `None` if the name is taken.
    pub fn add_plugin(&self, name: &str, file: &str) -> Option<Arc<Plugin>> {
        let mut plugins = self.plugins.write().unwrap();
        if let Some(other) = plugins.iter().find(|p| p.alive() && p.name == name) {
            dprintf!("Plugins: {file}: {} is already called '{name}'\n", other.file);
            return None;
        }
        let plugin = Arc::new(Plugin::new(plugins.len(), name, file));
        plugins.push(plugin.clone());
        Some(plugin)
    }

    pub fn remove_plugin(&self, plugin: &Plugin) {
        plugin.kill();
        self.interfaces.write().unwrap().retain(|i| i.owner.id != plugin.id);
    }

    pub fn export(&self, plugin: &Arc<Plugin>, name: &str) -> Option<Arc<Interface>> {
        let mut interfaces = self.interfaces.write().unwrap();
        if interfaces.iter().any(|i| i.owner.id == plugin.id && i.name == name) {
            dprintf!("Plugins: {} exports '{name}' twice\n", plugin.file);
            return None;
        }
        let interface = Arc::new(Interface::new(plugin, name));
        interfaces.push(interface.clone());
        Some(interface)
    }

    pub fn import(&self, plugin: &Plugin, from: &str, name: &str) -> Option<Arc<Interface>> {
        let who = &plugin.file;
        let plugins = self.plugins.read().unwrap();
        let owner = plugins.iter().find(|p| p.alive() && p.name == from && p.id < plugin.id);
        let Some(owner) = owner else {
            dprintf!("Plugins: {who} needs plugin '{from}', which is not running or was not listed in its `requires`\n");
            return None;
        };
        let interfaces = self.interfaces.read().unwrap();
        let found = interfaces.iter().find(|i| i.owner.id == owner.id && i.name == name);
        if found.is_none() {
            dprintf!("Plugins: {who}: '{from}' has no interface '{name}' (is the device disabled?)\n");
        }
        found.cloned()
    }

    /// Logs who handles what, so users can see why two plugins don't mix.
    pub fn log_handlers(&self) {
        for device in self.devices.read().unwrap().values() {
            let claimants = device.claimants();
            let Some(winner) = claimants.first() else {
                continue;
            };
            dprintf!("Plugins: dev.{} -> {}\n", device.id, winner.file);
            for other in &claimants[1..] {
                dprintf!("Plugins: WARNING: {} also wants dev.{}, but {} has priority\n", other.file, device.id, winner.file);
            }
            let mut idle: Vec<_> = device.kind.chains().into_iter().flat_map(|c| c.1).collect();
            idle.retain(|p| p.id != 0);
            idle.sort_by_key(|p| p.id);
            idle.dedup_by_key(|p| p.id);
            for other in idle {
                dprintf!("Plugins: WARNING: {} gets no commands of dev.{}, because {} replaced the device\n", other.file, device.id, winner.file);
            }
        }
        for kind in self.kinds.read().unwrap().values() {
            for (command, chain) in kind.chains() {
                let external = chain.iter().filter(|p| p.id != 0).count();
                if external > 0 {
                    let files: Vec<_> = chain.iter().map(|p| p.file.as_str()).collect();
                    dprintf!("Plugins: {command} -> {}\n", files.join(", then "));
                }
                if external > 1 {
                    dprintf!("Plugins: WARNING: several plugins handle {command}. {} decides whether the others see it. To change that, give another one a higher priority in its [plugin.<name>]\n", chain[0].file);
                }
            }
        }
    }
}

impl DeviceRef {
    /// Handles a command, given by name or as `0x<opcode>`. False if there is no such command.
    pub fn on_request(&self, plugin: &Arc<Plugin>, command: &str, handler: CommandFn) -> bool {
        let handler = match &self.device {
            // All units share the handlers, so filter.
            Some(device) if device.id != self.kind.name => {
                let unit = device.unit;
                Arc::new(move |cmd: &mut Command| match cmd.unit == unit {
                    true => handler(cmd),
                    false => windows_sys::Win32::Foundation::S_FALSE,
                })
            }
            _ => handler,
        };
        let found = self.kind.add_handler(plugin, command, handler);
        if !found {
            dprintf!("Plugins: {}: '{}' has no command '{command}'\n", plugin.file, self.kind.name);
        }
        found
    }

    /// Replaces the device, command parser included. False if this is several units.
    pub fn claim(&self, plugin: &Arc<Plugin>, raw: Arc<dyn RawDevice>) -> bool {
        let Some(device) = &self.device else {
            let kind = &self.kind.name;
            dprintf!("Plugins: {}: there can be several '{kind}', claim '{kind}.0'\n", plugin.file);
            return false;
        };
        device.claim(plugin, raw);
        true
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{mpsc, Mutex};

    use windows_sys::core::HRESULT;
    use windows_sys::Win32::Foundation::{E_FAIL, S_FALSE, S_OK};

    use super::*;

    struct DummyRaw;
    impl RawDevice for DummyRaw {}

    const NAMES: CommandNames = &[(1, "a"), (2, "b")];

    fn answer(byte: u8, hr: HRESULT) -> CommandFn {
        Arc::new(move |cmd| {
            cmd.out.push(byte);
            cmd.status = byte as u32;
            hr
        })
    }

    fn run(device: &Device, opcode: u32) -> Option<(HRESULT, Vec<u8>, u32)> {
        let mut cmd = Command::new(&[], 8);
        let hr = device.dispatch(opcode, &mut cmd)?;
        Some((hr, cmd.out, cmd.status))
    }

    #[test]
    fn later_plugins_handle_first_and_can_pass() {
        let bus = Bus::default();
        let x = bus.add_device("x", None, NAMES);
        let [base, a, b] = ["builtin", "a", "b"].map(|n| bus.add_plugin(n, n).unwrap());
        let dev = bus.device(&b, "x").unwrap();
        // Registration order does not matter, load order does.
        assert!(dev.on_request(&b, "a", answer(3, S_FALSE)));
        assert!(dev.on_request(&base, "a", answer(1, S_OK)));
        assert_eq!(run(&x, 1), Some((S_OK, vec![1], 1)));
        assert!(dev.on_request(&a, "a", answer(2, S_OK)));
        assert_eq!(run(&x, 1), Some((S_OK, vec![2], 2)));
        bus.remove_plugin(&a);
        assert_eq!(run(&x, 1), Some((S_OK, vec![1], 1)));
        assert!(dev.on_request(&b, "b", answer(9, E_FAIL)));
        assert_eq!(run(&x, 2).unwrap().0, E_FAIL);
    }

    #[test]
    fn unnamed_commands_can_be_handled_but_typos_are_rejected() {
        let bus = Bus::default();
        let x = bus.add_device("x", None, NAMES);
        let a = bus.add_plugin("a", "a").unwrap();
        let dev = bus.device(&a, "x").unwrap();
        assert!(!dev.on_request(&a, "aa", answer(1, S_OK)));
        assert_eq!(run(&x, 0x99), None);
        assert!(dev.on_request(&a, "0x99", answer(1, S_OK)));
        assert!(run(&x, 0x99).is_some());
        assert!(bus.device(&a, "y").is_none());
    }

    #[test]
    fn the_last_claim_wins() {
        let bus = Bus::default();
        let (x0, x1) = (bus.add_device("x", Some(0), NAMES), bus.add_device("x", Some(1), NAMES));
        let [a, b] = ["a", "b"].map(|n| bus.add_plugin(n, n).unwrap());
        assert!(!bus.device(&a, "x").unwrap().claim(&a, Arc::new(DummyRaw)));
        let dev = bus.device(&a, "x.1").unwrap();
        assert!(dev.claim(&b, Arc::new(DummyRaw)));
        assert!(dev.claim(&a, Arc::new(DummyRaw)));
        assert_eq!(x1.claimants()[0].id, b.id);
        assert!(x0.raw().is_none());

        assert!(dev.on_request(&a, "a", answer(1, S_OK)));
        assert!(run(&x0, 1).is_none() && run(&x1, 1).is_some());
    }

    #[test]
    fn only_earlier_plugins_can_be_imported() {
        let bus = Bus::default();
        let [a, b] = ["a", "b"].map(|n| bus.add_plugin(n, n).unwrap());
        assert!(bus.add_plugin("a", "other.dll").is_none());
        bus.export(&a, "i").unwrap();
        bus.export(&b, "i").unwrap();
        assert!(bus.export(&a, "i").is_none());
        assert!(bus.import(&b, "a", "i").is_some());
        assert!(bus.import(&b, "a", "j").is_none());
        assert!(bus.import(&a, "b", "i").is_none());
        assert!(bus.import(&a, "a", "i").is_none());
    }

    #[test]
    fn state_prefers_the_plugin_loaded_last() {
        let bus = Bus::default();
        let [a, b] = ["a", "b"].map(|n| bus.add_plugin(n, n).unwrap());
        let state = State::default();
        let values = || state.values().iter().map(|v| v[0]).collect::<Vec<_>>();
        state.set(&b, &[2]);
        state.set(&a, &[1]);
        assert_eq!(values(), [2, 1]);
        state.clear(&b);
        assert_eq!(values(), [1]);
        bus.remove_plugin(&a);
        assert!(values().is_empty());
    }

    #[test]
    fn a_stuck_subscriber_blocks_nobody_else() {
        let bus = Bus::default();
        let [stuck, fine] = ["stuck", "fine"].map(|n| bus.add_plugin(n, n).unwrap());
        let event = Event::default();
        let (release, wait) = mpsc::channel::<()>();
        let wait = Mutex::new(wait);
        event.subscribe(&stuck, Arc::new(move |_| _ = wait.lock().unwrap().recv()));
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = seen.clone();
        event.subscribe(&fine, Arc::new(move |data| log.lock().unwrap().push(data[0])));
        for i in 0..5 {
            event.publish(&[i]);
        }
        fine.flush();
        assert_eq!(*seen.lock().unwrap(), [0, 1, 2, 3, 4]);
        drop(release);
    }
}
