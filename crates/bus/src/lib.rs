//! Connects plugins with raw OS devices and with each other.
//!
//! Raw `Device`s represent OS transports (`Serial`, `Hid`, `Ioctl`) that plugins can
//! `claim`. Two primitives live on global `Service` (`Interface`) objects: multi-source `State`
//! (with core-executed merge modes and async subscriptions) and middleware `Hook`s. Nothing in here
//! knows what any of it means.

mod device;
mod ignore;
mod interface;
pub mod ipc;
mod mirror;
mod plugin;

use std::collections::{BTreeMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::time::{Duration, Instant};

use winhook::dprintf;

pub use device::{Claimed, Device, MirrorSink, RawDevice, Transport};
pub use ignore::Ignore;
pub use interface::{
    ChangeWatch, Connection, ConnectionInfo, Forward, Hook, HookBuf, HookFlow, HookFn, HookOutcome,
    Interface, ListenerInfo, Member, MemberInfo, MemberKind, MergeMode, RefTransform, ServiceInfo,
    State, StateSource, StateUpdate, StateUpdateFn, Subscription,
};
pub use mirror::{
    ChecksumKind, CopyPatch, EscapeMode, FramingMode, MalformedFrame, MirrorEvent, MirrorKind,
    MirrorQuery, MirrorSpec, ShmMirrorSpec, WireFraming, MAX_MIRROR_SLOTS, MIRROR_MAX_LEN,
};
pub use plugin::{Entered, HandleToken, Plugin, PluginOrder};

#[derive(Default)]
pub struct Bus {
    plugins: RwLock<Vec<Arc<Plugin>>>,
    next_plugin: AtomicUsize,
    services: Arc<RwLock<BTreeMap<String, Arc<Interface>>>>,
    devices: Arc<RwLock<BTreeMap<String, Arc<Device>>>>,
    connections: Arc<RwLock<Vec<Arc<Connection>>>>,
    next_connection: AtomicU64,
    topology: Arc<ChangeWatch>,
    /// Those that are told when the topology has changed, see [`Self::on_topology`].
    topology_heard: Arc<Mutex<Vec<TopologyHeard>>>,
    topology_told: AtomicBool,
    /// Changes whenever [`Self::displaced`] may say something else: a device is claimed or given
    /// back, or a hook that only one plugin can have gets or loses one.
    claims: Arc<ChangeWatch>,
    /// What running games were told they have. They cannot get more devices later.
    announced: RwLock<Option<BTreeMap<String, Transport>>>,
    /// How many are starting and stopping plugins right now
    changing: (Mutex<usize>, Condvar),
    /// The sources that states do not hear.
    ignores: Arc<ignore::Ignores>,
}

type TopologyHeard = (Arc<Plugin>, Arc<dyn Fn(u64) + Send + Sync>);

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
        let device = Arc::new(Device::new(id.to_string(), transport, self.claims.clone()));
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

    /// Changes whenever [`Self::displaced`] and [`Self::still_has`] may say something else, so
    /// nobody has to keep asking them.
    pub fn claims(&self) -> Arc<ChangeWatch> {
        self.claims.clone()
    }

    /// Plugins that have claimed devices or exclusive hooks and got none of them. They may as well
    /// stop.
    pub fn displaced(&self) -> Vec<Displaced> {
        let claims = self.all_claims();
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
        let claims = self.all_claims();
        let owner =
            claims.iter().find(|(name, _)| name == what).and_then(|(_, owners)| owners.first());
        owner.is_some_and(|owner| Arc::ptr_eq(owner, plugin))
    }

    /// Everything that belongs to one plugin alone, and who wants it, the one that has it first
    fn all_claims(&self) -> Vec<(String, Vec<Arc<Plugin>>)> {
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

    /// Whether plugins are starting or stopping right now.
    pub fn is_changing(&self) -> bool {
        *self.changing.0.lock().unwrap() > 0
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
        let iface = Arc::new(Interface::new(plugin, name, Some(self.topology.clone())));
        iface.tell_claims(self.claims.clone());
        // A rule may name a state that only comes now, and sources may be setting it already by
        // another name.
        let (ignores, all, conns) =
            (self.ignores.clone(), self.services.clone(), self.connections.clone());
        iface.on_state_added(move || ignores.apply(&all, &conns));
        services.insert(name.to_string(), iface.clone());
        drop(services);
        self.topology.notify();
        let (services, ours, topo) = (self.services.clone(), iface.clone(), self.topology.clone());
        plugin.own(move || {
            services.write().unwrap().retain(|_, iface| !Arc::ptr_eq(iface, &ours));
            ours.watch().notify();
            topo.notify();
        });
        Some(iface)
    }

    /// Takes back a service that `plugin` provides, while the plugin goes on: it is as if nobody
    /// had provided it. False if the plugin does not provide it.
    pub fn withdraw_service(&self, plugin: &Arc<Plugin>, name: &str) -> bool {
        let mut services = self.services.write().unwrap();
        let ours = services.get(name).is_some_and(|iface| Arc::ptr_eq(&iface.owner, plugin));
        let gone = ours.then(|| services.remove(name)).flatten();
        drop(services);
        if let Some(gone) = &gone {
            gone.watch().notify();
            self.topology.notify();
        }
        gone.is_some()
    }

    pub fn service(&self, name: &str) -> Option<Arc<Interface>> {
        let services = self.services.read().unwrap();
        services.get(name).filter(|i| i.owner.alive()).cloned()
    }

    pub fn service_provider(&self, name: &str) -> Option<String> {
        self.service(name).map(|i| i.owner.name.clone())
    }

    // ---- Connections & Topology Enumeration ----

    fn ensure_connection_cleanup(&self, plugin: &Arc<Plugin>) {
        if !plugin.conn_cleanup.swap(true, Ordering::AcqRel) {
            let connections = self.connections.clone();
            let owner = plugin.clone();
            plugin.own(move || {
                let matching: Vec<Arc<Connection>> = connections
                    .read()
                    .unwrap()
                    .iter()
                    .filter(|c| Arc::ptr_eq(&c.plugin, &owner))
                    .cloned()
                    .collect();
                for conn in matching {
                    conn.close();
                }
            });
        }
    }

    /// Opens a writer connection on `interface`'s state `name`. Every call creates a distinct
    /// connection whose row and registration vanish when closed/dropped or when `plugin` stops.
    pub fn connect_state(
        &self,
        plugin: &Arc<Plugin>,
        interface: &Interface,
        name: &str,
        label: &str,
    ) -> Option<(Arc<State>, Arc<Connection>)> {
        let Some(Member::State(state)) = interface.member(name) else {
            return None;
        };
        if !plugin.alive() {
            return None;
        }
        self.ensure_connection_cleanup(plugin);
        let id = self.next_connection.fetch_add(1, Ordering::Relaxed) + 1;
        let conn = Arc::new(Connection::new(
            id,
            plugin.clone(),
            interface.name.clone(),
            name.to_string(),
            label.to_string(),
            state.root(),
            Arc::downgrade(&self.connections),
            Arc::downgrade(&self.topology),
        ));
        if !self.ignores.add(&conn, &self.services, &self.connections, || plugin.alive()) {
            return None;
        }
        self.topology.notify();
        Some((state, conn))
    }

    /// The sources that states do not hear from now on, in place of those before: see [`Ignore`].
    pub fn set_ignored(&self, rules: Vec<Ignore>) {
        self.ignores.set(rules, &self.services, &self.connections);
        self.topology.notify();
    }

    pub fn ignored(&self) -> Vec<Ignore> {
        self.ignores.rules()
    }

    pub fn topology_seq(&self) -> u64 {
        self.topology.seq()
    }

    /// Runs `f` on the queue of `plugin` whenever the topology has changed, with its sequence:
    /// services, members, references, connections and listeners. Several changes at once may be
    /// told as one. It ends when the plugin stops.
    pub fn on_topology(&self, plugin: &Arc<Plugin>, f: impl Fn(u64) + Send + Sync + 'static) {
        self.topology_heard.lock().unwrap().push((plugin.clone(), Arc::new(f)));
        if self.topology_told.swap(true, Ordering::AcqRel) {
            return;
        }
        // One thread tells them all. It goes when the bus is gone, the next time it wakes.
        let (watch, heard) = (self.topology.clone(), Arc::downgrade(&self.topology_heard));
        // As it is now: a change until the thread runs is told as well.
        let mut seen = watch.seq();
        let teller = std::thread::Builder::new().name("srs-topology".into());
        let _ = teller.spawn(move || loop {
            let now = watch.wait_changed(seen, Duration::from_secs(3600));
            let Some(heard) = heard.upgrade() else { return };
            if std::mem::replace(&mut seen, now) == now {
                continue;
            }
            let mut heard = heard.lock().unwrap();
            heard.retain(|(plugin, _)| plugin.alive());
            for (plugin, f) in heard.iter() {
                let (entered, f) = (plugin.clone(), f.clone());
                plugin.post(move || {
                    if let Some(_inside) = entered.enter() {
                        f(now);
                    }
                });
            }
        });
    }

    /// Lists all live services on the bus.
    pub fn services(&self) -> Vec<ServiceInfo> {
        self.services
            .read()
            .unwrap()
            .iter()
            .filter(|(_, iface)| iface.owner.alive())
            .map(|(name, iface)| ServiceInfo {
                name: name.clone(),
                provider_id: iface.owner.id as u32,
                provider_name: iface.owner.name.clone(),
            })
            .collect()
    }

    /// Lists members of `service`, or across all live services when `service` is `None`.
    pub fn members(&self, service: Option<&str>) -> Vec<MemberInfo> {
        let services = self.services.read().unwrap();
        match service {
            Some(name) => services
                .get(name)
                .filter(|iface| iface.owner.alive())
                .map(|iface| iface.members())
                .unwrap_or_default(),
            None => services
                .values()
                .filter(|iface| iface.owner.alive())
                .flat_map(|iface| iface.members())
                .collect(),
        }
    }

    /// Lists all active writer connections on the bus.
    pub fn connections(&self) -> Vec<ConnectionInfo> {
        self.connections.read().unwrap().iter().filter(|c| c.is_alive()).map(|c| c.info()).collect()
    }

    /// Lists who hears what on the bus: the subscribers of states and the handlers of hooks. With
    /// [`Self::connections`], which are those that set states, that is all a plugin can have to do
    /// with a member.
    pub fn listeners(&self) -> Vec<ListenerInfo> {
        let services = self.services.read().unwrap();
        services.values().filter(|s| s.owner.alive()).flat_map(|s| s.listeners()).collect()
    }

    /// What plugins say on the bus now: by service, every state value, ref, active connection,
    /// and hook handler.
    pub fn describe(&self) -> String {
        let services: Vec<(String, Arc<Interface>)> = self
            .services
            .read()
            .unwrap()
            .iter()
            .filter(|(_, svc)| svc.owner.alive())
            .map(|(n, s)| (n.clone(), s.clone()))
            .collect();
        let connections = self.connections();
        let mut out = String::new();
        for (name, svc) in services {
            let mut lines = String::new();
            let mut printed_conns = HashSet::new();
            for (state_name, state) in svc.states() {
                if let Some((target_svc, target_member)) = state.ref_target() {
                    let xform = match state.transform() {
                        Some(RefTransform::BitRemap { .. }) => " (bit-remap)",
                        Some(RefTransform::IntConvert { .. }) => " (int-convert)",
                        _ => "",
                    };
                    lines.push_str(&format!(
                        "  {state_name} -> {target_svc}.{target_member}{xform}\n"
                    ));
                    continue;
                }
                for (conn, data) in state.describe_rows() {
                    printed_conns.insert(conn.id);
                    let (plugin, label) = (conn.plugin_name, conn.label);
                    let who = if label.is_empty() { plugin } else { format!("{plugin} [{label}]") };
                    let who = if conn.ignored { format!("{who}  (ignored)") } else { who };
                    let shown = shown(&data);
                    if let [line] = shown.as_slice() {
                        lines.push_str(&format!("  {state_name} = {line}  <- {who}\n"));
                        continue;
                    }
                    lines.push_str(&format!("  {state_name}  <- {who}\n"));
                    for line in shown {
                        lines.push_str(&format!("    {line}\n"));
                    }
                }
            }
            for conn in connections.iter().filter(|c| c.via_service == name) {
                if printed_conns.contains(&conn.id) {
                    continue;
                }
                let who = if conn.label.is_empty() {
                    conn.plugin_name.clone()
                } else {
                    format!("{} [{}]", conn.plugin_name, conn.label)
                };
                let ignored = if conn.ignored { "  (ignored)" } else { "" };
                lines.push_str(&format!("  conn {} <- {who}{ignored}\n", conn.via_member));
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

    /// Binds or clears a keyed mirror slot backed by a bus [`State`] on this claimed device.
    pub fn set_mirror(
        &self,
        plugin: &Arc<Plugin>,
        name: &str,
        spec: &MirrorSpec,
        state: Option<&Arc<State>>,
    ) -> Result<(), String> {
        self.device.set_mirror(plugin, name, spec, state)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{mpsc, Mutex};

    use super::*;

    struct DummyRaw;
    impl RawDevice for DummyRaw {}

    /// A connection may close while another thread is setting: what that thread says must not stay.
    #[test]
    fn nothing_stays_of_a_connection_that_closes_while_it_is_set() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let bus = Bus::default();
        let plugin = bus.add_plugin("p", "p").unwrap();
        let iface = bus.provide_service(&plugin, "svc").unwrap();
        let state = Arc::new(State::default());
        iface.add("x", Member::State(state.clone()));
        let next: Mutex<Option<Arc<Connection>>> = Mutex::default();
        let (round, done) = (AtomicUsize::new(0), AtomicUsize::new(0));
        const ROUNDS: usize = 100_000;
        std::thread::scope(|scope| {
            scope.spawn(|| {
                for n in 1..=ROUNDS {
                    while round.load(Ordering::Acquire) < n {
                        std::hint::spin_loop();
                    }
                    let conn = next.lock().unwrap().clone().unwrap();
                    state.set_with(&conn, &[1]);
                    done.store(n, Ordering::Release);
                }
            });
            let mut left = 0;
            for n in 1..=ROUNDS {
                let (_, conn) = bus.connect_state(&plugin, &iface, "x", "").unwrap();
                *next.lock().unwrap() = Some(conn.clone());
                round.store(n, Ordering::Release);
                for _ in 0..n % 64 {
                    std::hint::spin_loop();
                }
                conn.close();
                while done.load(Ordering::Acquire) < n {
                    std::hint::spin_loop();
                }
                left += usize::from(state.value_bytes().is_some());
                state.remove_connection(conn.id);
            }
            assert_eq!(left, 0, "of {ROUNDS}");
        });
    }

    /// Whoever starts and stops plugins for it waits for this, and asks nothing meanwhile.
    #[test]
    fn it_is_told_when_who_has_what_alone_may_have_changed() {
        let bus = Bus::default();
        bus.add_device("x");
        let [a, other] = ["a", "other"].map(|n| bus.add_plugin(n, n).unwrap());
        let svc = bus.provide_service(&other, "svc").unwrap();
        let (port, open) = (Arc::new(Hook::exclusive()), Arc::new(Hook::default()));
        svc.add("port", Member::Hook(port.clone()));
        svc.add("open", Member::Hook(open.clone()));
        let claims = bus.claims();
        let mut seen = claims.seq();
        let mut told = || {
            let now = claims.seq();
            let changed = now != seen;
            seen = now;
            changed
        };

        let dev = bus.device(&a, "x").unwrap();
        dev.claim(&a, Arc::new(DummyRaw));
        assert!(told(), "a device is claimed");
        dev.release(&a);
        assert!(told(), "a device is given back");
        port.attach(&a, Arc::new(|_| HookFlow::Continue));
        assert!(told(), "a hook for one plugin alone gets one");
        // Any number of plugins can have this one, so nobody loses it.
        open.attach(&a, Arc::new(|_| HookFlow::Continue));
        assert!(!told());
        bus.remove_plugin(&a);
        assert!(told(), "what a plugin had is free when it stops");
        // Nobody waits for longer than it takes.
        let waiting =
            std::thread::spawn(move || claims.wait_changed(seen, Duration::from_secs(10)));
        std::thread::sleep(Duration::from_millis(20));
        bus.device(&other, "x").unwrap().claim(&other, Arc::new(DummyRaw));
        assert_ne!(waiting.join().unwrap(), seen);
    }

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
            // Long enough for the thread to be waiting on any machine: if the change were over
            // before it looks, there would be nothing to wait for.
            std::thread::sleep(Duration::from_millis(500));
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
        let (sa, ca) = bus.connect_state(&a, &svc, "lines", "").unwrap();
        let (sb, cb) = bus.connect_state(&b, &svc, "lines", "").unwrap();
        sa.set_with(&ca, b"x\ny");
        sb.set_with(&cb, &[1]);
        assert_eq!(bus.describe(), "[svc]  (a)\n  lines = 01  <- b\n  lines  <- a\n    x\n    y\n");
    }

    #[test]
    fn states_do_not_hear_the_sources_they_are_told_to_ignore() {
        let bus = Bus::default();
        let [owner, keys, dll, sub] =
            ["owner", "keys", "dll", "sub"].map(|n| bus.add_plugin(n, n).unwrap());
        let svc = bus.provide_service(&owner, "io.board").unwrap();
        let state = Arc::new(State::new(MergeMode::Or));
        svc.add("test", Member::State(state.clone()));
        let (_, by_keys) = bus.connect_state(&keys, &svc, "test", "F1").unwrap();
        let (_, by_dll) = bus.connect_state(&dll, &svc, "test", "io").unwrap();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = seen.clone();
        let _sub = state
            .subscribe(
                &sub,
                false,
                Arc::new(move |u| {
                    let who = u.plugin_name.to_str().unwrap().to_string();
                    log.lock().unwrap().push((who, u.data.map(<[u8]>::to_vec), u.changed));
                }),
            )
            .unwrap();
        let sources = || {
            let mut names = Vec::new();
            state.for_each_source(|s| names.push(s.plugin_name.to_str().unwrap().to_string()));
            names
        };
        let rule = |state: &str, plugin: &str, label: Option<&str>| Ignore {
            state: state.into(),
            plugin: plugin.into(),
            label: label.map(String::from),
        };

        // What is set already is as if released, and what it sets from then on does not count.
        state.set_with(&by_dll, &[1]);
        assert_eq!(state.value_bytes(), Some(vec![1]));
        bus.set_ignored(vec![rule("io.board.test", "dll", None)]);
        assert_eq!(state.value_bytes(), None);
        state.set_with(&by_dll, &[0]);
        state.set_with(&by_dll, &[1]);
        assert_eq!(state.value_bytes(), None);
        assert_eq!(sources(), Vec::<String>::new());
        assert!(bus.describe().contains("test = 01  <- dll [io]  (ignored)"), "{}", bus.describe());
        // Others are heard as ever.
        state.set_with(&by_keys, &[0]);
        assert_eq!(state.value_bytes(), Some(vec![0]));
        assert_eq!(sources(), ["keys"]);

        // A rule for another label is not for this connection, and without the rule it is heard
        // again with what it has set.
        bus.set_ignored(vec![rule("io.board.test", "dll", Some("other"))]);
        assert_eq!(state.value_bytes(), Some(vec![1]));
        bus.set_ignored(vec![rule("io.board.test", "dll", Some("io"))]);
        assert_eq!(state.value_bytes(), Some(vec![0]));

        // A connection made later, and one by a reference that only comes later.
        by_dll.close();
        let (_, again) = bus.connect_state(&dll, &svc, "test", "io").unwrap();
        state.set_with(&again, &[1]);
        assert_eq!(state.value_bytes(), Some(vec![0]));
        bus.set_ignored(vec![rule("game.test", "dll", None)]);
        assert_eq!(state.value_bytes(), Some(vec![1]));
        let game = bus.provide_service(&owner, "game").unwrap();
        let named = Arc::new(State::reference(state.clone(), RefTransform::Identity));
        game.add("test", Member::State(named));
        assert_eq!(state.value_bytes(), Some(vec![0]));
        again.close();
        bus.set_ignored(Vec::new());

        sub.flush();
        let dll_said: Vec<_> =
            seen.lock().unwrap().iter().filter(|u| u.0 == "dll").cloned().collect();
        assert_eq!(
            dll_said,
            [
                ("dll".to_string(), Some(vec![1]), true),
                // Ignored.
                ("dll".to_string(), None, true),
                // The rule is for another label, then for this one.
                ("dll".to_string(), Some(vec![1]), true),
                ("dll".to_string(), None, true),
                // The new connection, heard until the reference comes.
                ("dll".to_string(), Some(vec![1]), true),
                ("dll".to_string(), None, true),
            ]
        );
    }

    #[test]
    fn state_merge_modes_compute_value_synchronously() {
        let bus = Bus::default();
        let [low, high] = ["low", "high"].map(|n| {
            bus.add_plugin_ordered(n, n, PluginOrder::external(if n == "high" { 10 } else { 0 }, 0))
                .unwrap()
        });
        let svc = bus.provide_service(&low, "svc").unwrap();

        // 1. Highest (default)
        let st_hi = Arc::new(State::new(MergeMode::Highest));
        svc.add("hi", Member::State(st_hi.clone()));
        let (_, c_lo) = bus.connect_state(&low, &svc, "hi", "").unwrap();
        let (_, c_hi) = bus.connect_state(&high, &svc, "hi", "").unwrap();
        assert_eq!(st_hi.value_bytes(), None);
        st_hi.set_with(&c_lo, &[1]);
        assert_eq!(st_hi.value_bytes(), Some(vec![1]));
        st_hi.set_with(&c_hi, &[2]);
        assert_eq!(st_hi.value_bytes(), Some(vec![2]));
        c_hi.close();
        assert_eq!(st_hi.value_bytes(), Some(vec![1]));
        c_lo.close();
        assert_eq!(st_hi.value_bytes(), None);

        // 2. Or
        let st_or = Arc::new(State::new(MergeMode::Or));
        svc.add("or", Member::State(st_or.clone()));
        let (_, c1) = bus.connect_state(&low, &svc, "or", "a").unwrap();
        let (_, c2) = bus.connect_state(&high, &svc, "or", "b").unwrap();
        st_or.set_with(&c1, &[0x01, 0x10]);
        st_or.set_with(&c2, &[0x04, 0x20]);
        assert_eq!(st_or.value_bytes(), Some(vec![0x05, 0x30]));
        st_or.remove_connection(c1.id);
        assert_eq!(st_or.value_bytes(), Some(vec![0x04, 0x20]));

        // 3. Max
        let st_max = Arc::new(State::new(MergeMode::Max));
        svc.add("max", Member::State(st_max.clone()));
        let (_, c1) = bus.connect_state(&low, &svc, "max", "a").unwrap();
        let (_, c2) = bus.connect_state(&high, &svc, "max", "b").unwrap();
        st_max.set_with(&c1, &[10, 200]);
        st_max.set_with(&c2, &[50, 100]);
        assert_eq!(st_max.value_bytes(), Some(vec![50, 200]));

        // 4. Latest (by changed_rev, so repeating identical bytes does not steal Latest)
        let st_lat = Arc::new(State::new(MergeMode::Latest));
        svc.add("lat", Member::State(st_lat.clone()));
        let (_, c_lo) = bus.connect_state(&low, &svc, "lat", "lo").unwrap();
        let (_, c_hi) = bus.connect_state(&high, &svc, "lat", "hi").unwrap();
        st_lat.set_with(&c_lo, &[1]);
        st_lat.set_with(&c_hi, &[9]);
        assert_eq!(st_lat.value_bytes(), Some(vec![9]));
        st_lat.set_with(&c_lo, &[2]);
        assert_eq!(st_lat.value_bytes(), Some(vec![2]));
        // High repeats `[9]` unchanged: changed_rev stays old, so `low`'s `[2]` remains Latest.
        st_lat.set_with(&c_hi, &[9]);
        st_lat.set_with(&c_hi, &[9]);
        assert_eq!(st_lat.value_bytes(), Some(vec![2]));
        st_lat.set_with(&c_hi, &[8]);
        assert_eq!(st_lat.value_bytes(), Some(vec![8]));
        st_lat.remove_connection(c_hi.id);
        assert_eq!(st_lat.value_bytes(), Some(vec![2]));

        // 5. Keyed
        let st_key = Arc::new(State::new(MergeMode::Keyed));
        svc.add("key", Member::State(st_key.clone()));
        let (_, c_lo) = bus.connect_state(&low, &svc, "key", "").unwrap();
        let (_, c_hi) = bus.connect_state(&high, &svc, "key", "").unwrap();
        st_key.set_with(&c_lo, b"a = 1\nb = 2\n");
        st_key.set_with(&c_hi, b"b = 99\nc = 3\n");
        assert_eq!(st_key.value_bytes(), Some(b"a = 1\nb = 99\nc = 3".to_vec()));
        c_hi.close();
        assert_eq!(st_key.value_bytes(), Some(b"a = 1\nb = 2".to_vec()));
    }

    #[test]
    fn subscriptions_end_when_dropped_and_leave_nothing_behind() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let bus = Bus::default();
        let [owner, writer, watcher] =
            ["owner", "writer", "watcher"].map(|n| bus.add_plugin(n, n).unwrap());
        let svc = bus.provide_service(&owner, "svc").unwrap();
        let state = Arc::new(State::new(MergeMode::Latest));
        svc.add("slot", Member::State(state.clone()));
        let (_, conn) = bus.connect_state(&writer, &svc, "slot", "").unwrap();
        let baseline = watcher.owned_handle_count();
        let seen = Arc::new(AtomicUsize::new(0));
        for round in 0..200u8 {
            let count = seen.clone();
            let sub = state
                .subscribe(
                    &watcher,
                    false,
                    Arc::new(move |_| _ = count.fetch_add(1, Ordering::Relaxed)),
                )
                .unwrap();
            assert!(state.has_subscribers());
            state.set_with(&conn, &[round]);
            watcher.flush();
            drop(sub);
            assert!(!state.has_subscribers());
        }
        assert_eq!(seen.load(Ordering::Relaxed), 200);
        assert_eq!(watcher.owned_handle_count(), baseline);

        // What is still queued when it ends is not delivered, and callback is dropped at once.
        let count = seen.clone();
        let sentinel = Arc::new(());
        let held = sentinel.clone();
        let sub = state
            .subscribe(
                &watcher,
                false,
                Arc::new(move |_| {
                    let _ = &held;
                    count.fetch_add(1, Ordering::Relaxed);
                }),
            )
            .unwrap();
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        watcher.post(move || _ = rx.recv()); // hold the queue
        state.set_with(&conn, &[1]);
        drop(sub);
        assert_eq!(Arc::strong_count(&sentinel), 1, "callback dropped immediately despite queue");
        tx.send(()).unwrap();
        watcher.flush();
        assert_eq!(seen.load(Ordering::Relaxed), 200);

        // Ending it waits for a callback running on another thread, so its data may go.
        let busy = Arc::new(AtomicUsize::new(0));
        let inside = busy.clone();
        let sub = state
            .subscribe(
                &watcher,
                false,
                Arc::new(move |_| {
                    inside.store(1, Ordering::SeqCst);
                    std::thread::sleep(std::time::Duration::from_millis(100));
                    inside.store(2, Ordering::SeqCst);
                }),
            )
            .unwrap();
        state.set_with(&conn, &[2]);
        while busy.load(Ordering::SeqCst) == 0 {
            std::thread::yield_now();
        }
        drop(sub);
        assert_eq!(busy.load(Ordering::SeqCst), 2);

        // Dropping from inside the callback itself does not deadlock and drops data only on return.
        let inner_sentinel = Arc::new(());
        let inner_held = inner_sentinel.clone();
        let slot: Arc<Mutex<Option<Subscription>>> = Arc::new(Mutex::new(None));
        let slot_cb = slot.clone();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let sub = state
            .subscribe(
                &watcher,
                false,
                Arc::new(move |_| {
                    let sub = slot_cb.lock().unwrap().take();
                    drop(sub);
                    let alive_inside = Arc::strong_count(&inner_held) > 1;
                    let _ = done_tx.send(alive_inside);
                }),
            )
            .unwrap();
        *slot.lock().unwrap() = Some(sub);
        state.set_with(&conn, &[3]);
        assert!(done_rx.recv().unwrap(), "data must stay alive until callback returns");
        watcher.flush();
        assert_eq!(Arc::strong_count(&inner_sentinel), 1);
    }

    #[test]
    fn two_connections_of_one_plugin_do_not_clobber_each_other() {
        let bus = Bus::default();
        let [owner, writer] = ["owner", "writer"].map(|n| bus.add_plugin(n, n).unwrap());
        let svc = bus.provide_service(&owner, "svc").unwrap();
        let state = Arc::new(State::default());
        svc.add("slot", Member::State(state.clone()));

        let (_, c1) = bus.connect_state(&writer, &svc, "slot", "W").unwrap();
        let (_, c2) = bus.connect_state(&writer, &svc, "slot", "Up").unwrap();
        state.set_with(&c1, &[1]);
        state.set_with(&c2, &[2]);

        let mut rows = Vec::new();
        state.for_each_source(|src| {
            rows.push((
                src.plugin_id,
                src.conn_id,
                src.label.to_str().unwrap().to_string(),
                src.data[0],
            ));
        });
        assert_eq!(
            rows,
            [
                (writer.id as u32, c2.id, "Up".to_string(), 2),
                (writer.id as u32, c1.id, "W".to_string(), 1),
            ]
        );
        assert_eq!(bus.connections().len(), 2);

        // Closing one connection removes only its row and connection.
        c2.close();
        assert_eq!(state.value_bytes(), Some(vec![1]));
        assert_eq!(bus.connections().len(), 1);
        assert_eq!(bus.connections()[0].label, "W");

        c1.close();
        assert_eq!(state.value_bytes(), None);
        assert!(bus.connections().is_empty());
    }

    #[test]
    fn ref_transforms_encode_and_decode_both_ways_and_preserve_priority() {
        let bus = Bus::default();
        let [_base, game, raw_plug, high_plug] =
            ["builtin", "game", "raw", "high"].map(|n| bus.add_plugin(n, n).unwrap());
        let raw_svc = bus.provide_service(&raw_plug, "raw_svc").unwrap();
        let adc = Arc::new(State::new(MergeMode::Latest));
        let switches = Arc::new(State::new(MergeMode::Or));
        raw_svc.add("adc", Member::State(adc.clone()));
        raw_svc.add("switches", Member::State(switches.clone()));

        let game_svc = bus.provide_service(&game, "game_svc").unwrap();
        let lever = Arc::new(State::reference(
            adc.clone(),
            RefTransform::IntConvert { offset: 32768, invert: true },
        ));
        let buttons = Arc::new(State::reference(
            switches.clone(),
            RefTransform::BitRemap { src_len: 4, dst_len: 4, pairs: Arc::from([(0, 2), (1, 16)]) },
        ));
        game_svc.add("lever", Member::State(lever.clone()));
        game_svc.add("buttons", Member::State(buttons.clone()));

        let (_, c_raw) = bus.connect_state(&raw_plug, &raw_svc, "adc", "raw").unwrap();
        let (_, c_high) = bus.connect_state(&high_plug, &game_svc, "lever", "LS").unwrap();
        adc.set_with(&c_raw, &0x1111u16.to_le_bytes());
        lever.set_with(&c_high, &i16::MIN.to_le_bytes());
        assert_eq!(adc.value_bytes(), Some(0xFFFFu16.to_le_bytes().to_vec()));
        assert_eq!(lever.value_bytes(), Some(i16::MIN.to_le_bytes().to_vec()));

        lever.set_with(&c_high, &100i16.to_le_bytes());
        assert_eq!(adc.value_bytes(), Some((0x7FFFu16 - 100).to_le_bytes().to_vec()));
        assert_eq!(lever.value_bytes(), Some(100i16.to_le_bytes().to_vec()));

        c_high.close();
        assert_eq!(adc.value_bytes(), Some(0x1111u16.to_le_bytes().to_vec()));

        let (_, c_btn) = bus.connect_state(&high_plug, &game_svc, "buttons", "pad").unwrap();
        buttons.set_with(&c_btn, &0b11u32.to_le_bytes());
        let expected_sw = ((1u32 << 2) | (1u32 << 16)).to_le_bytes().to_vec();
        assert_eq!(switches.value_bytes(), Some(expected_sw));
        assert_eq!(buttons.value_bytes(), Some(0b11u32.to_le_bytes().to_vec()));
    }

    #[test]
    fn state_subscribe_delivers_every_set_replay_and_release_asynchronously() {
        let bus = Bus::default();
        let [owner, writer, sub] =
            ["owner", "writer", "sub"].map(|n| bus.add_plugin(n, n).unwrap());
        let svc = bus.provide_service(&owner, "svc").unwrap();
        let state = Arc::new(State::new(MergeMode::Latest));
        svc.add("coin", Member::State(state.clone()));

        let (_, c_w) = bus.connect_state(&writer, &svc, "coin", "F3").unwrap();
        state.set_with(&c_w, &[1]);

        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = seen.clone();
        let _sub = state
            .subscribe(
                &sub,
                true,
                Arc::new(move |u| {
                    log.lock().unwrap().push((
                        u.plugin_id,
                        u.plugin_name.to_str().unwrap().to_string(),
                        u.label.to_str().unwrap().to_string(),
                        u.data.map(<[u8]>::to_vec),
                        u.value.map(<[u8]>::to_vec),
                        u.changed,
                    ));
                }),
            )
            .unwrap();

        // Repeated identical set still delivers with changed = false.
        state.set_with(&c_w, &[1]);
        // Changed set delivers with changed = true.
        state.set_with(&c_w, &[2]);
        // Close / release delivers data = None, value = None, changed = true.
        c_w.close();
        sub.flush();

        assert_eq!(
            *seen.lock().unwrap(),
            vec![
                (
                    writer.id as u32,
                    "writer".into(),
                    "F3".into(),
                    Some(vec![1]),
                    Some(vec![1]),
                    true
                ),
                (
                    writer.id as u32,
                    "writer".into(),
                    "F3".into(),
                    Some(vec![1]),
                    Some(vec![1]),
                    false
                ),
                (
                    writer.id as u32,
                    "writer".into(),
                    "F3".into(),
                    Some(vec![2]),
                    Some(vec![2]),
                    true
                ),
                (writer.id as u32, "writer".into(), "F3".into(), None, None, true),
            ]
        );
    }

    #[test]
    fn topology_changes_are_told_to_those_that_listen() {
        let bus = Bus::default();
        let [owner, watcher] = ["owner", "watcher"].map(|n| bus.add_plugin(n, n).unwrap());
        let seq0 = bus.topology_seq();
        let svc = bus.provide_service(&owner, "svc").unwrap();
        let seq1 = bus.topology_seq();
        assert!(seq1 > seq0);

        let (told, heard) = std::sync::mpsc::channel();
        bus.on_topology(&watcher, move |seq| told.send(seq).unwrap_or(()));
        svc.add_described("btn", Member::State(Arc::default()), Some(b"desc"));
        let seq2 = bus.topology_seq();
        assert!(seq2 > seq1);
        assert_eq!(&*bus.members(Some("svc"))[0].descriptor, b"desc");
        assert_eq!(heard.recv_timeout(Duration::from_secs(5)), Ok(seq2));

        // One that has stopped hears nothing more.
        bus.remove_plugin(&watcher);
        svc.add_described("more", Member::State(Arc::default()), None);
        assert!(heard.recv_timeout(Duration::from_millis(200)).is_err());
    }

    #[test]
    fn a_stuck_subscriber_blocks_nobody_else() {
        let bus = Bus::default();
        let [owner, stuck, fine] =
            ["owner", "stuck", "fine"].map(|n| bus.add_plugin(n, n).unwrap());
        let svc = bus.provide_service(&owner, "svc").unwrap();
        let state = Arc::new(State::new(MergeMode::Latest));
        svc.add("s", Member::State(state.clone()));
        let (release, wait) = mpsc::channel::<()>();
        let wait = Mutex::new(wait);
        let _s1 =
            state.subscribe(&stuck, false, Arc::new(move |_| _ = wait.lock().unwrap().recv()));
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = seen.clone();
        let _s2 = state.subscribe(
            &fine,
            false,
            Arc::new(move |u| log.lock().unwrap().push(u.data.unwrap()[0])),
        );
        let (_, conn) = bus.connect_state(&owner, &svc, "s", "").unwrap();
        for i in 0..5 {
            state.set_with(&conn, &[i]);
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
    fn stopping_waits_for_calls_and_takes_everything_along() {
        let bus = Bus::default();
        let [base, a] = ["base", "a"].map(|n| bus.add_plugin(n, n).unwrap());
        let svc = bus.provide_service(&base, "svc").unwrap();
        let (hook, state) = (Arc::new(Hook::default()), Arc::new(State::default()));
        svc.add("hook", Member::Hook(hook.clone()));
        svc.add("state", Member::State(state.clone()));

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
        let _sub = state.subscribe(&a, false, Arc::new(move |_| _ = &held)).unwrap();
        bus.register_device_of(&a, "dev", Transport::Ioctl { path: "dev".into() });
        bus.device(&a, "dev").unwrap().claim(&a, Arc::new(DummyRaw));
        bus.provide_service(&a, "own").unwrap();
        assert_eq!(bus.registrations().iter().filter(|(_, p)| p.name == "a").count(), 4);
        let heard: Vec<String> = bus
            .listeners()
            .iter()
            .map(|l| format!("{} {}.{}", l.plugin_name, l.service, l.member))
            .collect();
        assert_eq!(heard, ["a svc.hook", "a svc.state"]);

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
        assert!(bus.listeners().is_empty());
        assert!(bus.find_device("dev").is_none());
        assert_eq!(Arc::strong_count(&sentinel), 1);

        // Too late for all of this.
        hook.attach(&a, Arc::new(|_| HookFlow::Stop));
        assert!(state.subscribe(&a, false, Arc::new(|_| {})).is_none());
        assert!(bus.connect_state(&a, &svc, "state", "").is_none());
        assert!(hook.is_empty() && !state.has_subscribers() && !a.on_stop(|| true));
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
    fn hanging_subscribers_do_not_deadlock_remove_plugin() {
        let bus = Bus::default();
        let [owner, a] = ["owner", "a"].map(|n| bus.add_plugin(n, n).unwrap());
        let svc = bus.provide_service(&owner, "svc").unwrap();
        let state = Arc::new(State::new(MergeMode::Latest));
        svc.add("s", Member::State(state.clone()));
        let (_, conn) = bus.connect_state(&owner, &svc, "s", "").unwrap();

        let (entered, in_sub) = mpsc::channel();
        let (release, wait) = mpsc::channel::<()>();
        let wait = Mutex::new(wait);
        let sentinel = Arc::new(());
        let held = sentinel.clone();
        let sub = state
            .subscribe(
                &a,
                false,
                Arc::new(move |_| {
                    let _held = &held;
                    entered.send(()).unwrap();
                    let _ = wait.lock().unwrap().recv();
                }),
            )
            .unwrap();
        state.set_with(&conn, &[1]);
        in_sub.recv().unwrap();

        assert!(!bus.remove_plugin(&a));
        assert!(!state.has_subscribers());
        drop(sub);
        assert_eq!(Arc::strong_count(&sentinel), 2, "hung callback keeps its data alive");
        drop(release);
        while Arc::strong_count(&sentinel) > 1 {
            std::thread::yield_now();
        }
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
        let owner = bus.add_plugin("owner", "owner").unwrap();
        let svc = bus.provide_service(&owner, "svc").unwrap();
        let state = Arc::new(State::default());
        svc.add("s", Member::State(state.clone()));
        let (_, c_b) = bus.connect_state(&builtin_late, &svc, "s", "").unwrap();
        let (_, c_l) = bus.connect_state(&ext_low, &svc, "s", "").unwrap();
        let (_, c_h) = bus.connect_state(&ext_high, &svc, "s", "").unwrap();
        state.set_with(&c_b, &[1]);
        state.set_with(&c_l, &[2]);
        state.set_with(&c_h, &[3]);
        let mut vals = Vec::new();
        state.for_each_source(|src| vals.push(src.data[0]));
        assert_eq!(vals, [3, 2, 1]);
        assert_eq!(state.value_bytes(), Some(vec![3]));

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
        let good = bus.add_plugin_ordered("good", "good.dll", PluginOrder::external(0, 0)).unwrap();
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
    fn device_mirror_only_active_claimant_and_clears_on_handover() {
        #[derive(Default)]
        struct SinkState {
            active: bool,
            slots: [Option<(ShmMirrorSpec, Vec<u8>)>; MAX_MIRROR_SLOTS],
        }
        #[derive(Default)]
        struct DummySink(Mutex<SinkState>);
        impl MirrorSink for DummySink {
            fn set_active(&self, active: bool) {
                self.0.lock().unwrap().active = active;
            }
            fn set_slot(&self, slot: usize, spec: Option<&ShmMirrorSpec>, data: Option<&[u8]>) {
                self.0.lock().unwrap().slots[slot] = spec.copied().zip(data.map(<[u8]>::to_vec));
            }
        }
        let first_slot = |sink: &DummySink| {
            sink.0.lock().unwrap().slots.iter().find_map(|s| s.as_ref().map(|(_, b)| b.clone()))
        };

        let bus = Bus::default();
        let dev = bus.add_device("hid");
        let sink = Arc::new(DummySink::default());
        dev.attach_mirror_sink(Arc::downgrade(&sink) as std::sync::Weak<dyn MirrorSink>);
        assert!(!sink.0.lock().unwrap().active);
        assert_eq!(first_slot(&sink), None);

        let low = bus.add_plugin_ordered("low", "low", PluginOrder::external(0, 0)).unwrap();
        let high = bus.add_plugin_ordered("high", "high", PluginOrder::external(0, 1)).unwrap();

        let svc_low = bus.provide_service(&low, "low_svc").unwrap();
        let st_low = Arc::new(State::new(MergeMode::Highest));
        svc_low.add("poll", Member::State(st_low.clone()));
        let (_, conn_low) = bus.connect_state(&low, &svc_low, "poll", "").unwrap();

        let svc_high = bus.provide_service(&high, "high_svc").unwrap();
        let st_high = Arc::new(State::new(MergeMode::Highest));
        svc_high.add("poll", Member::State(st_high.clone()));
        let (_, conn_high) = bus.connect_state(&high, &svc_high, "poll", "").unwrap();

        let low_ref = bus.device(&low, "hid").unwrap();
        st_low.set_with(&conn_low, b"too-early");
        low_ref.set_mirror(&low, "poll", &MirrorSpec::hid_read(), Some(&st_low)).unwrap();
        // Before claim, mirror is not active on sinks.
        assert_eq!(dev.mirror_value("poll"), None);
        assert_eq!(first_slot(&sink), None);

        assert!(low_ref.claim(&low, Arc::new(DummyRaw)));
        assert!(sink.0.lock().unwrap().active);
        assert_eq!(dev.mirror_value("poll").as_deref(), Some(&b"too-early"[..]));
        assert_eq!(first_slot(&sink).as_deref(), Some(&b"too-early"[..]));

        st_low.set_with(&conn_low, b"low");
        assert_eq!(dev.mirror_value("poll").as_deref(), Some(&b"low"[..]));
        assert_eq!(first_slot(&sink).as_deref(), Some(&b"low"[..]));

        // Handover to higher-priority plugin immediately clears old mirror slots.
        let high_ref = bus.device(&high, "hid").unwrap();
        assert!(high_ref.claim(&high, Arc::new(DummyRaw)));
        assert_eq!(dev.mirror_value("poll"), None);
        assert!(sink.0.lock().unwrap().active);
        assert_eq!(first_slot(&sink), None);

        // Stale claimant state updates cannot overwrite the winner's mirrors.
        st_low.set_with(&conn_low, b"stale-low");
        assert_eq!(dev.mirror_value("poll"), None);

        high_ref.set_mirror(&high, "poll", &MirrorSpec::hid_read(), Some(&st_high)).unwrap();
        st_high.set_with(&conn_high, b"high");
        assert_eq!(dev.mirror_value("poll").as_deref(), Some(&b"high"[..]));
        assert_eq!(first_slot(&sink).as_deref(), Some(&b"high"[..]));

        // Removing winner clears its mirrors and lets fallback claimant's live mirror resume.
        bus.remove_plugin(&high);
        assert!(sink.0.lock().unwrap().active);
        assert_eq!(first_slot(&sink).as_deref(), Some(&b"stale-low"[..]));
        st_low.set_with(&conn_low, b"low-again");
        assert_eq!(first_slot(&sink).as_deref(), Some(&b"low-again"[..]));

        // Releasing state withdraws the mirrored slot immediately.
        st_low.remove_connection(conn_low.id);
        assert_eq!(first_slot(&sink), None);

        // Removing the last claimant deactivates the sink (`0 ms`).
        bus.remove_plugin(&low);
        assert_eq!(dev.mirror_value("poll"), None);
        assert!(!sink.0.lock().unwrap().active);
        assert_eq!(first_slot(&sink), None);
    }

    /// A state of its own service for `plugin`, and its connection to it.
    fn own_state(
        bus: &Bus,
        plugin: &Arc<Plugin>,
        service: &str,
        name: &str,
        mode: MergeMode,
    ) -> (Arc<State>, Arc<Connection>) {
        let svc = bus.provide_service(plugin, service).unwrap();
        svc.add(name, Member::State(Arc::new(State::new(mode))));
        let (state, conn) = bus.connect_state(plugin, &svc, name, "").unwrap();
        (state, conn)
    }

    #[test]
    fn forwards_pulse_synchronously_and_end_with_their_plugin() {
        let bus = Bus::default();
        let [a, b] = ["a", "b"].map(|n| bus.add_plugin(n, n).unwrap());
        let (src, src_conn) = own_state(&bus, &a, "a", "src", MergeMode::Latest);
        let (sig, sig_conn) = own_state(&bus, &b, "b", "sig", MergeMode::Latest);
        let pulses = || {
            let mut rev = 0;
            sig.for_each_source(|s| rev = s.rev);
            rev
        };

        let forward = src.forward(sig_conn.clone(), sig.clone(), b"x").unwrap();
        src.set_with(&src_conn, b"1");
        assert_eq!(sig.value_bytes().as_deref(), Some(&b"x"[..]), "at once, as b");
        let after_set = pulses();
        src.set_with(&src_conn, b"1");
        assert!(pulses() > after_set, "every set, also of the same bytes");
        let after_same = pulses();
        src.remove_connection(src_conn.id);
        assert!(pulses() > after_same, "and a source going away");

        // A forward back to where it came from stops instead of going round forever.
        let (back, back_conn) = (src.clone(), src_conn.clone());
        let circle = sig.forward(back_conn, back, b"y").unwrap();
        src.set_with(&src_conn, b"2");
        drop(circle);

        drop(forward);
        let before = pulses();
        src.set_with(&src_conn, b"3");
        assert_eq!(pulses(), before, "gone with its handle");

        let _kept = src.forward(sig_conn, sig.clone(), b"x").unwrap();
        bus.remove_plugin(&b);
        src.set_with(&src_conn, b"4");
        assert_eq!(pulses(), 0, "gone with its plugin");
    }

    #[test]
    fn pending_lasts_from_the_change_until_the_feeding_callback_has_run() {
        #[derive(Default)]
        struct Sink {
            pending: Mutex<bool>,
            slot: Mutex<Option<Vec<u8>>>,
        }
        impl MirrorSink for Sink {
            fn set_active(&self, _: bool) {}
            fn set_slot(&self, _: usize, spec: Option<&ShmMirrorSpec>, data: Option<&[u8]>) {
                *self.slot.lock().unwrap() = spec.and(data).map(<[u8]>::to_vec);
                if data.is_none() {
                    *self.pending.lock().unwrap() = false;
                }
            }
            fn set_pending(&self, _: usize, pending: bool) {
                *self.pending.lock().unwrap() = pending;
            }
        }
        let wait_for = |what: &str, cond: &dyn Fn() -> bool| {
            let deadline = Instant::now() + Duration::from_secs(5);
            while !cond() {
                assert!(Instant::now() < deadline, "{what}");
                std::thread::yield_now();
            }
        };

        // input -> (forward by "mux") -> signal -> (feeding subscription of "frame") -> answer
        let bus = Bus::default();
        let dev = bus.add_device("dev");
        let sink = Arc::new(Sink::default());
        dev.attach_mirror_sink(Arc::downgrade(&sink) as std::sync::Weak<dyn MirrorSink>);
        let [frame, mux, input] = ["frame", "mux", "input"].map(|n| bus.add_plugin(n, n).unwrap());
        let svc = bus.provide_service(&frame, "frame").unwrap();
        svc.add("signal", Member::State(Arc::new(State::new(MergeMode::Latest))));
        svc.add("answer", Member::State(Arc::new(State::new(MergeMode::Highest))));
        let (answer, answer_conn) = bus.connect_state(&frame, &svc, "answer", "").unwrap();
        let (signal, mux_conn) = bus.connect_state(&mux, &svc, "signal", "").unwrap();
        let (button, button_conn) = own_state(&bus, &input, "input", "button", MergeMode::Or);
        let _forward = button.forward(mux_conn, signal.clone(), &[1]).unwrap();

        let device = bus.device(&frame, "dev").unwrap();
        assert!(device.claim(&frame, Arc::new(DummyRaw)));
        device.set_mirror(&frame, "a", &MirrorSpec::hid_read(), Some(&answer)).unwrap();
        answer.set_with(&answer_conn, b"old");
        assert_eq!(sink.slot.lock().unwrap().as_deref(), Some(&b"old"[..]));

        // The callback rebuilds the answer once it is let through.
        let (go, gate) = mpsc::channel::<&'static [u8]>();
        let gate = Mutex::new(gate);
        let (rebuilder, conn) = (answer.clone(), answer_conn.clone());
        let callback: StateUpdateFn = Arc::new(move |_| {
            let bytes = gate.lock().unwrap().recv().unwrap_or(b"");
            rebuilder.set_with(&conn, bytes);
        });
        let subscription = signal.subscribe(&frame, false, callback).unwrap();
        subscription.feeds(&answer);

        button.set_with(&button_conn, &[1]);
        assert!(*sink.pending.lock().unwrap(), "pending before set returns");
        assert!(answer.is_pending());
        go.send(b"new").unwrap();
        wait_for("cleared after the callback", &|| !*sink.pending.lock().unwrap());
        assert_eq!(sink.slot.lock().unwrap().as_deref(), Some(&b"new"[..]));

        // The same answer again clears it just as well.
        button.set_with(&button_conn, &[0]);
        assert!(*sink.pending.lock().unwrap());
        go.send(b"new").unwrap();
        wait_for("cleared after the same answer", &|| !*sink.pending.lock().unwrap());

        // Releasing the mirror clears the slot, and the answer is no longer told about.
        button.set_with(&button_conn, &[1]);
        device.set_mirror(&frame, "a", &MirrorSpec::hid_read(), None).unwrap();
        assert_eq!(*sink.slot.lock().unwrap(), None);
        go.send(b"newer").unwrap();
        wait_for("not pending any more", &|| !answer.is_pending());
        device.set_mirror(&frame, "a", &MirrorSpec::hid_read(), Some(&answer)).unwrap();
        assert!(!*sink.pending.lock().unwrap());

        // When the producer stops, what was queued for it is dropped with its marks.
        button.set_with(&button_conn, &[0]);
        button.set_with(&button_conn, &[1]);
        assert!(*sink.pending.lock().unwrap());
        std::thread::scope(|s| {
            let stopping = s.spawn(|| bus.remove_plugin(&frame));
            wait_for("stopping", &|| !frame.alive());
            go.send(b"last").unwrap();
            stopping.join().unwrap();
        });
        assert!(!answer.is_pending());
        assert!(!*sink.pending.lock().unwrap());
        assert_eq!(*sink.slot.lock().unwrap(), None);
    }

    fn thread_priority() -> i32 {
        use windows_sys::Win32::System::Threading::{GetCurrentThread, GetThreadPriority};
        unsafe { GetThreadPriority(GetCurrentThread()) }
    }

    fn set_thread_priority(priority: i32) {
        use windows_sys::Win32::System::Threading::{GetCurrentThread, SetThreadPriority};
        unsafe { SetThreadPriority(GetCurrentThread(), priority) };
    }

    #[test]
    fn deliveries_run_at_the_priority_of_the_thread_that_posted_them() {
        use windows_sys::Win32::System::Threading::{
            THREAD_PRIORITY_HIGHEST, THREAD_PRIORITY_NORMAL,
        };
        let bus = Bus::default();
        let [producer, consumer] = ["out", "show"].map(|n| bus.add_plugin(n, n).unwrap());
        let (state, conn) = own_state(&bus, &producer, "out", "lights", MergeMode::Latest);
        let (tx, rx) = mpsc::channel();
        let tx = Mutex::new(tx);
        let callback: StateUpdateFn = Arc::new(move |u| {
            let _ = tx.lock().unwrap().send((u.data.map(<[u8]>::to_vec), thread_priority()));
        });
        let _subscription = state.subscribe(&consumer, false, callback).unwrap();
        let delivered = || rx.recv_timeout(Duration::from_secs(5)).unwrap();

        let set_at = |priority: i32, data: &'static [u8]| {
            std::thread::scope(|s| {
                s.spawn(|| {
                    set_thread_priority(priority);
                    state.set_with(&conn, data);
                });
            });
        };
        set_at(THREAD_PRIORITY_NORMAL, b"a");
        assert_eq!(delivered(), (Some(b"a".to_vec()), THREAD_PRIORITY_NORMAL));
        // An output of the game, say, on its way from a thread on the game's path.
        set_at(THREAD_PRIORITY_HIGHEST, b"b");
        assert_eq!(delivered(), (Some(b"b".to_vec()), THREAD_PRIORITY_HIGHEST));
        // And back once there is nothing raised to deliver.
        set_at(THREAD_PRIORITY_NORMAL, b"c");
        assert_eq!(delivered(), (Some(b"c".to_vec()), THREAD_PRIORITY_NORMAL));
    }

    #[test]
    fn setting_a_state_that_answers_are_made_from_raises_the_thread() {
        use windows_sys::Win32::System::Threading::{
            THREAD_PRIORITY_HIGHEST, THREAD_PRIORITY_NORMAL,
        };
        let bus = Bus::default();
        let [mux, input] = ["mux", "input"].map(|n| bus.add_plugin(n, n).unwrap());
        let (signal, mux_conn) = own_state(&bus, &mux, "mux", "refresh", MergeMode::Latest);
        let (button, button_conn) = own_state(&bus, &input, "input", "button", MergeMode::Or);
        let (other, other_conn) = own_state(&bus, &input, "other", "level", MergeMode::Latest);
        // Declared, though no game reads an answer yet.
        let _forward = button.forward(mux_conn, signal, &[1]).unwrap();

        let priority_after = |state: &Arc<State>, conn: &Arc<Connection>| {
            std::thread::scope(|s| {
                s.spawn(|| {
                    state.set_with(conn, &[1]);
                    thread_priority()
                })
                .join()
                .unwrap()
            })
        };
        assert_eq!(priority_after(&other, &other_conn), THREAD_PRIORITY_NORMAL);
        assert_eq!(priority_after(&button, &button_conn), THREAD_PRIORITY_HIGHEST);
    }

    #[test]
    fn a_mirror_bound_while_its_answer_is_pending_is_pending() {
        /// Per slot: (published, pending).
        #[derive(Default)]
        struct Sink(Mutex<[(bool, bool); MAX_MIRROR_SLOTS]>);
        impl MirrorSink for Sink {
            fn set_active(&self, _: bool) {}
            fn set_slot(&self, slot: usize, spec: Option<&ShmMirrorSpec>, data: Option<&[u8]>) {
                let published = spec.is_some() && data.is_some();
                let mut slots = self.0.lock().unwrap();
                slots[slot].0 = published;
                if !published {
                    slots[slot].1 = false; // Clearing a slot ends pending, as in the game.
                }
            }
            fn set_pending(&self, slot: usize, pending: bool) {
                self.0.lock().unwrap()[slot].1 = pending;
            }
        }
        impl Sink {
            fn slot(&self, slot: usize) -> (bool, bool) {
                self.0.lock().unwrap()[slot]
            }
        }

        // input -> (forward by "mux") -> signal -> (feeding subscription of "frame") -> answer
        let bus = Bus::default();
        let dev = bus.add_device("dev");
        let sink = Arc::new(Sink::default());
        dev.attach_mirror_sink(Arc::downgrade(&sink) as std::sync::Weak<dyn MirrorSink>);
        let [frame, mux, input] = ["frame", "mux", "input"].map(|n| bus.add_plugin(n, n).unwrap());
        let svc = bus.provide_service(&frame, "frame").unwrap();
        svc.add("signal", Member::State(Arc::new(State::new(MergeMode::Latest))));
        svc.add("answer", Member::State(Arc::new(State::new(MergeMode::Highest))));
        let (answer, answer_conn) = bus.connect_state(&frame, &svc, "answer", "").unwrap();
        let (signal, mux_conn) = bus.connect_state(&mux, &svc, "signal", "").unwrap();
        let (button, button_conn) = own_state(&bus, &input, "input", "button", MergeMode::Or);
        let _forward = button.forward(mux_conn, signal.clone(), &[1]).unwrap();
        let (go, gate) = mpsc::channel::<&'static [u8]>();
        let gate = Mutex::new(gate);
        let (rebuilder, conn) = (answer.clone(), answer_conn.clone());
        let callback: StateUpdateFn = Arc::new(move |_| {
            let bytes = gate.lock().unwrap().recv().unwrap_or(b"");
            rebuilder.set_with(&conn, bytes);
        });
        let subscription = signal.subscribe(&frame, false, callback).unwrap();
        subscription.feeds(&answer);

        let device = bus.device(&frame, "dev").unwrap();
        assert!(device.claim(&frame, Arc::new(DummyRaw)));
        let hid = MirrorSpec::hid_read();
        device.set_mirror(&frame, "a", &hid, Some(&answer)).unwrap();
        answer.set_with(&answer_conn, b"old");
        assert_eq!(sink.slot(0), (true, false));

        button.set_with(&button_conn, &[1]);
        assert_eq!(sink.slot(0), (true, true));

        // Bound again, after the slot was cleared, under another name, and for a game that
        // attaches only now: all pending until the rebuild is done.
        device.set_mirror(&frame, "a", &hid, None).unwrap();
        assert_eq!(sink.slot(0), (false, false));
        device.set_mirror(&frame, "a", &hid, Some(&answer)).unwrap();
        assert_eq!(sink.slot(0), (true, true), "bound again");
        device.set_mirror(&frame, "b", &hid, Some(&answer)).unwrap();
        assert_eq!(sink.slot(1), (true, true), "another slot");
        let late = Arc::new(Sink::default());
        dev.attach_mirror_sink(Arc::downgrade(&late) as std::sync::Weak<dyn MirrorSink>);
        assert_eq!(late.slot(0), (true, true), "a new game");

        go.send(b"new").unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while [sink.slot(0), sink.slot(1), late.slot(0)].iter().any(|s| s.1) {
            assert!(Instant::now() < deadline, "still pending after the rebuild");
            std::thread::yield_now();
        }
        assert_eq!(dev.mirror_value("a").as_deref(), Some(&b"new"[..]));

        // Not pending: binding marks nothing.
        device.set_mirror(&frame, "c", &hid, Some(&answer)).unwrap();
        assert_eq!(sink.slot(2), (true, false));
    }

    #[test]
    fn a_subscription_feeding_states_is_one_edge_until_it_ends() {
        let bus = Bus::default();
        let [frame, mux] = ["frame", "mux"].map(|n| bus.add_plugin(n, n).unwrap());
        let (signal, _) = own_state(&bus, &mux, "mux", "refresh", MergeMode::Latest);
        let callback: StateUpdateFn = Arc::new(|_| {});
        let subscription = signal.subscribe(&frame, false, callback.clone()).unwrap();
        let answer = || Arc::new(State::new(MergeMode::Highest));

        let first = answer();
        subscription.feeds(&first);
        subscription.feeds(&first);
        assert_eq!(signal.edges(), 1);
        // A state it fed went away: feeding another one is still the same edge.
        drop(first);
        subscription.feeds(&answer());
        assert_eq!(signal.edges(), 1);
        let kept = answer();
        subscription.feeds(&kept);
        assert_eq!(signal.edges(), 1);
        drop(subscription);
        assert_eq!(signal.edges(), 0);

        // Nor does a subscription that has ended with its plugin count again.
        let subscription = signal.subscribe(&frame, false, callback).unwrap();
        bus.remove_plugin(&frame);
        subscription.feeds(&kept);
        assert_eq!(signal.edges(), 0);
    }

    #[test]
    fn disown_handle_drops_bookkeeping_without_running_callback() {
        let bus = Bus::default();
        let plugin = bus.add_plugin("p", "p").unwrap();
        let calls = Arc::new(AtomicUsize::new(0));

        let c1 = calls.clone();
        let tok1 = plugin.own_handle(move || {
            c1.fetch_add(1, Ordering::Relaxed);
        });
        let c2 = calls.clone();
        let tok2 = plugin.own_handle(move || {
            c2.fetch_add(10, Ordering::Relaxed);
        });
        assert_eq!(plugin.owned_handle_count(), 2);

        plugin.disown_handle(tok1.unwrap());
        assert_eq!(plugin.owned_handle_count(), 1);
        assert_eq!(calls.load(Ordering::Relaxed), 0);

        bus.remove_plugin(&plugin);
        assert_eq!(plugin.owned_handle_count(), 0);
        assert_eq!(calls.load(Ordering::Relaxed), 10);
        assert!(tok2.is_some());
    }
}
