//! Connects plugins with raw OS devices and with each other.
//!
//! Raw `Device`s represent OS transports (`Serial`, `Hid`, `Ioctl`, `Net`) that plugins can
//! `claim`. Declarative `State`, middleware `Hook`s, and async `Event`s live on global `Service`
//! (`Interface`) objects. Nothing in here knows what any of it means.

mod device;
mod interface;
pub mod ipc;
mod plugin;

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::time::{Duration, Instant};

use winhook::dprintf;

pub use device::{Claimed, Device, RawDevice, SnapshotSink, Transport};
pub use interface::{
    ChangeWatch, DataFn, Event, Hook, HookBuf, HookFlow, HookFn, HookOutcome, Interface, MapFn,
    Member, SourcedDataFn, State,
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
    /// How many are starting and stopping plugins right now
    changing: (Mutex<usize>, Condvar),
}

/// A plugin that has got nothing of what it has claimed for itself, as others take precedence.
pub struct Displaced {
    pub plugin: Arc<Plugin>,
    /// What it wanted, and who has it
    pub lost: Vec<(String, Arc<Plugin>)>,
}

/// While this exists, plugins are starting and stopping.
pub struct Changing<'a>(&'a Bus);

impl Drop for Changing<'_> {
    fn drop(&mut self) {
        *self.0.changing.0.lock().unwrap() -= 1;
        self.0.changing.1.notify_all();
    }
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

    /// Same, but the device disappears when `plugin` stops. A device that is there already is now
    /// reached like this, though a game that has been told otherwise goes on as it was told.
    pub fn register_device_of(
        &self,
        plugin: &Arc<Plugin>,
        id: &str,
        transport: Transport,
    ) -> Arc<Device> {
        let known = self.find_device(id);
        if let Some(device) = known.as_ref().filter(|d| d.transport() != transport) {
            device.set_transport(transport.clone());
            if self.too_late_for(device) {
                dprintf!("Devices: {id} changes for games that start from now on\n");
            }
        }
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
                transport: dev.transport(),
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
        announced.as_ref().is_some_and(|all| all.get(&device.id) != Some(&device.transport()))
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

    /// Plugins that have claimed devices or exclusive hooks and got none of them. They may as well
    /// stop.
    pub fn displaced(&self) -> Vec<Displaced> {
        let claims = self.claims();
        let same = |a: &Arc<Plugin>, b: &Arc<Plugin>| Arc::ptr_eq(a, b);
        let winners: Vec<_> =
            claims.iter().filter_map(|(_, owners)| owners.first().cloned()).collect();
        let mut displaced: Vec<Displaced> = Vec::new();
        for (what, owners) in &claims {
            for plugin in owners.iter().skip(1) {
                if winners.iter().any(|w| same(w, plugin)) {
                    continue;
                }
                let lost = (what.clone(), owners[0].clone());
                match displaced.iter_mut().find(|d| same(&d.plugin, plugin)) {
                    Some(known) => known.lost.push(lost),
                    None => displaced.push(Displaced { plugin: plugin.clone(), lost: vec![lost] }),
                }
            }
        }
        displaced
    }

    /// Whether `plugin` still has what it has kept from another, see [`Displaced::lost`].
    pub fn still_has(&self, plugin: &Arc<Plugin>, what: &str) -> bool {
        let claims = self.claims();
        let owner =
            claims.iter().find(|(name, _)| name == what).and_then(|(_, owners)| owners.first());
        owner.is_some_and(|owner| Arc::ptr_eq(owner, plugin))
    }

    /// Everything that belongs to one plugin alone, and who wants it, the one that has it first
    fn claims(&self) -> Vec<(String, Vec<Arc<Plugin>>)> {
        let mut claims = Vec::new();
        for (id, device) in self.devices.read().unwrap().iter() {
            claims.push((format!("device '{id}'"), device.claimants()));
        }
        for service in self.services.read().unwrap().values() {
            for (name, hook) in service.hooks() {
                if hook.is_exclusive() {
                    let what = format!("{name} of '{}'", service.name);
                    claims.push((what, hook.owners().into_iter().filter(|p| p.alive()).collect()));
                }
            }
        }
        claims
    }

    /// Tells others that plugins are starting and stopping, so it may be worthwhile to wait.
    pub fn changing(&self) -> Changing<'_> {
        *self.changing.0.lock().unwrap() += 1;
        Changing(self)
    }

    /// If plugins are starting or stopping, waits until that is done, and returns true. Returns
    /// false if there is nothing to wait for, if it takes too long, or if `plugin`, which is calling
    /// this, has to stop itself.
    pub fn wait_for_changes(&self, plugin: &Plugin, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let mut changing = self.changing.0.lock().unwrap();
        if *changing == 0 {
            return false;
        }
        while *changing > 0 {
            if Instant::now() > deadline || !plugin.alive() {
                return false;
            }
            changing = self.changing.1.wait_timeout(changing, Duration::from_millis(5)).unwrap().0;
        }
        true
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
            ours.watch().notify();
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

    /// What plugins say on the bus now: by service, every state with each value and the plugin
    /// that set it, the one that counts first, and who is on each hook, in the order they run.
    pub fn describe(&self) -> String {
        let mut out = String::new();
        for (name, svc) in self.services.read().unwrap().iter() {
            if !svc.owner.alive() {
                continue;
            }
            let mut lines = String::new();
            for (state, values) in svc.states() {
                for (plugin, data) in values.sources() {
                    let shown = shown(&data);
                    if let [line] = shown.as_slice() {
                        lines.push_str(&format!("  {state} = {line}  <- {plugin}\n"));
                        continue;
                    }
                    lines.push_str(&format!("  {state}  <- {plugin}\n"));
                    for line in shown {
                        lines.push_str(&format!("    {line}\n"));
                    }
                }
            }
            for (hook, handlers) in svc.hooks() {
                let handlers: Vec<String> = handlers
                    .owners()
                    .iter()
                    .filter(|p| p.alive())
                    .map(|p| p.name.clone())
                    .collect();
                if !handlers.is_empty() {
                    lines.push_str(&format!("  hook {hook}: {}\n", handlers.join(" -> ")));
                }
            }
            if !lines.is_empty() {
                out.push_str(&format!("[{name}]  ({})\n{lines}", svc.owner.name));
            }
        }
        out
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

/// A value as people read it: its lines if it is text, else its bytes.
fn shown(data: &[u8]) -> Vec<String> {
    match std::str::from_utf8(data) {
        Ok("") => vec!["\"\"".to_string()],
        Ok(text) if !text.chars().any(|c| c.is_control() && c != '\n' && c != '\t') => {
            text.lines().map(String::from).collect()
        }
        _ => vec![data.iter().map(|b| format!("{b:02x}")).collect::<Vec<_>>().join(" ")],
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

    /// Gives the device back to whoever else wants it.
    pub fn release(&self, plugin: &Arc<Plugin>) {
        self.device.unclaim(plugin);
    }

    /// Publishes or clears the byte snapshot for this claimed device.
    pub fn set_snapshot(&self, plugin: &Arc<Plugin>, data: Option<&[u8]>) {
        self.device.set_snapshot(plugin, data);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{mpsc, Mutex};

    use super::*;

    struct DummyRaw;
    impl RawDevice for DummyRaw {}

    #[test]
    fn only_those_who_lose_everything_are_displaced() {
        let bus = Bus::default();
        bus.add_device("x");
        let [low, high, other] = ["low", "high", "other"].map(|n| bus.add_plugin(n, n).unwrap());
        let svc = bus.provide_service(&other, "svc").unwrap();
        let port = Arc::new(Hook::exclusive());
        svc.add("port", Member::Hook(port.clone()));
        let displaced = || -> Vec<(String, Vec<String>)> {
            let what = |(what, by): (String, Arc<Plugin>)| format!("{what} {}", by.name);
            let all = bus.displaced().into_iter();
            all.map(|d| (d.plugin.name.clone(), d.lost.into_iter().map(what).collect())).collect()
        };

        bus.device(&low, "x").unwrap().claim(&low, Arc::new(DummyRaw));
        port.attach(
            &low,
            Arc::new(|buf| {
                buf.set(b"low");
                HookFlow::Continue
            }),
        );
        assert!(displaced().is_empty());
        assert_eq!(port.run(&[]).1, b"low");

        port.attach(
            &high,
            Arc::new(|buf| {
                buf.set(b"high");
                HookFlow::Continue
            }),
        );
        assert_eq!(port.run(&[]).1, b"high", "nobody else is asked");
        assert!(displaced().is_empty(), "it still has the device");
        bus.device(&high, "x").unwrap().claim(&high, Arc::new(DummyRaw));
        let lost = vec!["device 'x' high".to_string(), "port of 'svc' high".to_string()];
        assert_eq!(displaced(), [("low".to_string(), lost)]);

        assert!(bus.still_has(&high, "device 'x'") && !bus.still_has(&low, "device 'x'"));
        bus.device(&high, "x").unwrap().release(&high);
        assert!(displaced().is_empty() && bus.still_has(&low, "device 'x'"));

        bus.remove_plugin(&high);
        assert!(displaced().is_empty());
        assert_eq!(port.run(&[]).1, b"low");
    }

    #[test]
    fn waiting_for_changes() {
        let bus = Bus::default();
        let [a, b] = ["a", "b"].map(|n| bus.add_plugin(n, n).unwrap());
        let (short, long) = (Duration::from_millis(20), Duration::from_secs(10));
        assert!(!bus.wait_for_changes(&a, long));
        std::thread::scope(|s| {
            let changing = bus.changing();
            assert!(!bus.wait_for_changes(&a, short));
            bus.remove_plugin(&b);
            assert!(!bus.wait_for_changes(&b, long), "it has to stop");
            let waiting = s.spawn(|| bus.wait_for_changes(&a, long));
            std::thread::sleep(short);
            drop(changing);
            assert!(waiting.join().unwrap());
        });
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
    fn describe_says_who_said_what() {
        let bus = Bus::default();
        let [a, b] = ["a", "b"].map(|n| bus.add_plugin(n, n).unwrap());
        let svc = bus.provide_service(&a, "svc").unwrap();
        bus.provide_service(&a, "quiet").unwrap();
        let state = Arc::new(State::default());
        svc.add("lines", Member::State(state.clone()));
        svc.add("empty", Member::State(Arc::default()));
        state.set(&a, b"x\ny");
        state.set(&b, &[1]);
        assert_eq!(bus.describe(), "[svc]  (a)\n  lines = 01  <- b\n  lines  <- a\n    x\n    y\n");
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
        let mapped = State::mapped(
            target.clone(),
            Some((_game.clone(), Arc::new(|d| Some(vec![d[0] + 10])))),
        );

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
        assert_eq!(hook.run(&[98]), (HookOutcome { stopped_by: None, modified: true }, vec![99]));
        let mut data = vec![9];
        let outcome = hook.run_from(Some(sw.id as u32), &mut HookBuf::dynamic(&mut data));
        assert_eq!(outcome.stopped_by, Some(sw.id as u32), "it is asked before all others");
        assert_eq!(data, [b'S', 9]);

        let mut stack = [0u8; 8];
        stack[0] = 5;
        let mut len = 1;
        let outcome = hook.run_buf(&mut HookBuf::fixed(&mut stack, &mut len));
        assert_eq!(outcome, HookOutcome { stopped_by: Some(hw.id as u32), modified: true });
        assert_eq!(&stack[..len], &[b'H', 6]);
    }

    #[test]
    fn open_event_tracks_sender_id() {
        let bus = Bus::default();
        let [a, b] = ["a", "b"].map(|n| bus.add_plugin(n, n).unwrap());
        let event = Arc::new(Event::default());
        assert!(!event.has_subscribers());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = seen.clone();
        event.subscribe_sourced(
            &a,
            Arc::new(move |sender, data| {
                log.lock().unwrap().push((sender, data.to_vec()));
            }),
        );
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
        hook.attach(
            &a,
            Arc::new(move |_| {
                let _held = &held;
                entered.send(()).unwrap();
                std::thread::sleep(std::time::Duration::from_millis(30));
                HookFlow::Stop
            }),
        );
        let held = sentinel.clone();
        event.subscribe(&a, Arc::new(move |_| _ = &held));
        bus.register_device_of(&a, "dev", Transport::Net);
        bus.device(&a, "dev").unwrap().claim(&a, Arc::new(DummyRaw));
        bus.provide_service(&a, "own").unwrap();
        assert_eq!(bus.registrations().iter().filter(|(_, p)| p.name == "a").count(), 4);

        let order = Arc::new(Mutex::new(Vec::new()));
        for i in 0..2 {
            let order = order.clone();
            a.on_stop(move || {
                order.lock().unwrap().push(i);
                true
            });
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
        hook.attach(
            &a,
            Arc::new(move |_| {
                entered.send(()).unwrap();
                let _ = wait.lock().unwrap().recv();
                HookFlow::Continue
            }),
        );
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
        let x = bus.add_device("x");
        // External high-priority provider starts FIRST (smallest id), followed by lower-priority
        // external plugin, followed by a built-in plugin (largest id).
        let ext_high = bus
            .add_plugin_ordered("ext_high", "ext_high.dll", PluginOrder::external(10, 0))
            .unwrap();
        let ext_low =
            bus.add_plugin_ordered("ext_low", "ext_low.dll", PluginOrder::external(0, 1)).unwrap();
        let builtin_late =
            bus.add_plugin_ordered("mai2", "mai2", PluginOrder::builtin(1, 0)).unwrap();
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
        hook.attach(
            &builtin_late,
            Arc::new(|buf| {
                let mut v = buf.as_slice().to_vec();
                v.push(1);
                buf.set(&v);
                HookFlow::Continue
            }),
        );
        hook.attach(
            &ext_low,
            Arc::new(|buf| {
                let mut v = buf.as_slice().to_vec();
                v.push(2);
                buf.set(&v);
                HookFlow::Continue
            }),
        );
        hook.attach(
            &ext_high,
            Arc::new(|buf| {
                let mut v = buf.as_slice().to_vec();
                v.push(3);
                buf.set(&v);
                HookFlow::Continue
            }),
        );
        assert_eq!(hook.run(&[]).1, vec![3, 2, 1]);

        let dev = bus.device(&ext_high, "x").unwrap();
        assert!(dev.claim(&builtin_late, Arc::new(DummyRaw)));
        assert!(dev.claim(&ext_low, Arc::new(DummyRaw)));
        assert!(dev.claim(&ext_high, Arc::new(DummyRaw)));
        assert_eq!(
            x.claimants().iter().map(|p| p.id).collect::<Vec<_>>(),
            vec![ext_high.id, ext_low.id, builtin_late.id]
        );
    }

    #[test]
    fn hook_tracks_label_and_detaches_stuck_handler() {
        let bus = Bus::default();
        let base = bus.add_plugin("base", "base").unwrap();
        let good =
            bus.add_plugin_ordered("good", "good.dll", PluginOrder::external(0, 0)).unwrap();
        let bad = bus.add_plugin_ordered("bad", "bad.dll", PluginOrder::external(0, 1)).unwrap();

        let svc = bus.provide_service(&base, "svc").unwrap();
        let hook = Arc::new(Hook::default());
        assert!(svc.add("command", Member::Hook(hook.clone())));
        assert_eq!(hook.label(), "svc.command");

        hook.attach(
            &good,
            Arc::new(|buf| {
                buf.set(b"good");
                HookFlow::Stop
            }),
        );
        let (entered, in_hook) = mpsc::channel();
        let (release, wait) = mpsc::channel::<()>();
        let wait = Mutex::new(wait);
        hook.attach(
            &bad,
            Arc::new(move |_| {
                entered.send(()).unwrap();
                let _ = wait.lock().unwrap().recv();
                HookFlow::Continue
            }),
        );

        let running = hook.clone();
        let call = std::thread::spawn(move || running.run(&[]));
        in_hook.recv().unwrap();

        // Too fresh to blame while still within min_age.
        assert!(hook.detach_stuck(Duration::from_secs(10)).is_none());

        std::thread::sleep(Duration::from_millis(60));
        let (detached, elapsed) =
            hook.detach_stuck(Duration::from_millis(40)).expect("bad handler is stuck");
        assert!(Arc::ptr_eq(&detached, &bad));
        assert!(elapsed >= Duration::from_millis(40));
        assert!(hook.detach_stuck(Duration::from_millis(40)).is_none());

        let (outcome, data) = hook.run(&[]);
        assert_eq!(outcome.stopped_by, Some(good.id as u32));
        assert_eq!(data, b"good");

        drop(release);
        call.join().unwrap();
    }

    #[test]
    fn device_snapshot_only_active_claimant_and_clears_on_handover() {
        #[derive(Default)]
        struct SinkState {
            active: bool,
            snapshot: Option<Vec<u8>>,
        }
        #[derive(Default)]
        struct DummySink(Mutex<SinkState>);
        impl SnapshotSink for DummySink {
            fn set_active(&self, active: bool) {
                self.0.lock().unwrap().active = active;
            }
            fn set_snapshot(&self, data: Option<&[u8]>) {
                self.0.lock().unwrap().snapshot = data.map(<[u8]>::to_vec);
            }
        }

        let bus = Bus::default();
        let dev = bus.add_device("hid");
        let sink = Arc::new(DummySink::default());
        dev.attach_snapshot_sink(Arc::downgrade(&sink) as std::sync::Weak<dyn SnapshotSink>);
        assert!(!sink.0.lock().unwrap().active);
        assert_eq!(sink.0.lock().unwrap().snapshot, None);

        let low = bus.add_plugin_ordered("low", "low", PluginOrder::external(0, 0)).unwrap();
        let high = bus.add_plugin_ordered("high", "high", PluginOrder::external(0, 1)).unwrap();

        let low_ref = bus.device(&low, "hid").unwrap();
        // Before claim, publishing is ignored.
        low_ref.set_snapshot(&low, Some(b"too-early"));
        assert_eq!(dev.snapshot(), None);

        assert!(low_ref.claim(&low, Arc::new(DummyRaw)));
        assert!(sink.0.lock().unwrap().active);
        low_ref.set_snapshot(&low, Some(b"low"));
        assert_eq!(dev.snapshot().as_deref(), Some(&b"low"[..]));
        assert_eq!(sink.0.lock().unwrap().snapshot.as_deref(), Some(&b"low"[..]));

        // Handover to higher-priority plugin immediately clears old snapshot.
        let high_ref = bus.device(&high, "hid").unwrap();
        assert!(high_ref.claim(&high, Arc::new(DummyRaw)));
        assert_eq!(dev.snapshot(), None);
        assert!(sink.0.lock().unwrap().active);
        assert_eq!(sink.0.lock().unwrap().snapshot, None);

        // Stale claimant cannot overwrite the winner's snapshot.
        low_ref.set_snapshot(&low, Some(b"stale-low"));
        assert_eq!(dev.snapshot(), None);

        high_ref.set_snapshot(&high, Some(b"high"));
        assert_eq!(dev.snapshot().as_deref(), Some(&b"high"[..]));
        assert_eq!(sink.0.lock().unwrap().snapshot.as_deref(), Some(&b"high"[..]));

        // Removing winner clears snapshot and lets fallback claimant republish.
        bus.remove_plugin(&high);
        assert_eq!(dev.snapshot(), None);
        assert!(sink.0.lock().unwrap().active);
        assert_eq!(sink.0.lock().unwrap().snapshot, None);
        low_ref.set_snapshot(&low, Some(b"low-again"));
        assert_eq!(sink.0.lock().unwrap().snapshot.as_deref(), Some(&b"low-again"[..]));

        // Removing the last claimant deactivates the sink (`0 ms`).
        bus.remove_plugin(&low);
        assert_eq!(dev.snapshot(), None);
        assert!(!sink.0.lock().unwrap().active);
        assert_eq!(sink.0.lock().unwrap().snapshot, None);
    }
}
