//! Connects plugins with raw OS devices and with each other.
//!
//! Raw `Device`s represent OS transports (`Serial`, `Hid`, `Ioctl`, `Net`) that plugins can
//! `claim`. All structured command/reply pipelines (`CommandChannel`), declarative `State`,
//! middleware `Hook`s, and async `Event`s live on global `Service` (`Interface`) objects.

mod command;
mod device;
mod interface;
pub mod ipc;
mod plugin;

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, RwLock};

use winhook::dprintf;

pub use command::{Command, CommandChannel, CommandFn, CommandNames, DeviceHook};
pub use device::{Claimed, Device, RawDevice, Transport};
pub use interface::{
    DataFn, Event, Hook, HookBuf, HookFlow, HookFn, HookOutcome, Interface, MapFn, Member,
    SourcedDataFn, State,
};
pub use plugin::{Entered, Plugin, PluginOrder};

#[derive(Default)]
pub struct Bus {
    plugins: RwLock<Vec<Arc<Plugin>>>,
    next_plugin: AtomicUsize,
    services: Arc<RwLock<BTreeMap<String, Arc<Interface>>>>,
    devices: Arc<RwLock<BTreeMap<String, Arc<Device>>>>,
    /// What running games were told they have. They cannot get more devices later.
    announced: RwLock<Option<BTreeMap<String, Transport>>>,
}

/// Handle to a raw OS device on the bus.
#[derive(Clone)]
pub struct DeviceRef {
    device: Arc<Device>,
    late: bool,
}

impl Bus {
    // ---- Devices ----

    /// Registers a bus-only (`Transport::Virtual`) device.
    pub fn add_device(&self, id: &str) -> Arc<Device> {
        self.register_device(id, Transport::Virtual)
    }

    /// Registers a raw OS transport under logical `id` (e.g. `nfc`, `io4`, `led15070.0`, `com7`).
    pub fn register_device(&self, id: &str, transport: Transport) -> Arc<Device> {
        let mut devices = self.devices.write().unwrap();
        if let Some(existing) = devices.get(id) {
            return existing.clone();
        }
        let device = Arc::new(Device::new(id.to_string(), transport));
        devices.insert(id.to_string(), device.clone());
        device
    }

    /// Same, but the device disappears when `plugin` stops.
    pub fn register_device_of(
        &self,
        plugin: &Arc<Plugin>,
        id: &str,
        transport: Transport,
    ) -> Arc<Device> {
        let known = self.find_device(id);
        let device = self.register_device(id, transport);
        if known.is_none() {
            let (devices, ours) = (self.devices.clone(), device.clone());
            plugin.own(move || {
                devices.write().unwrap().retain(|_, device| !Arc::ptr_eq(device, &ours));
            });
        }
        device
    }

    pub fn find_device(&self, id: &str) -> Option<Arc<Device>> {
        self.devices.read().unwrap().get(id).cloned()
    }

    pub fn device_summaries(&self) -> Vec<ipc::DeviceSummary> {
        let devices = self.devices.read().unwrap();
        devices
            .iter()
            .filter(|(_, dev)| dev.is_active())
            .map(|(id, dev)| ipc::DeviceSummary {
                id: id.clone(),
                claimed: true,
                transport: dev.transport.clone(),
            })
            .collect()
    }

    fn announce(&self, devices: &[ipc::DeviceSummary]) {
        let devices = devices.iter().map(|d| (d.id.clone(), d.transport.clone())).collect();
        *self.announced.write().unwrap() = Some(devices);
    }

    /// Whether a game that is running already does not know this device, or not like this.
    fn too_late_for(&self, device: &Device) -> bool {
        let announced = self.announced.read().unwrap();
        announced.as_ref().is_some_and(|all| all.get(&device.id) != Some(&device.transport))
    }

    /// Looks up a registered raw device by ID (`nfc`, `io4`, `led15070.0`, `com7`, ...).
    pub fn device(&self, plugin: &Plugin, name: &str) -> Option<DeviceRef> {
        let Some(device) = self.devices.read().unwrap().get(name).cloned() else {
            if plugin.order.external {
                dprintf!(
                    "Plugins: {}: there is no device '{name}', or it is disabled\n",
                    plugin.file
                );
            }
            return None;
        };
        let late = self.too_late_for(&device);
        Some(DeviceRef { device, late })
    }

    // ---- Plugins ----

    pub fn find_plugin(&self, name: &str) -> Option<Arc<Plugin>> {
        self.plugins.read().unwrap().iter().find(|p| p.name == name).cloned()
    }

    pub fn add_plugin(&self, name: &str, file: &str) -> Option<Arc<Plugin>> {
        self.add_plugin_inner(name, file, None)
    }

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
        let id = self.next_plugin.fetch_add(1, Ordering::Relaxed);
        let order = order.unwrap_or_else(|| PluginOrder::external(0, id));
        let plugin = Arc::new(Plugin::new(id, order, name, file));
        plugins.push(plugin.clone());
        Some(plugin)
    }

    /// A part of `plugin` that can be stopped on its own. To others it is the same plugin.
    pub fn add_scope(&self, plugin: &Plugin) -> Arc<Plugin> {
        Arc::new(Plugin::new(plugin.id, plugin.order, &plugin.name, &plugin.file))
    }

    /// Stops the plugin, see [`Plugin::stop`].
    pub fn remove_plugin(&self, plugin: &Arc<Plugin>) -> bool {
        let clean = plugin.stop();
        self.plugins.write().unwrap().retain(|p| !Arc::ptr_eq(p, plugin));
        clean
    }

    /// Everything registered on the bus, and by which plugin. Meant for finding out what a plugin
    /// leaves behind.
    pub fn registrations(&self) -> Vec<(String, Arc<Plugin>)> {
        let mut all = Vec::new();
        for (name, service) in self.services.read().unwrap().iter() {
            all.push((format!("svc.{name}"), service.owner.clone()));
            all.extend(service.registrations());
        }
        for (id, device) in self.devices.read().unwrap().iter() {
            all.extend(device.claimants().into_iter().map(|p| (format!("dev.{id}"), p)));
        }
        all
    }

    pub fn has_plugin(&self, name: &str) -> bool {
        self.plugins.read().unwrap().iter().any(|p| p.alive() && p.name == name)
    }

    // ---- Global Services ----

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
        drop(services);
        let (services, ours) = (self.services.clone(), iface.clone());
        plugin.own(move || {
            services.write().unwrap().retain(|_, iface| !Arc::ptr_eq(iface, &ours));
        });
        Some(iface)
    }

    pub fn service(&self, name: &str) -> Option<Arc<Interface>> {
        let services = self.services.read().unwrap();
        services.get(name).filter(|i| i.owner.alive()).cloned()
    }

    pub fn service_provider(&self, name: &str) -> Option<String> {
        self.service(name).map(|i| i.owner.name.clone())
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
            for (ch_name, ch) in svc.command_channels() {
                let chain = ch.hooks_chain(DeviceHook::Command);
                if chain.iter().any(|p| p.order.external) {
                    let files: Vec<_> = chain.iter().map(|p| p.file.clone()).collect();
                    dprintf!("Plugins: cmd.{name}.{ch_name} -> {}\n", files.join(" -> "));
                }
                let replies = ch.hooks_chain(DeviceHook::Reply);
                if !replies.is_empty() {
                    let files: Vec<_> = replies.iter().map(|p| p.file.clone()).collect();
                    dprintf!("Plugins: reply.{name}.{ch_name} -> {}\n", files.join(" -> "));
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
                    dprintf!(
                        "Plugins: WARNING: {} also wants dev.{}, but {} has priority\n",
                        other.file,
                        device.id,
                        winner.file
                    );
                }
            }
        }
    }
}

impl DeviceRef {
    /// Claims this raw OS channel. The highest-priority claimant wins.
    pub fn claim(&self, plugin: &Arc<Plugin>, raw: Arc<dyn RawDevice>) -> bool {
        if self.late {
            dprintf!(
                "Plugins: '{}' is new or has changed, which takes effect once the game restarts\n",
                self.device.id
            );
        }
        self.device.claim(plugin, raw);
        true
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{mpsc, Mutex};

    use super::*;

    struct DummyRaw;
    impl RawDevice for DummyRaw {}

    fn run(ch: &CommandChannel, opcode: u32) -> Option<(Vec<u8>, u32)> {
        let mut cmd = Command::new(&[], 8);
        ch.dispatch(0, opcode, &mut cmd).then_some((cmd.out, cmd.status))
    }

    #[test]
    fn device_command_hook_chain_runs_plugins_then_default_with_flow_control() {
        let bus = Bus::default();
        let x = bus.add_device("x"); let ch = Arc::new(CommandChannel::new("x"));
        let [base, a, b] = ["builtin", "a", "b"].map(|n| bus.add_plugin(n, n).unwrap());
        let _ = &x;

        ch.attach_hook(DeviceHook::Command, &base,
            Arc::new(|cmd| match cmd.opcode {
                1 => {
                    cmd.out.push(1);
                    cmd.status = 1;
                    HookFlow::Stop
                }
                _ => HookFlow::Continue,
            }),
        );
        ch.attach_hook(DeviceHook::Command, &b,
            Arc::new(|cmd| match cmd.opcode {
                0x99 => {
                    cmd.out.push(99);
                    cmd.status = 9;
                    HookFlow::Stop
                }
                _ => HookFlow::Continue,
            }),
        );
        assert_eq!(run(&ch, 1), Some((vec![1], 1)));
        assert_eq!(run(&ch, 0x99), Some((vec![99], 9)));
        assert_eq!(run(&ch, 2), None);

        // `a` returns Stop for everything (full takeover), even though `b` was loaded later
        // and runs first (returning Continue for opcode 1 and 2).
        ch.attach_hook(DeviceHook::Command, &a,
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
        assert_eq!(run(&ch, 1), Some((vec![2], 2)));
        assert_eq!(run(&ch, 2), Some((vec![], 0xFF)));

        bus.remove_plugin(&a);
        assert_eq!(run(&ch, 1), Some((vec![1], 1)));
        assert_eq!(run(&ch, 2), None);
        assert!(bus.device(&b, "y").is_none());
    }

    #[test]
    fn the_last_claim_wins() {
        let bus = Bus::default();
        let (x0, x1) = (bus.add_device("x.0"), bus.add_device("x.1"));
        let [a, b] = ["a", "b"].map(|n| bus.add_plugin(n, n).unwrap());
        assert!(bus.device(&a, "x").is_none());
        let dev = bus.device(&a, "x.1").unwrap();
        assert!(dev.claim(&b, Arc::new(DummyRaw)));
        assert!(dev.claim(&a, Arc::new(DummyRaw)));
        assert_eq!(x1.claimants()[0].id, b.id);
        assert!(x0.raw().is_none());

        assert!(x1.is_active() && !x0.is_active());
    }

    #[test]
    fn services_are_unique_and_cleaned_up_on_remove() {
        let bus = Bus::default();
        let [a, b] = ["a", "b"].map(|n| bus.add_plugin(n, n).unwrap());
        assert!(bus.add_plugin("a", "other.dll").is_none());
        bus.provide_service(&a, "svc").unwrap();
        assert!(bus.provide_service(&b, "svc").is_none());
        assert!(bus.service("svc").is_some());
        assert!(bus.service("missing").is_none());
        assert_eq!(bus.service_provider("svc").as_deref(), Some("a"));
        bus.remove_plugin(&a);
        assert!(bus.service("svc").is_none());
        assert!(bus.provide_service(&b, "svc").is_some());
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
        let mapped = State::mapped(target.clone(), Some((_game.clone(), Arc::new(|d| Some(vec![d[0] + 10])))));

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
        let event = Arc::new(Event::default());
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
        let x = bus.add_device("x"); let ch = Arc::new(CommandChannel::new("x"));
        let [base, patcher, observer] =
            ["builtin", "patcher", "observer"].map(|n| bus.add_plugin(n, n).unwrap());
        let _ = &x;

        let ran_base = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = ran_base.clone();
        ch.attach_hook(DeviceHook::Command, &base,
            Arc::new(move |cmd| {
                flag.store(true, std::sync::atomic::Ordering::Relaxed);
                cmd.out.extend_from_slice(&[1, 2]);
                HookFlow::Stop
            }),
        );
        ch.attach_hook(DeviceHook::Reply, &patcher,
            Arc::new(|cmd| {
                if cmd.opcode == 1 && cmd.out.len() == 2 {
                    cmd.out[1] = 99;
                }
                HookFlow::Continue
            }),
        );

        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = seen.clone();
        ch.command_event().subscribe(&observer, Arc::new(move |data| {
            log.lock().unwrap().push(data.to_vec());
        }));

        assert_eq!(run(&ch, 1), Some((vec![1, 99], 0)));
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
        let event = Arc::new(Event::default());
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
    fn stopping_waits_for_calls_and_takes_everything_along() {
        let bus = Bus::default();
        let [base, a] = ["base", "a"].map(|n| bus.add_plugin(n, n).unwrap());
        let svc = bus.provide_service(&base, "svc").unwrap();
        let (hook, event) = (Arc::new(Hook::default()), Arc::new(Event::default()));
        svc.add("hook", Member::Hook(hook.clone()));
        svc.add("event", Member::Event(event.clone()));

        let (entered, in_hook) = mpsc::channel();
        let sentinel = Arc::new(());
        let held = sentinel.clone();
        hook.attach(&a, Arc::new(move |_| {
            let _held = &held;
            entered.send(()).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(30));
            HookFlow::Stop
        }));
        let held = sentinel.clone();
        event.subscribe(&a, Arc::new(move |_| _ = &held));
        bus.register_device_of(&a, "dev", Transport::Net);
        bus.device(&a, "dev").unwrap().claim(&a, Arc::new(DummyRaw));
        bus.provide_service(&a, "own").unwrap();
        assert_eq!(bus.registrations().iter().filter(|(_, p)| p.name == "a").count(), 4);

        let order = Arc::new(Mutex::new(Vec::new()));
        for i in 0..2 {
            let order = order.clone();
            a.on_stop(move || { order.lock().unwrap().push(i); true });
        }
        let running = hook.clone();
        let call = std::thread::spawn(move || running.run(&[]).0.stopped_by);
        in_hook.recv().unwrap();
        assert!(bus.remove_plugin(&a));
        // The call has got to its end, and later ones don't get anywhere.
        assert_eq!(call.join().unwrap(), Some(a.id as u32));
        assert_eq!(hook.run(&[]).0.stopped_by, None);
        assert_eq!(*order.lock().unwrap(), [1, 0]);
        assert!(bus.registrations().iter().all(|(_, p)| p.name == "base"));
        assert!(bus.find_device("dev").is_none());
        assert_eq!(Arc::strong_count(&sentinel), 1);

        // Too late for all of this.
        hook.attach(&a, Arc::new(|_| HookFlow::Stop));
        event.subscribe(&a, Arc::new(|_| {}));
        assert_eq!(State::default().set(&a, &[1]), 0);
        assert!(hook.is_empty() && !event.has_subscribers() && !a.on_stop(|| true));
        assert!(bus.add_plugin("a", "a").is_some());
    }

    #[test]
    fn hanging_plugins_are_given_up_on() {
        let bus = Bus::default();
        let a = bus.add_plugin("a", "a").unwrap();
        let hook = Arc::new(Hook::default());
        let (entered, in_hook) = mpsc::channel();
        let (release, wait) = mpsc::channel::<()>();
        let wait = Mutex::new(wait);
        hook.attach(&a, Arc::new(move |_| {
            entered.send(()).unwrap();
            let _ = wait.lock().unwrap().recv();
            HookFlow::Continue
        }));
        a.on_stop(|| panic!("the plugin is still using what this would free"));
        let running = hook.clone();
        let call = std::thread::spawn(move || running.run(&[]));
        in_hook.recv().unwrap();
        assert!(!bus.remove_plugin(&a));
        drop(release);
        call.join().unwrap();
    }

    #[test]
    fn runtime_priority_follows_plugin_order_not_startup_id() {
        let bus = Bus::default();
        let x = bus.add_device("x"); let ch = Arc::new(CommandChannel::new("x"));
        // External high-priority provider starts FIRST (smallest id), followed by lower-priority
        // external plugin, followed by a built-in plugin (largest id).
        let ext_high = bus.add_plugin_ordered("ext_high", "ext_high.dll", PluginOrder::external(10, 0)).unwrap();
        let ext_low = bus.add_plugin_ordered("ext_low", "ext_low.dll", PluginOrder::external(0, 1)).unwrap();
        let builtin_late = bus.add_plugin_ordered("mai2", "mai2", PluginOrder::builtin(1, 0)).unwrap();
        assert!(ext_high.id < ext_low.id && ext_low.id < builtin_late.id);

        // State ordering: ext_high > ext_low > builtin_late
        let state = State::default();
        state.set(&builtin_late, &[1]);
        state.set(&ext_low, &[2]);
        state.set(&ext_high, &[3]);
        let vals: Vec<u8> = state.values().iter().map(|v| v[0]).collect();
        assert_eq!(vals, [3, 2, 1]);

        // Hook ordering: ext_high > ext_low > builtin_late
        let hook = Arc::new(Hook::default());
        hook.attach(&builtin_late, Arc::new(|buf| { let mut v = buf.as_slice().to_vec(); v.push(1); buf.set(&v); HookFlow::Continue }));
        hook.attach(&ext_low, Arc::new(|buf| { let mut v = buf.as_slice().to_vec(); v.push(2); buf.set(&v); HookFlow::Continue }));
        hook.attach(&ext_high, Arc::new(|buf| { let mut v = buf.as_slice().to_vec(); v.push(3); buf.set(&v); HookFlow::Continue }));
        assert_eq!(hook.run(&[]).1, vec![3, 2, 1]);

        // Device command hook & claim ordering: ext_high wins over ext_low and builtin_late
        let dev = bus.device(&ext_high, "x").unwrap();
        ch.attach_hook(DeviceHook::Command, &builtin_late, Arc::new(|cmd| { cmd.out.push(1); HookFlow::Stop }));
        ch.attach_hook(DeviceHook::Command, &ext_low, Arc::new(|cmd| { cmd.out.push(2); HookFlow::Stop }));
        ch.attach_hook(DeviceHook::Command, &ext_high, Arc::new(|cmd| { cmd.out.push(3); HookFlow::Stop }));
        assert_eq!(run(&ch, 1), Some((vec![3], 0)));

        assert!(dev.claim(&builtin_late, Arc::new(DummyRaw)));
        assert!(dev.claim(&ext_low, Arc::new(DummyRaw)));
        assert!(dev.claim(&ext_high, Arc::new(DummyRaw)));
        assert_eq!(x.claimants().iter().map(|p| p.id).collect::<Vec<_>>(), vec![ext_high.id, ext_low.id, builtin_late.id]);
    }
}
