//! Decides which plugins run, and starts and stops them.
//!
//! A plugin runs while all services it uses are there. Of several plugins that provide the same
//! service, the one with the highest [`PluginOrder`] runs; the others stand by. Whenever something
//! changes, [`Instances::settle`] takes one step after the other until that is the case again.

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use bus::{Plugin, PluginOrder};
use srs_plugin::abi::InitFn;
use windows_sys::Win32::Foundation::S_FALSE;
use winhook::dprintf;

use crate::config;
use crate::host::{make_host, Context, Ctx};
use crate::loader::{self, Unknown};

/// What a plugin has said about itself, and how to start it, as often as needed.
#[derive(Clone)]
pub struct Spec {
    pub order: PluginOrder,
    pub file: String,
    pub name: String,
    pub version: String,
    pub games: Vec<String>,
    pub min_srs: String,
    pub provides: Vec<String>,
    /// Services it uses, by token.
    pub uses: Vec<String>,
    /// Cannot be stopped before srs ends.
    pub resident: bool,
    pub init: InitFn,
    pub init_ctx: Ctx,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum State {
    /// Not running, but would if it could.
    Waiting,
    Running,
    /// Will be tried again once something changes that may have been the reason.
    Failed,
    /// It did not stop, so there must not be a second one.
    Stuck,
    /// The user does not want it, or it is not for this game.
    Off(String),
}

struct Unit {
    id: usize,
    spec: Arc<Spec>,
    parent: Option<Parent>,
    state: State,
    run: Option<Arc<Plugin>>,
    /// Last reported reason for not running.
    told: Option<String>,
}

/// What a unit cannot run without, apart from services.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Parent {
    /// The plugin whose loader has made this one.
    Loader(usize),
    /// The plugin that called `when`. It does so again when it starts again, so this part of it
    /// is forgotten when it stops.
    Scope(usize),
}

#[derive(Debug, PartialEq, Eq)]
enum Step {
    Start(usize),
    /// Makes room for the second, which takes precedence.
    Stop(usize, usize),
}

/// `units` as far as it matters for what to do next.
struct Plan<'a>(&'a [Unit]);

impl Plan<'_> {
    fn provider(&self, service: &str) -> Option<&Unit> {
        self.0.iter().find(|u| u.state == State::Running && u.provides(service))
    }

    fn parent_runs(&self, unit: &Unit) -> bool {
        let parent = match unit.parent {
            None => return true,
            Some(Parent::Loader(id) | Parent::Scope(id)) => id,
        };
        self.0.iter().any(|u| u.id == parent && u.state == State::Running)
    }

    fn ready(&self, unit: &Unit) -> bool {
        unit.state == State::Waiting
            && self.parent_runs(unit)
            && unit.spec.uses.iter().all(|service| self.provider(service).is_some())
    }

    /// Those that run, or will if nothing goes wrong.
    fn promising(&self) -> BTreeSet<usize> {
        let mut found: BTreeSet<usize> = BTreeSet::new();
        loop {
            let has = |service: &String| {
                self.0.iter().any(|u| found.contains(&u.id) && u.provides(service))
            };
            let next = self.0.iter().find(|u| {
                !found.contains(&u.id)
                    && (u.state == State::Running
                        || u.state == State::Waiting
                            && self.parent_runs(u)
                            && u.spec.uses.iter().all(has))
            });
            match next {
                Some(unit) => found.insert(unit.id),
                None => return found,
            };
        }
    }

    /// `unit` and everything that stops along with it.
    fn tree(&self, unit: usize) -> BTreeSet<usize> {
        let mut found = BTreeSet::from([unit]);
        loop {
            let next = self.0.iter().find(|u| {
                !found.contains(&u.id)
                    && u.state == State::Running
                    && (u.spec.uses.iter().any(|service| {
                        self.provider(service).is_some_and(|p| found.contains(&p.id))
                    }) || matches!(u.parent, Some(Parent::Loader(id) | Parent::Scope(id)) if found.contains(&id)))
            });
            match next {
                Some(unit) => found.insert(unit.id),
                None => return found,
            };
        }
    }

    fn next(&self) -> Option<Step> {
        let mut ready: Vec<&Unit> = self.0.iter().filter(|u| self.ready(u)).collect();
        ready.sort_by_key(|u| u.spec.order);

        // Somebody may have what a plugin with a higher priority wants to provide.
        for unit in ready.iter().rev() {
            let rivals: Vec<&Unit> =
                unit.spec.provides.iter().filter_map(|s| self.provider(s)).collect();
            let wins = |rival: &&Unit| {
                rival.spec.order < unit.spec.order
                    && !rival.spec.resident
                    // It must not need what it is about to replace.
                    && unit.spec.uses.iter().all(|service| {
                        self.provider(service).is_some_and(|p| !self.tree(rival.id).contains(&p.id))
                    })
            };
            if !rivals.is_empty() && rivals.iter().all(wins) {
                return Some(Step::Stop(rivals[0].id, unit.id));
            }
        }

        let free = |unit: &&&Unit| unit.spec.provides.iter().all(|s| self.provider(s).is_none());
        let promising = self.promising();
        let first_choice = |unit: &&&Unit| {
            !self.0.iter().any(|other| {
                promising.contains(&other.id)
                    && other.spec.order > unit.spec.order
                    && unit.spec.provides.iter().any(|service| other.provides(service))
            })
        };
        let next = ready.iter().filter(free).find(first_choice);
        // Two may wait for each other to have the first choice.
        next.or_else(|| ready.iter().find(|u| free(u))).map(|unit| Step::Start(unit.id))
    }

    /// Why a unit does not run. `None` if that is as it should be.
    fn obstacle(&self, unit: &Unit) -> Option<String> {
        match &unit.state {
            State::Running | State::Failed | State::Stuck => None,
            State::Off(why) => Some(why.clone()),
            State::Waiting if matches!(unit.parent, Some(Parent::Scope(_))) => None,
            State::Waiting => {
                let missing = unit.spec.uses.iter().find(|s| self.provider(s).is_none());
                if let Some(service) = missing {
                    let anyone = self.0.iter().any(|u| u.provides(service));
                    return Some(match anyone {
                        true => format!("it needs service '{service}', which is not running"),
                        false => format!("it needs service '{service}', which no plugin provides"),
                    });
                }
                let rival = unit.spec.provides.iter().find_map(|s| Some((s, self.provider(s)?)));
                rival.map(|(s, u)| format!("service '{s}' is provided by '{}'", u.spec.name))
            }
        }
    }
}

impl Unit {
    fn provides(&self, service: &str) -> bool {
        self.spec.provides.iter().any(|s| s == service)
    }
}

/// All known plugins.
#[derive(Default)]
pub struct Instances {
    units: Mutex<Vec<Unit>>,
    next_id: Mutex<usize>,
    /// What running plugins want to run later, see `when`. Taken in by `settle`.
    scopes: Mutex<Vec<(Arc<Plugin>, Spec)>>,
    /// Files that no loader knew so far.
    unknown: Mutex<Vec<Unknown>>,
    /// Held while something starts or stops, as that happens one at a time.
    busy: Mutex<()>,
}

impl Instances {
    pub fn add(&self, specs: impl IntoIterator<Item = Spec>) {
        for spec in specs {
            self.add_unit(spec, None);
        }
    }

    pub fn add_unknown(&self, files: Vec<Unknown>) {
        self.unknown.lock().unwrap().extend(files);
    }

    /// Files that still nobody knows.
    pub fn unknown_files(&self) -> Vec<String> {
        let unknown = self.unknown.lock().unwrap();
        unknown.iter().filter(|f| f.is_dll()).map(Unknown::file_name).collect()
    }

    /// `init` runs whenever all services `spec` uses are there, until `owner` stops. May be called
    /// from within plugins.
    pub fn when(&self, owner: &Arc<Plugin>, spec: Spec) {
        self.scopes.lock().unwrap().push((owner.clone(), spec));
    }

    fn has_new_scopes(&self) -> bool {
        !self.scopes.lock().unwrap().is_empty()
    }

    fn add_unit(&self, spec: Spec, parent: Option<Parent>) -> bool {
        let mut units = self.units.lock().unwrap();
        let scope = matches!(parent, Some(Parent::Scope(_)));
        if !scope {
            if let Some(other) = units.iter().find(|u| {
                u.spec.name == spec.name && !matches!(u.parent, Some(Parent::Scope(_)))
            }) {
                dprintf!(
                    "Plugins: {}: {} is already called '{}'\n",
                    spec.file,
                    other.spec.file,
                    spec.name
                );
                return false;
            }
        }
        let mut next_id = self.next_id.lock().unwrap();
        *next_id += 1;
        let state = if spec.resident && !scope && !spec.uses.is_empty() {
            State::Off("it is resident, so it has to use services in `when`".into())
        } else if loader::parse_version(&spec.min_srs) > crate::host::SRS_VERSION {
            State::Off(format!("it needs srs {} or newer", spec.min_srs))
        } else {
            State::Waiting
        };
        units.push(Unit { id: *next_id, spec: Arc::new(spec), parent, state, run: None, told: None });
        true
    }

    /// Starts and stops plugins until everything is as it should be. Must not be called from
    /// within a plugin.
    pub fn settle(&self, context: &'static Context) {
        let _busy = self.busy.lock().unwrap();
        self.settle_locked(context);
    }

    fn settle_locked(&self, context: &'static Context) {
        loop {
            self.take_scopes();
            let step = Plan(&self.units.lock().unwrap()).next();
            match step {
                Some(Step::Start(id)) => self.start(context, id),
                Some(Step::Stop(id, for_id)) => {
                    let name = |id| self.with(id, |u| u.spec.name.clone());
                    dprintf!("Plugins: '{}' makes room for '{}'\n", name(id), name(for_id));
                    self.stop_tree(context, id);
                }
                None => break,
            }
        }
        self.report(context);
    }

    fn take_scopes(&self) {
        for (owner, spec) in std::mem::take(&mut *self.scopes.lock().unwrap()) {
            let parent = {
                let units = self.units.lock().unwrap();
                units.iter().find(|u| u.run.as_ref().is_some_and(|p| Arc::ptr_eq(p, &owner))).map(|u| u.id)
            };
            // It may have stopped in the meantime.
            if let Some(parent) = parent {
                self.add_unit(spec, Some(Parent::Scope(parent)));
            }
        }
    }

    fn with<T>(&self, id: usize, f: impl FnOnce(&mut Unit) -> T) -> T {
        f(self.units.lock().unwrap().iter_mut().find(|u| u.id == id).expect("unit exists"))
    }

    fn start(&self, context: &'static Context, id: usize) {
        let (spec, parent) = self.with(id, |u| (u.spec.clone(), u.parent));
        let scope = matches!(parent, Some(Parent::Scope(_)));
        if !scope {
            if let Some(why) = loader::objection(context, &spec) {
                return self.with(id, |u| u.state = State::Off(why));
            }
        }
        let file = &spec.file;
        let plugin = match parent {
            Some(Parent::Scope(parent)) => {
                let parent = self.with(parent, |u| u.run.clone()).expect("the parent runs");
                context.bus.add_scope(&parent)
            }
            _ => match context.bus.add_plugin_ordered(&spec.name, file, spec.order) {
                Some(plugin) => plugin,
                None => return self.with(id, |u| u.state = State::Failed),
            },
        };
        let host = make_host(&plugin, context, spec.provides.clone(), spec.uses.clone());
        let hr = unsafe { (spec.init)(spec.init_ctx.get(), host) };
        let ok = if hr < 0 || hr == S_FALSE {
            match scope {
                true => dprintf!(
                    "Plugins: {file}: the part for {} does not work, it returned 0x{:08x}\n",
                    spec.uses.join(", "),
                    hr as u32
                ),
                false => {
                    dprintf!("Plugins: {file} is not used, it returned 0x{:08x}\n", hr as u32)
                }
            }
            false
        } else {
            let broken = spec.provides.iter().find(|svc| {
                context.bus.service_provider(svc).as_deref() != Some(spec.name.as_str())
            });
            if let Some(svc) = broken {
                dprintf!(
                    "Plugins: {file} declared provides '{svc}' but never opened it during init\n"
                );
            }
            broken.is_none()
        };
        if !ok {
            context.bus.remove_plugin(&plugin);
            return self.with(id, |u| u.state = State::Failed);
        }
        if !scope && spec.order.external {
            dprintf!("Plugins: {file} runs as '{}' {}\n", spec.name, spec.version);
        }
        self.with(id, |u| {
            u.state = State::Running;
            u.run = Some(plugin);
            u.told = None;
        });
        // Something that failed may have done so because of what was there before.
        for unit in self.units.lock().unwrap().iter_mut() {
            if unit.state == State::Failed
                && unit.spec.uses.iter().any(|s| spec.provides.contains(s))
            {
                unit.state = State::Waiting;
            }
        }
        if spec.provides.iter().any(|s| s == "config") {
            config::started(context, spec.order.external);
        }
        self.ask_loaders(context);
    }

    fn ask_loaders(&self, context: &'static Context) {
        let loaders = context.loaders.lock().unwrap().clone();
        for loader in loaders {
            let parent = {
                let units = self.units.lock().unwrap();
                units.iter().find(|u| u.run.as_ref().is_some_and(|p| Arc::ptr_eq(p, &loader.plugin))).map(|u| u.id)
            };
            let Some(parent) = parent else { continue };
            let files = std::mem::take(&mut *self.unknown.lock().unwrap());
            for file in files {
                match loader::load_hosted(&loader, &file) {
                    Some(spec) => _ = self.add_unit(spec, Some(Parent::Loader(parent))),
                    None => self.unknown.lock().unwrap().push(file),
                }
            }
        }
    }

    /// Stops a unit, and before that everything that depends on it.
    fn stop_tree(&self, context: &'static Context, id: usize) {
        let plugin = self.with(id, |u| {
            u.state = State::Waiting;
            u.run.take()
        });
        let Some(plugin) = plugin else { return };
        // Dependents still need our services while they stop, so they go first. Service names are
        // compared, as ours no longer counts as running.
        loop {
            let dependent = {
                let units = self.units.lock().unwrap();
                let ours = units.iter().find(|u| u.id == id).expect("unit exists").spec.clone();
                units
                    .iter()
                    .rev()
                    .find(|u| {
                        u.state == State::Running
                            && (matches!(u.parent, Some(Parent::Loader(p) | Parent::Scope(p)) if p == id)
                                || u.spec.uses.iter().any(|s| ours.provides.contains(s)))
                    })
                    .map(|u| u.id)
            };
            let Some(dependent) = dependent else { break };
            self.stop_tree(context, dependent);
        }
        if !context.bus.remove_plugin(&plugin) {
            dprintf!("Plugins: WARNING: {} did not stop cleanly\n", plugin.file);
            self.with(id, |u| u.state = State::Stuck);
        }
        self.units.lock().unwrap().retain(|u| u.parent != Some(Parent::Scope(id)));
    }

    fn report(&self, context: &Context) {
        // Those that are not wanted anyway need not complain about missing services.
        let waiting: Vec<_> = {
            let units = self.units.lock().unwrap();
            let waiting = units.iter().filter(|u| {
                u.state == State::Waiting && !matches!(u.parent, Some(Parent::Scope(_)))
            });
            waiting.map(|u| (u.id, u.spec.clone())).collect()
        };
        for (id, spec) in waiting {
            if let Some(why) = loader::objection(context, &spec) {
                self.with(id, |u| u.state = State::Off(why));
            }
        }
        let mut units = self.units.lock().unwrap();
        let obstacles: Vec<_> = units.iter().map(|u| Plan(&units).obstacle(u)).collect();
        for (unit, obstacle) in units.iter_mut().zip(obstacles) {
            if let Some(why) = obstacle.as_ref().filter(|_| unit.told != obstacle) {
                dprintf!("Plugins: {} is not used: {why}\n", unit.spec.file);
            }
            unit.told = obstacle;
        }
    }

    /// Looks again at which plugins the user wants, and starts those again whose settings are among
    /// the `changed` keys.
    pub fn reconsider(&self, context: &'static Context, changed: &BTreeSet<String>) {
        let _busy = self.busy.lock().unwrap();
        let ids: Vec<usize> = {
            let units = self.units.lock().unwrap();
            let top = units.iter().filter(|u| !matches!(u.parent, Some(Parent::Scope(_))));
            top.map(|u| u.id).collect()
        };
        for id in ids {
            let (spec, state) = self.with(id, |u| (u.spec.clone(), u.state.clone()));
            let prefix = format!("plugin.{}.", spec.name);
            let affected = changed.iter().any(|key| key.starts_with(&prefix));
            match (loader::objection(context, &spec), state) {
                (Some(why), State::Running) if spec.resident => {
                    dprintf!("Plugins: {}: {why}, but that needs a restart of srs\n", spec.file);
                }
                (Some(why), state) => {
                    if state == State::Running {
                        self.stop_tree(context, id);
                        dprintf!("Plugins: {} has stopped\n", spec.file);
                    }
                    self.with(id, |u| u.state = State::Off(why));
                }
                (None, State::Off(_)) => self.with(id, |u| u.state = State::Waiting),
                (None, State::Failed) if affected => self.with(id, |u| u.state = State::Waiting),
                (None, State::Running) if affected && spec.resident => {
                    dprintf!("Plugins: {}: new settings need a restart of srs\n", spec.file);
                }
                (None, State::Running) if affected => {
                    dprintf!("Plugins: {} starts again with new settings\n", spec.file);
                    self.stop_tree(context, id);
                }
                (None, _) => {}
            }
        }
        self.settle_locked(context);
    }

    /// Lets everything clean up before srs ends.
    pub fn stop_all(&self, context: &'static Context) {
        let _busy = self.busy.lock().unwrap();
        loop {
            let last = {
                let units = self.units.lock().unwrap();
                units.iter().rev().find(|u| u.state == State::Running).map(|u| u.id)
            };
            match last {
                Some(id) => self.stop_tree(context, id),
                None => return,
            }
        }
    }

    /// Names of those that don't run.
    pub fn idle(&self) -> Vec<String> {
        let units = self.units.lock().unwrap();
        let top = units.iter().filter(|u| !matches!(u.parent, Some(Parent::Scope(_))));
        top.filter(|u| u.state != State::Running).map(|u| u.spec.name.clone()).collect()
    }
}

/// How often to look whether the config file has changed.
const WATCH_INTERVAL: Duration = Duration::from_millis(300);

/// Follows changes of the config file, on a thread of its own, as long as srs runs.
pub fn watch(context: &'static Context, path: PathBuf) {
    let file = path.clone();
    let stamp = move || -> Option<(SystemTime, u64)> {
        let meta = std::fs::metadata(&file).ok()?;
        Some((meta.modified().ok()?, meta.len()))
    };
    let mut last = stamp();
    std::thread::spawn(move || loop {
        std::thread::sleep(WATCH_INTERVAL);
        // Plugins may call `when` at any time.
        if context.instances.has_new_scopes() {
            context.instances.settle(context);
        }
        // With any other provider there is no file to look at.
        if context.bus.service_provider("config").as_deref() != Some("config") {
            continue;
        }
        let now = stamp();
        if now == last || now.is_none() {
            continue;
        }
        // Editors may write in several steps.
        std::thread::sleep(Duration::from_millis(100));
        if stamp() != now {
            continue;
        }
        last = now;
        let changed = config::reload(context, &path);
        if !changed.is_empty() {
            context.instances.reconsider(context, &changed);
        }
    });
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::time::Duration;

    use srs_plugin::{Flow, Host, Interface, Registrar, Result, ServiceHandle, Transport};

    use super::*;
    use crate::host::test::TestBus;
    use crate::loader::{builtin_spec, load_plugins};

    impl Instances {
        /// What `enable` in the config does.
        fn switch(&self, context: &'static Context, name: &str, on: bool) {
            let _busy = self.busy.lock().unwrap();
            let id = self.units.lock().unwrap().iter().find(|u| u.spec.name == name).unwrap().id;
            if !on {
                self.stop_tree(context, id);
            }
            let state = if on { State::Waiting } else { State::Off("it is disabled".into()) };
            self.with(id, |u| u.state = state);
            self.settle_locked(context);
        }

        /// Names of those that run, in alphabetical order.
        fn running(&self) -> Vec<String> {
            let units = self.units.lock().unwrap();
            let top = units.iter().filter(|u| !matches!(u.parent, Some(Parent::Scope(_))));
            let running = top.filter(|u| u.state == State::Running);
            let mut names: Vec<_> = running.map(|u| u.spec.name.clone()).collect();
            names.sort();
            names
        }
    }

    fn context() -> &'static Context {
        let bus: &'static bus::Bus = Box::leak(Box::default());
        Box::leak(Box::new(Context::new(bus, Arc::default(), "")))
    }

    /// Adds a plugin, with `external` as its position if it is one.
    fn add(
        context: &'static Context,
        external: Option<usize>,
        register: impl FnOnce(&mut Registrar<'_>),
    ) {
        let mut spec = builtin_spec(register);
        if let Some(position) = external {
            spec.order = PluginOrder::external(0, position);
        }
        context.instances.add([spec]);
    }

    /// Adds one that only opens what it provides.
    fn add_simple(
        context: &'static Context,
        name: &str,
        external: Option<usize>,
        provides: &str,
        uses: &str,
    ) {
        add(context, external, |reg| {
            reg.name(name);
            let provides: Vec<_> = provides.split_whitespace().map(|s| reg.provides(s)).collect();
            let uses: Vec<_> = uses.split_whitespace().map(|s| reg.uses(s)).collect();
            reg.on_init(move |host| {
                for svc in &provides {
                    svc.open(&host)?;
                }
                for svc in &uses {
                    svc.get(&host)?;
                }
                Ok(())
            });
        });
    }

    /// What is registered, and by whom.
    fn registrations(context: &Context) -> Vec<(String, String)> {
        let mut all: Vec<_> =
            context.bus.registrations().into_iter().map(|(what, p)| (what, p.name.clone())).collect();
        all.sort();
        all
    }

    #[test]
    fn built_in_plugins_leave_nothing_behind_and_come_back() {
        let dir = std::env::temp_dir().join(format!("srs_instances_{}", std::process::id()));
        std::fs::create_dir_all(dir.join("plugins")).unwrap();
        std::env::set_var("SRS_PLUGINS", dir.join("plugins"));
        for game_id in ["SDEZ", "SDDT", "SDHD", "SDBT"] {
            let config = dir.join("srs.toml");
            let example = include_str!("../../../config/mai2.example.toml");
            std::fs::write(&config, example.replace("SDEZ", game_id)).unwrap();
            let bus: &'static bus::Bus = Box::leak(Box::default());
            let context = load_plugins(bus, &config).context;
            let before = registrations(context);
            let names = context.instances.running();
            assert!(names.len() >= 12 && before.iter().any(|(what, _)| what == "dev.nfc"), "{names:?}");
            for name in &names {
                context.instances.switch(context, name, false);
                let left = context.instances.running();
                assert!(!left.contains(name));
                let mut owners = registrations(context).into_iter().map(|(_, owner)| owner);
                assert!(owners.all(|owner| left.contains(&owner)), "{name}");
                context.instances.switch(context, name, true);
                assert_eq!(context.instances.running(), names, "{name}");
                assert_eq!(registrations(context), before, "{name}");
            }
            context.instances.stop_all(context);
            assert_eq!(registrations(context), []);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn dependents_stop_first_and_can_still_use_the_service() {
        let c = context();
        let log = Arc::new(Mutex::new(Vec::new()));
        let seen = log.clone();
        add(c, None, |reg| {
            reg.name("base");
            let svc = reg.provides("svc");
            reg.on_init(move |host| {
                let seen = seen.clone();
                svc.open(&host)?.hook("bye")?.attach(move |h| {
                    seen.lock().unwrap().push(String::from_utf8_lossy(h.data()).into_owned());
                    Flow::Stop
                })
            });
        });
        for (name, uses) in [("middle", "svc"), ("top", "middle"), ("other", "svc")] {
            add(c, None, |reg| {
                reg.name(name);
                let (own, base) = (reg.provides(name), reg.uses("svc"));
                reg.uses(uses);
                reg.on_init(move |host| {
                    own.open(&host)?;
                    let bye = base.get(&host)?.hook("bye")?;
                    host.on_stop(move || _ = bye.run(name.as_bytes()));
                    Ok(())
                });
            });
        }
        let take = || std::mem::take(&mut *log.lock().unwrap());
        c.instances.settle(c);
        assert_eq!(c.instances.running(), ["base", "middle", "other", "top"]);
        c.instances.switch(c, "middle", false);
        assert_eq!((take(), c.instances.running()), (vec!["top".into(), "middle".into()], vec!["base".into(), "other".into()]));
        c.instances.switch(c, "middle", true);
        c.instances.switch(c, "base", false);
        assert_eq!(take().len(), 3);
        assert_eq!(c.instances.running(), [] as [&str; 0]);
        c.instances.switch(c, "base", true);
        assert_eq!(c.instances.running(), ["base", "middle", "other", "top"]);
        c.instances.stop_all(c);
    }

    #[test]
    fn providers_take_over_from_each_other_and_dependents_follow() {
        let c = context();
        let starts = Arc::new(AtomicUsize::new(0));
        let count = starts.clone();
        add_simple(c, "builtin", None, "nfc", "base");
        add_simple(c, "base", None, "base", "");
        add_simple(c, "low", Some(0), "nfc", "late");
        add_simple(c, "high", Some(1), "nfc", "base");
        add_simple(c, "late", Some(2), "late", "");
        add(c, None, |reg| {
            reg.name("user");
            let nfc = reg.uses("nfc");
            reg.on_init(move |host| {
                count.fetch_add(1, Ordering::Relaxed);
                nfc.get(&host).map(|_| ())
            });
        });
        let provider = || c.bus.service_provider("nfc").unwrap();
        c.instances.settle(c);
        // The right one from the beginning, rather than one after the other.
        assert_eq!((provider().as_str(), starts.load(Ordering::Relaxed)), ("high", 1));
        for (name, on, then, times) in [
            ("high", false, "low", 2),
            ("late", false, "builtin", 3),
            ("high", true, "high", 4),
            ("low", false, "high", 4),
            ("base", false, "", 4),
            ("base", true, "high", 5),
        ] {
            c.instances.switch(c, name, on);
            assert_eq!(c.bus.service_provider("nfc").unwrap_or_default(), then, "{name} {on}");
            assert_eq!(starts.load(Ordering::Relaxed), times, "{name} {on}");
            assert_eq!(c.instances.running().contains(&"user".to_string()), !then.is_empty());
        }
        c.instances.stop_all(c);
    }

    #[test]
    fn awkward_plugins_neither_hang_nor_flap() {
        let c = context();
        let tries = Arc::new(AtomicUsize::new(0));
        // Waiting for each other, and for nobody.
        add_simple(c, "a", None, "a", "b");
        add_simple(c, "b", None, "b", "a");
        add_simple(c, "c", None, "", "nothing");
        // Wants to replace what it needs itself.
        add_simple(c, "nfc", None, "nfc", "");
        add_simple(c, "reader", None, "reader", "nfc");
        add_simple(c, "loop", Some(0), "nfc", "reader");
        // Breaks its promise, and fails.
        add(c, Some(1), |reg| {
            reg.name("liar");
            reg.provides("reader");
            reg.on_init(|_| Ok(()));
        });
        let count = tries.clone();
        add(c, Some(2), |reg| {
            reg.name("broken");
            let (vfd, reader) = (reg.provides("vfd"), reg.uses("reader"));
            reg.on_init(move |host| {
                vfd.open(&host)?;
                reader.get(&host)?;
                count.fetch_add(1, Ordering::Relaxed);
                Err(srs_plugin::Error("no".into()))
            });
        });
        add_simple(c, "vfd", None, "vfd", "");
        // Same name
        add_simple(c, "vfd", Some(3), "other", "");
        add(c, None, |reg| {
            reg.name("resident").resident();
            reg.uses("vfd");
            reg.on_init(|_| Ok(()));
        });
        c.instances.settle(c);
        c.instances.settle(c);
        assert_eq!(c.instances.running(), ["nfc", "reader", "vfd"]);
        assert_eq!(tries.load(Ordering::Relaxed), 1);
        // What it uses has changed, so it is worth another try.
        c.instances.switch(c, "reader", false);
        c.instances.switch(c, "reader", true);
        assert_eq!(tries.load(Ordering::Relaxed), 2);
        assert_eq!(c.instances.running(), ["nfc", "reader", "vfd"]);
        c.instances.stop_all(c);
        assert_eq!(registrations(c), []);
    }

    #[test]
    fn parts_come_and_go_with_their_services() {
        let c = context();
        let log = Arc::new(Mutex::new(Vec::new()));
        for name in ["one", "two"] {
            add(c, None, |reg| {
                reg.name(name);
                let svc = reg.provides(name);
                reg.on_init(move |host| svc.open(&host)?.event("event").map(|_| ()));
            });
        }
        let events = log.clone();
        add(c, None, |reg| {
            reg.name("user").resident();
            reg.on_init(move |host| {
                let part = |what: &'static str| {
                    let events = events.clone();
                    move |host: Host, svc: Interface| -> Result<()> {
                        assert_eq!(host.name(), "user");
                        events.lock().unwrap().push(format!("+{what}"));
                        let gone = events.clone();
                        host.on_stop(move || gone.lock().unwrap().push(format!("-{what}")));
                        svc.subscribe("event", |_| {})
                    }
                };
                let (one, two, inner) = (part("one"), part("two"), part("inner"));
                let inner = Arc::new(inner);
                host.when_service("one", one)?;
                host.when_service("two", move |host, svc| {
                    two(host, svc)?;
                    let inner = inner.clone();
                    host.when_service("one", move |host, svc| inner(host, svc))
                })
            });
        });
        let take = || {
            let mut log = std::mem::take(&mut *log.lock().unwrap());
            log.sort();
            log.join(" ")
        };
        c.instances.settle(c);
        assert_eq!(take(), "+inner +one +two");
        assert_eq!(registrations(c).iter().filter(|(_, owner)| owner == "user").count(), 3);
        c.instances.switch(c, "two", false);
        assert_eq!(take(), "-inner -two");
        c.instances.switch(c, "one", false);
        assert_eq!(take(), "-one");
        c.instances.switch(c, "two", true);
        assert_eq!(take(), "+two");
        c.instances.switch(c, "one", true);
        assert_eq!(take(), "+inner +one");
        assert_eq!(c.instances.running(), ["one", "two", "user"]);
        c.instances.stop_all(c);
        assert_eq!(take(), "-inner -one -two");
        assert!(c.instances.units.lock().unwrap().len() == 3);
    }

    #[test]
    fn plugins_start_and_stop_a_thousand_times_under_load() {
        let c = context();
        let t = TestBus { bus: c.bus, context: c };
        // Its services are taken from the bus, so the plan has to know about it, too.
        let (tx, rx) = std::sync::mpsc::channel();
        let tx = Mutex::new(tx);
        add(c, None, |reg| {
            reg.name("base");
            let svc = reg.provides("svc");
            reg.on_init(move |host| Ok(tx.lock().unwrap().send(svc.open(&host)?)?));
        });
        c.instances.settle(c);
        let svc = rx.recv().unwrap();
        let (hook, event) = (svc.hook("hook").unwrap(), svc.event("event").unwrap());
        let (state, channel) = (svc.state("state").unwrap(), svc.command_channel("commands").unwrap());
        t.bus.register_device("dev", bus::Transport::Net);

        struct Echo(Arc<()>);
        impl srs_plugin::RawDevice for Echo {
            fn on_write(&self, _: &[u8]) -> i32 {
                0
            }
            fn on_read(&self, out: &mut [u8]) -> std::result::Result<usize, i32> {
                out[0] = Arc::strong_count(&self.0).min(1) as u8;
                Ok(1)
            }
        }

        let sentinel = Arc::new(());
        let calls = Arc::new([const { AtomicUsize::new(0) }; 5]);
        add(c, None, |reg| {
            reg.name("restless");
            let svc = reg.uses("svc");
            let (sentinel, calls) = (sentinel.clone(), calls.clone());
            reg.on_init(move |host| {
                let count = |i: usize| {
                    let (held, calls) = (sentinel.clone(), calls.clone());
                    move || {
                        assert!(Arc::strong_count(&held) > 1);
                        calls[i].fetch_add(1, Ordering::Relaxed);
                    }
                };
                let svc = svc.get(&host)?;
                let (called, seen, answered, ran) = (count(0), count(1), count(2), count(3));
                let state = svc.state("state")?;
                svc.on_hook("hook", move |h| {
                    called();
                    h.set(&[2]);
                    state.set(&[3]);
                    Flow::Stop
                })?;
                svc.subscribe("event", move |_| seen())?;
                svc.command_channel("commands")?.on_command(move |cmd| {
                    answered();
                    cmd.reply(&[4]);
                    Flow::Stop
                })?;
                host.register_transport("dev", &Transport::Net)?.claim(Echo(sentinel.clone()))?;
                host.spawn("busy", move |stop| {
                    while !stop.is_set() {
                        ran();
                        state.set(&[5]);
                        state.release();
                        std::thread::yield_now();
                    }
                })
            });
        });

        let done = Arc::new(AtomicBool::new(false));
        let load = |f: Box<dyn Fn() + Send>| {
            let done = done.clone();
            std::thread::spawn(move || {
                while !done.load(Ordering::Relaxed) {
                    f();
                }
            })
        };
        let (dev, reads) = (t.bus.find_device("dev").unwrap(), calls.clone());
        let threads = [
            load(Box::new(move || {
                let (outcome, data) = hook.run(&[1]);
                assert_eq!(data, if outcome.stopped_by.is_some() { vec![2] } else { vec![] });
            })),
            load(Box::new(move || {
                event.publish(&[1]);
                std::thread::sleep(Duration::from_micros(50));
            })),
            load(Box::new(move || {
                let mut out = [0];
                let result = channel.dispatch_into(0, 1, &[], &mut out, 0, true);
                assert_eq!(out[0], if result.handled { 4 } else { 0 });
            })),
            load(Box::new(move || {
                if let Some(raw) = dev.raw() {
                    let mut out = [0];
                    assert_eq!((raw.on_read(&mut out), out), (Ok(1), [1]));
                    reads[4].fetch_add(1, Ordering::Relaxed);
                }
            })),
        ];
        for i in 0..1000 {
            c.instances.switch(c, "restless", true);
            assert_eq!(c.instances.running(), ["base", "restless"]);
            // Mostly stop it while it is hardly running, but let events arrive now and then.
            match i % 10 {
                0 => std::thread::sleep(Duration::from_millis(2)),
                _ => std::thread::yield_now(),
            }
            c.instances.switch(c, "restless", false);
            let mut values = 0;
            state.for_each(|_| values += 1);
            assert_eq!(values, 0);
            assert!(t.bus.registrations().iter().all(|(_, p)| p.name != "restless"));
        }
        done.store(true, Ordering::Relaxed);
        for thread in threads {
            thread.join().unwrap();
        }
        // Only ours and that of the plugin's init are left: every closure was freed.
        assert_eq!(Arc::strong_count(&sentinel), 2);
        assert!(calls.iter().all(|n| n.load(Ordering::Relaxed) > 0), "{calls:?}");
    }

    #[test]
    fn handles_are_harmless_after_the_end() {
        let t = TestBus::new("", "a = 1");
        let (_, base) = t.plugin_with("base", &["svc"], &[]);
        let svc = base.open(srs_plugin::ProvideHandle(1)).unwrap();
        let own = (svc.state("state").unwrap(), svc.hook("hook").unwrap());
        let (plugin, host) = t.plugin_with("gone", &["own"], &["svc"]);
        let svc = host.resolve(ServiceHandle(1)).unwrap();
        let (state, hook) = (svc.state("state").unwrap(), svc.hook("hook").unwrap());
        assert!(state.set(&[1]) > 0);
        assert!(t.bus.remove_plugin(&plugin));

        own.0.for_each(|_| panic!("the value should be gone"));
        assert_eq!(state.set(&[1]), 0);
        state.release();
        state.for_each(|_| panic!("nothing to see"));
        assert!(hook.attach(|_| Flow::Stop).is_err() && own.1.is_empty());
        assert_eq!(hook.run(&[1]).0.stopped_by, None);
        assert!(svc.state("state").is_err() && svc.send("x", &[]).is_err() && !svc.has("state"));
        assert!(host.resolve(ServiceHandle(1)).is_err());
        assert!(host.open(srs_plugin::ProvideHandle(1)).is_err());
        assert_eq!((host.name(), host.game_id()), ("gone", ""));
        let (tx, rx) = std::sync::mpsc::channel();
        host.on_stop(move || tx.send(()).unwrap());
        assert!(rx.try_recv().is_ok(), "there is nothing to wait for any more");
        host.spawn("late", |stop| while stop.sleep(Duration::from_secs(1)) {}).unwrap();
    }
}
