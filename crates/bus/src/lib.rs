//! Connects plugins with devices and with each other.
//!
//! Devices decode what the game sends into commands and expose two device-level hooks (`command`
//! and `reply`) plus a `device.<kind>.command` event. Plugins handle commands and offer global
//! services (with states, inputs, events, and hooks) as well as legacy owner-scoped interfaces.

mod command;
mod device;
mod interface;
pub mod ipc;
mod plugin;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, OnceLock, RwLock};

use winhook::dprintf;

pub use command::{Command, CommandFn};
pub use device::{CommandNames, Device, DeviceHook, Endpoint, RawDevice};
pub use interface::{
    DataFn, Event, Hook, HookBuf, HookFlow, HookFn, HookOutcome, Interface, MapFn, Member,
    SourcedDataFn, State,
};
pub use plugin::{Plugin, PluginOrder};

use device::Kind;

/// Creates a device for a COM port nothing else emulates.
pub type PortFactory = Box<dyn Fn(&Bus, u32) -> Option<Arc<Device>> + Send + Sync>;

#[derive(Default)]
pub struct Bus {
    plugins: RwLock<Vec<Arc<Plugin>>>,
    interfaces: RwLock<Vec<Arc<Interface>>>,
    services: RwLock<BTreeMap<String, Arc<Interface>>>,
    kinds: RwLock<BTreeMap<String, Arc<Kind>>>,
    devices: RwLock<BTreeMap<String, Arc<Device>>>,
    extra_ports: RwLock<BTreeSet<String>>,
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

    pub fn set_port_factory(
        &self,
        factory: impl Fn(&Bus, u32) -> Option<Arc<Device>> + Send + Sync + 'static,
    ) {
        let _ = self.port_factory.set(Box::new(factory));
    }

    pub fn find_device(&self, id: &str) -> Option<Arc<Device>> {
        self.devices.read().unwrap().get(id).cloned()
    }

    pub fn device_summaries(&self) -> Vec<ipc::DeviceSummary> {
        let devices = self.devices.read().unwrap();
        let extra = self.extra_ports.read().unwrap();
        devices
            .iter()
            .map(|(id, dev)| ipc::DeviceSummary {
                id: id.clone(),
                claimed: dev.raw().is_some(),
                extra_port: extra.contains(id),
            })
            .collect()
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
            if let Some(ref dev) = device {
                self.extra_ports.write().unwrap().insert(dev.id.clone());
            }
        }
        let Some(device) = device else {
            // Built-in device modules probe their matching device silently when disabled.
            if plugin.order.external {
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

    pub fn find_plugin(&self, name: &str) -> Option<Arc<Plugin>> {
        self.plugins.read().unwrap().iter().find(|p| p.name == name).cloned()
    }

    /// `None` if the name is taken. Uses default external priority in load order.
    pub fn add_plugin(&self, name: &str, file: &str) -> Option<Arc<Plugin>> {
        self.add_plugin_inner(name, file, None)
    }

    /// `None` if the name is taken. Assigns an explicit runtime priority independent of start order.
    pub fn add_plugin_ordered(
        &self,
        name: &str,
        file: &str,
        order: PluginOrder,
    ) -> Option<Arc<Plugin>> {
        self.add_plugin_inner(name, file, Some(order))
    }

    fn add_plugin_inner(
        &self,
        name: &str,
        file: &str,
        order: Option<PluginOrder>,
    ) -> Option<Arc<Plugin>> {
        let mut plugins = self.plugins.write().unwrap();
        if let Some(other) = plugins.iter().find(|p| p.alive() && p.name == name) {
            dprintf!("Plugins: {file}: {} is already called '{name}'\n", other.file);
            return None;
        }
        let id = plugins.len();
        let order = order.unwrap_or_else(|| PluginOrder::external(0, id));
        let plugin = Arc::new(Plugin::new(id, order, name, file));
        plugins.push(plugin.clone());
        Some(plugin)
    }

    pub fn remove_plugin(&self, plugin: &Plugin) {
        plugin.kill();
        self.interfaces.write().unwrap().retain(|i| i.owner.id != plugin.id);
        self.services.write().unwrap().retain(|_, i| i.owner.id != plugin.id);
    }

    pub fn has_plugin(&self, name: &str) -> bool {
        self.plugins.read().unwrap().iter().any(|p| p.alive() && p.name == name)
    }

    // ---- Global Services ----

    /// Registers a global service under `name` (e.g. `"nfc"`, `"io4"`, `"hinata.remote"`).
    /// Returns `None` if another alive plugin already provides `name`.
    pub fn provide_service(&self, plugin: &Arc<Plugin>, name: &str) -> Option<Arc<Interface>> {
        let mut services = self.services.write().unwrap();
        if let Some(existing) = services.get(name) {
            if existing.owner.alive() {
                dprintf!(
                    "Plugins: {} cannot provide service '{name}': already provided by {}\n",
                    plugin.file,
                    existing.owner.file
                );
                return None;
            }
        }
        let iface = Arc::new(Interface::new(plugin, name));
        services.insert(name.to_string(), iface.clone());
        Some(iface)
    }

    /// Looks up a global service by `name`, regardless of which plugin provided it.
    pub fn service(&self, name: &str) -> Option<Arc<Interface>> {
        let services = self.services.read().unwrap();
        services.get(name).filter(|i| i.owner.alive()).cloned()
    }

    /// Returns the name of the plugin currently providing global service `name`.
    pub fn service_provider(&self, name: &str) -> Option<String> {
        self.service(name).map(|i| i.owner.name.clone())
    }

    // ---- Legacy Owner-Scoped Interfaces ----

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
            // Fallback to global service if caller used import("builtin", name) for a migrated service
            if from == "builtin" {
                if let Some(svc) = self.service(name) {
                    return Some(svc);
                }
            }
            dprintf!("Plugins: {who} needs plugin '{from}', which is not running or was not listed in its `requires`\n");
            return None;
        };
        let interfaces = self.interfaces.read().unwrap();
        let found = interfaces.iter().find(|i| i.owner.id == owner.id && i.name == name);
        if let Some(iface) = found {
            return Some(iface.clone());
        }
        if from == "builtin" {
            if let Some(svc) = self.service(name) {
                return Some(svc);
            }
        }
        dprintf!("Plugins: {who}: '{from}' has no interface '{name}' (is the device disabled?)\n");
        None
    }

    /// Logs who handles what, so users can see why two plugins don't mix.
    pub fn log_handlers(&self) {
        for (name, svc) in self.services.read().unwrap().iter() {
            if !svc.owner.alive() {
                continue;
            }
            dprintf!("Plugins: svc.{name} -> {}\n", svc.owner.file);
            for (hook_name, hook) in svc.hooks() {
                let handlers = hook.handlers_info();
                if !handlers.is_empty() {
                    dprintf!("Plugins: hook.{name}.{hook_name} -> {}\n", handlers.join(" -> "));
                }
            }
        }
        for device in self.devices.read().unwrap().values() {
            let claimants = device.claimants();
            let Some(winner) = claimants.first() else {
                continue;
            };
            if !winner.order.external {
                continue;
            }
            dprintf!("Plugins: dev.{} -> {}\n", device.id, winner.file);
            for other in &claimants[1..] {
                if other.order.external {
                    dprintf!("Plugins: WARNING: {} also wants dev.{}, but {} has priority\n", other.file, device.id, winner.file);
                }
            }
            for other in device.kind.hooks_chain(DeviceHook::Command) {
                if other.order.external {
                    dprintf!("Plugins: WARNING: {} gets no commands of dev.{}, because {} replaced the device\n", other.file, device.id, winner.file);
                }
            }
        }
        for kind in self.kinds.read().unwrap().values() {
            let chain = kind.hooks_chain(DeviceHook::Command);
            let external = chain.iter().filter(|p| p.order.external).count();
            if external > 0 {
                let files: Vec<_> = chain.iter().map(|p| p.file.clone()).collect();
                dprintf!("Plugins: dev.{}.command -> {}\n", kind.name, files.join(" -> "));
            }
            if external > 1 {
                dprintf!("Plugins: WARNING: several plugins hook commands of '{}'. {} runs first and takes over if it returns Stop\n", kind.name, chain[0].file);
            }
            let replies = kind.hooks_chain(DeviceHook::Reply);
            if !replies.is_empty() {
                let files: Vec<_> = replies.iter().map(|p| p.file.clone()).collect();
                dprintf!("Plugins: dev.{}.reply -> {}\n", kind.name, files.join(" -> "));
            }
        }
    }
}

impl DeviceRef {
    /// Attaches a handler to a device hook (`DeviceHook::Command` or `DeviceHook::Reply`).
    /// Handlers run in descending `Plugin::priority_key` order (highest priority first).
    pub fn attach_hook(&self, which: DeviceHook, plugin: &Arc<Plugin>, handler: CommandFn) {
        let handler = match &self.device {
            // All units share the hook chain, so filter when bound to a single unit.
            Some(device) if device.id != self.kind.name => {
                let unit = device.unit;
                Arc::new(move |cmd: &mut Command| {
                    if cmd.unit == unit {
                        handler(cmd)
                    } else {
                        HookFlow::Continue
                    }
                })
            }
            _ => handler,
        };
        self.kind.attach_hook(which, plugin, handler);
    }

    /// Convenience: attaches a handler to the `command` hook.
    pub fn on_command(&self, plugin: &Arc<Plugin>, handler: CommandFn) {
        self.attach_hook(DeviceHook::Command, plugin, handler);
    }

    /// Convenience: attaches a post-execution handler to the `reply` hook.
    pub fn on_reply(&self, plugin: &Arc<Plugin>, handler: CommandFn) {
        self.attach_hook(DeviceHook::Reply, plugin, handler);
    }

    /// Broadcast channel (`device.<kind>.command`) emitting command/reply snapshots when subscribed.
    pub fn command_event(&self) -> Arc<Event> {
        self.kind.command_event()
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

    use super::*;

    struct DummyRaw;
    impl RawDevice for DummyRaw {}

    const NAMES: CommandNames = &[(1, "a"), (2, "b")];

    fn run(device: &Device, opcode: u32) -> Option<(Vec<u8>, u32)> {
        let mut cmd = Command::new(&[], 8);
        device.dispatch(opcode, &mut cmd).then_some((cmd.out, cmd.status))
    }

    #[test]
    fn device_command_hook_chain_runs_plugins_then_default_with_flow_control() {
        let bus = Bus::default();
        let x = bus.add_device("x", None, NAMES);
        let [base, a, b] = ["builtin", "a", "b"].map(|n| bus.add_plugin(n, n).unwrap());
        let dev = bus.device(&b, "x").unwrap();

        dev.on_command(
            &base,
            Arc::new(|cmd| match cmd.opcode {
                1 => {
                    cmd.out.push(1);
                    cmd.status = 1;
                    HookFlow::Stop
                }
                _ => HookFlow::Continue,
            }),
        );
        dev.on_command(
            &b,
            Arc::new(|cmd| match cmd.opcode {
                0x99 => {
                    cmd.out.push(99);
                    cmd.status = 9;
                    HookFlow::Stop
                }
                _ => HookFlow::Continue,
            }),
        );
        assert_eq!(run(&x, 1), Some((vec![1], 1)));
        assert_eq!(run(&x, 0x99), Some((vec![99], 9)));
        assert_eq!(run(&x, 2), None);

        // `a` returns Stop for everything (full takeover), even though `b` was loaded later
        // and runs first (returning Continue for opcode 1 and 2).
        dev.on_command(
            &a,
            Arc::new(|cmd| {
                match cmd.opcode {
                    1 => {
                        cmd.out.push(2);
                        cmd.status = 2;
                    }
                    _ => {
                        cmd.status = 0xFF;
                    }
                }
                HookFlow::Stop
            }),
        );
        assert_eq!(run(&x, 1), Some((vec![2], 2)));
        assert_eq!(run(&x, 2), Some((vec![], 0xFF)));

        bus.remove_plugin(&a);
        assert_eq!(run(&x, 1), Some((vec![1], 1)));
        assert_eq!(run(&x, 2), None);
        assert!(bus.device(&b, "y").is_none());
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

        dev.on_command(&a, Arc::new(|cmd| {
            cmd.out.push(1);
            HookFlow::Stop
        }));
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
        let rev_b = state.set(&b, &[2]);
        let rev_a = state.set(&a, &[1]);
        assert!(rev_b > 0 && rev_a > rev_b);
        assert_eq!(values(), [2, 1]);
        let entries: Vec<_> =
            state.entries().into_iter().map(|(src, rev, d)| (src, rev, d[0])).collect();
        assert_eq!(entries, [(b.id as u32, rev_b, 2), (a.id as u32, rev_a, 1)]);
        state.release(&b);
        assert_eq!(values(), [1]);
        bus.remove_plugin(&a);
        assert!(values().is_empty());
    }

    #[test]
    fn mapped_state_preserves_caller_priority() {
        let bus = Bus::default();
        let [_base, _game, raw_plug, high_plug] =
            ["builtin", "game", "raw", "high"].map(|n| bus.add_plugin(n, n).unwrap());
        let target = Arc::new(State::default());
        let mapped = State::mapped(target.clone(), Some(Arc::new(|d| Some(vec![d[0] + 10]))));

        target.set(&raw_plug, &[5]);
        mapped.set(&high_plug, &[7]);
        let entries: Vec<_> = target.entries().into_iter().map(|(src, _, d)| (src, d[0])).collect();
        assert_eq!(entries, [(high_plug.id as u32, 17), (raw_plug.id as u32, 5)]);

        mapped.release(&high_plug);
        let entries: Vec<_> = target.entries().into_iter().map(|(src, _, d)| (src, d[0])).collect();
        assert_eq!(entries, [(raw_plug.id as u32, 5)]);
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

    #[test]
    fn global_services_and_hooks_work_end_to_end() {
        let bus = Bus::default();
        let [shell, sw, hw, xform] =
            ["shell", "sw", "hw", "xform"].map(|n| bus.add_plugin(n, n).unwrap());

        let nfc = bus.provide_service(&shell, "nfc").unwrap();
        assert!(bus.provide_service(&hw, "nfc").is_none());
        assert_eq!(bus.service_provider("nfc").as_deref(), Some("shell"));

        let hook = Arc::new(Hook::default());
        assert!(hook.is_empty());
        assert!(nfc.add("detect", Member::Hook(hook.clone())));

        hook.attach(
            &sw,
            Arc::new(|buf| {
                let v = buf.as_slice()[0];
                if v == 99 {
                    HookFlow::Continue
                } else {
                    buf.set(&[b'S', v]);
                    HookFlow::Stop
                }
            }),
        );
        hook.attach(
            &hw,
            Arc::new(|buf| {
                let v = buf.as_slice()[0];
                if v == 1 || v == 99 {
                    HookFlow::Continue
                } else {
                    buf.set(&[b'H', v]);
                    HookFlow::Stop
                }
            }),
        );
        hook.attach(
            &xform,
            Arc::new(|buf| {
                let v = buf.as_slice()[0];
                buf.set(&[v + 1]);
                HookFlow::Continue
            }),
        );

        assert_eq!(
            hook.run(&[0]),
            (HookOutcome { stopped_by: Some(sw.id as u32), modified: true }, vec![b'S', 1])
        );
        assert_eq!(
            hook.run(&[5]),
            (HookOutcome { stopped_by: Some(hw.id as u32), modified: true }, vec![b'H', 6])
        );
        assert_eq!(
            hook.run(&[98]),
            (HookOutcome { stopped_by: None, modified: true }, vec![99])
        );
        assert_eq!(
            hook.call_provider(sw.id as u32, &[9]),
            (HookOutcome { stopped_by: Some(sw.id as u32), modified: true }, vec![b'S', 9])
        );

        let mut stack = [0u8; 8];
        stack[0] = 5;
        let mut len = 1;
        let outcome = hook.run_buf(&mut HookBuf::fixed(&mut stack, &mut len));
        assert_eq!(outcome, HookOutcome { stopped_by: Some(hw.id as u32), modified: true });
        assert_eq!(&stack[..len], &[b'H', 6]);
    }

    #[test]
    fn device_reply_hook_tweaks_reply_without_bypassing_handler_and_broadcasts_command() {
        let bus = Bus::default();
        let x = bus.add_device("x", None, NAMES);
        let [base, patcher, observer] =
            ["builtin", "patcher", "observer"].map(|n| bus.add_plugin(n, n).unwrap());
        let dev = bus.device(&patcher, "x").unwrap();

        let ran_base = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = ran_base.clone();
        dev.on_command(
            &base,
            Arc::new(move |cmd| {
                flag.store(true, std::sync::atomic::Ordering::Relaxed);
                cmd.out.extend_from_slice(&[1, 2]);
                HookFlow::Stop
            }),
        );
        dev.on_reply(
            &patcher,
            Arc::new(|cmd| {
                if cmd.opcode == 1 && cmd.out.len() == 2 {
                    cmd.out[1] = 99;
                }
                HookFlow::Continue
            }),
        );

        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = seen.clone();
        dev.command_event().subscribe(&observer, Arc::new(move |data| {
            log.lock().unwrap().push(data.to_vec());
        }));

        assert_eq!(run(&x, 1), Some((vec![1, 99], 0)));
        assert!(ran_base.load(std::sync::atomic::Ordering::Relaxed));
        observer.flush();
        let events = seen.lock().unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(&events[0][0..4], &1u32.to_le_bytes());
        assert_eq!(&events[0][15..], &[1, 99]);
    }

    #[test]
    fn open_event_tracks_sender_id() {
        let bus = Bus::default();
        let [a, b] = ["a", "b"].map(|n| bus.add_plugin(n, n).unwrap());
        let event = Event::default();
        assert!(!event.has_subscribers());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = seen.clone();
        event.subscribe_sourced(&a, Arc::new(move |sender, data| {
            log.lock().unwrap().push((sender, data.to_vec()));
        }));
        assert!(event.has_subscribers());
        event.publish_from(b.id as u32, b"hi");
        a.flush();
        assert_eq!(*seen.lock().unwrap(), vec![(b.id as u32, b"hi".to_vec())]);
    }

    #[test]
    fn runtime_priority_follows_plugin_order_not_startup_id() {
        let bus = Bus::default();
        let x = bus.add_device("x", None, NAMES);
        // External high-priority provider starts FIRST (smallest id), followed by lower-priority
        // external plugin, followed by a built-in plugin (largest id).
        let ext_high = bus.add_plugin_ordered("ext_high", "ext_high.dll", PluginOrder::external(10, 0)).unwrap();
        let ext_low = bus.add_plugin_ordered("ext_low", "ext_low.dll", PluginOrder::external(0, 1)).unwrap();
        let builtin_late = bus.add_plugin_ordered("maimai", "maimai", PluginOrder::builtin(1, 0)).unwrap();
        assert!(ext_high.id < ext_low.id && ext_low.id < builtin_late.id);

        // State ordering: ext_high > ext_low > builtin_late
        let state = State::default();
        state.set(&builtin_late, &[1]);
        state.set(&ext_low, &[2]);
        state.set(&ext_high, &[3]);
        let vals: Vec<u8> = state.values().iter().map(|v| v[0]).collect();
        assert_eq!(vals, [3, 2, 1]);

        // Hook ordering: ext_high > ext_low > builtin_late
        let hook = Hook::default();
        hook.attach(&builtin_late, Arc::new(|buf| { let mut v = buf.as_slice().to_vec(); v.push(1); buf.set(&v); HookFlow::Continue }));
        hook.attach(&ext_low, Arc::new(|buf| { let mut v = buf.as_slice().to_vec(); v.push(2); buf.set(&v); HookFlow::Continue }));
        hook.attach(&ext_high, Arc::new(|buf| { let mut v = buf.as_slice().to_vec(); v.push(3); buf.set(&v); HookFlow::Continue }));
        assert_eq!(hook.run(&[]).1, vec![3, 2, 1]);

        // Device command hook & claim ordering: ext_high wins over ext_low and builtin_late
        let dev = bus.device(&ext_high, "x").unwrap();
        dev.on_command(&builtin_late, Arc::new(|cmd| { cmd.out.push(1); HookFlow::Stop }));
        dev.on_command(&ext_low, Arc::new(|cmd| { cmd.out.push(2); HookFlow::Stop }));
        dev.on_command(&ext_high, Arc::new(|cmd| { cmd.out.push(3); HookFlow::Stop }));
        assert_eq!(run(&x, 1), Some((vec![3], 0)));

        assert!(dev.claim(&builtin_late, Arc::new(DummyRaw)));
        assert!(dev.claim(&ext_low, Arc::new(DummyRaw)));
        assert!(dev.claim(&ext_high, Arc::new(DummyRaw)));
        assert_eq!(x.claimants().iter().map(|p| p.id).collect::<Vec<_>>(), vec![ext_high.id, ext_low.id, builtin_late.id]);
    }
}
