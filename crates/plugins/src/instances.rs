//! Decides which plugins run, and starts and stops them.
//!
//! Each section `[<name>]` stands for one instance of a plugin, usually of the plugin with that
//! name, or else of the one that `use` says.
//!
//! A plugin runs while all services it uses are there. Of several plugins that provide the same
//! service, the one with the highest [`PluginOrder`] runs; the others stand by. The same goes for
//! devices and exclusive hooks: whoever gets nothing of what it has claimed stops until it would.
//! Whenever something changes, [`Instances::settle`] takes one step after the other until that is the
//! case again.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use bus::{Plugin, PluginOrder};
use srs_plugin::abi::InitFn;
use windows_sys::Win32::Foundation::S_FALSE;
use winhook::dprintf;
use winhook::toml::TomlValue;

use crate::config::{self, Setting};
use crate::folder::Changes;
use crate::host::{make_ctx, Context, Live, UserData};
use crate::loader::{self, HostedLoad, Unknown};

/// What a plugin has said about itself, and how to start it, as often as needed.
#[derive(Clone)]
pub struct Spec {
    pub order: PluginOrder,
    pub file: String,
    /// Name of the instance. Others know it by that.
    pub name: String,
    /// The plugin it is another instance of, as `use` says.
    pub copy_of: Option<String>,
    pub settings: Arc<[Setting]>,
    pub version: String,
    pub games: Vec<String>,
    pub min_srs: String,
    pub provides: Vec<String>,
    pub uses: Vec<String>,
    /// Cannot be stopped before srs ends.
    pub resident: bool,
    /// Where its DLL gets new versions from: the URL of an update manifest, or empty.
    pub update_url: String,
    /// What its game looks like on disk, see "Games" in `docs/plugins.md`.
    pub game_files: Vec<String>,
    /// What it is for, as it says.
    pub category: Category,
    /// The DLL, for a plugin from one, which may be replaced.
    pub source: Option<loader::Source>,
    pub init: InitFn,
    pub init_data: UserData,
}

/// What a plugin is for, as it says: a word by language, and where it is among the others.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Category {
    pub order: u32,
    pub texts: Vec<(String, String)>,
}

/// A plugin from a DLL that says where its updates are.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Updatable {
    pub name: String,
    /// As the plugin says.
    pub version: String,
    /// Of its update manifest.
    pub url: String,
    /// The DLL in the plugins folder, not the copy that runs.
    pub path: PathBuf,
    /// srs does not load the DLL, as it is for another interface of srs: all of this is what it
    /// says in its file.
    pub unused: bool,
}

/// What a plugin, running or not, says of the settings of its section.
struct Said {
    spec: Arc<Spec>,
    /// See `describe_settings`
    described: Arc<[config::Setting]>,
    /// See `unused_settings`
    refused: Arc<(Vec<String>, Vec<String>)>,
}

impl Said {
    /// The whole key of `key` of its section.
    fn full(&self, key: &str) -> String {
        format!("{}.{key}", self.spec.name)
    }
}

/// What a plugin has said about its settings, for the config.
#[derive(Clone, Debug, PartialEq)]
pub enum Declared {
    Setting { key: String, value: TomlValue, comment: String },
    Section { table: String, comment: String },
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
    /// Others have all that it wants to have for itself.
    Displaced(String),
    /// The user does not want it, or it is not for this game.
    Off(String),
}

/// What there is to say of a plugin, see [`Instances::overview`].
pub struct Overview {
    pub spec: Arc<Spec>,
    /// The settings that it has described while it runs.
    pub described: Arc<[Setting]>,
    /// `running`, `waiting`, `failed`, `stuck`, `displaced` or `off`.
    pub state: &'static str,
    /// Why it does not run, if srs knows.
    pub why: Option<String>,
}

struct Unit {
    id: usize,
    spec: Arc<Spec>,
    parent: Option<Parent>,
    state: State,
    run: Option<Arc<Plugin>>,
    live: Option<Arc<Live>>,
    /// Who has what it wants, if it is `Displaced`
    displaced_by: Vec<(String, Arc<Plugin>)>,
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

/// Whether a plugin that has declared to provide `declared` may provide `service`: it is that
/// service, or `declared` ends in `.*` and stands for all of that beginning, which the plugin
/// opens while it runs.
pub(crate) fn offers(declared: &str, service: &str) -> bool {
    let of_those = |start: &str| {
        start.ends_with('.') && service.len() > start.len() && service.starts_with(start)
    };
    declared == service || declared.strip_suffix('*').is_some_and(of_those)
}

/// `units` as far as it matters for what to do next.
struct Plan<'a>(&'a [Unit]);

impl Plan<'_> {
    fn provider(&self, service: &str) -> Option<&Unit> {
        self.0.iter().find(|u| u.state == State::Running && u.has(service))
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
            State::Off(why) | State::Displaced(why) => Some(why.clone()),
            State::Waiting if matches!(unit.parent, Some(Parent::Scope(_))) => None,
            State::Waiting => {
                let missing = unit.spec.uses.iter().find(|s| self.provider(s).is_none());
                if let Some(service) = missing {
                    let anyone = self.0.iter().find(|u| u.may_provide(service));
                    return Some(match anyone {
                        // It runs, and has no such service now.
                        Some(other) if other.state == State::Running => format!(
                            "it needs service '{service}', which '{}' does not have now",
                            other.spec.name
                        ),
                        Some(_) => format!("it needs service '{service}', which is not running"),
                        None => format!("it needs service '{service}', which no plugin provides"),
                    });
                }
                let rival = unit.spec.provides.iter().find_map(|s| Some((s, self.provider(s)?)));
                rival.map(|(s, u)| format!("service '{s}' is provided by '{}'", u.spec.name))
            }
        }
    }
}

impl Unit {
    fn gets_something_back(&self, context: &Context) -> bool {
        let gone = |(what, by): &(String, Arc<Plugin>)| !context.bus.still_has(by, what);
        matches!(self.state, State::Displaced(_)) && self.displaced_by.iter().any(gone)
    }

    /// Whether it has declared to provide `service`, by that name.
    fn provides(&self, service: &str) -> bool {
        self.spec.provides.iter().any(|s| s == service)
    }

    /// Whether `service` is there, of this plugin: it has declared it and has it open now. A
    /// plugin may open a service later than it starts, or only for a time.
    fn has(&self, service: &str) -> bool {
        self.may_provide(service) && self.live.as_ref().is_some_and(|l| l.offers(service))
    }

    fn may_provide(&self, service: &str) -> bool {
        self.spec.provides.iter().any(|declared| offers(declared, service))
    }
}

/// All known plugins.
#[derive(Default)]
pub struct Instances {
    units: Mutex<Vec<Unit>>,
    next_id: Mutex<usize>,
    /// What running plugins want to run later, see `when`. Taken in by `settle`.
    scopes: Mutex<Vec<(Arc<Plugin>, Spec)>>,
    /// Mistakes in the config that the user knows about.
    told: Mutex<BTreeSet<String>>,
    /// Files that no loader knew so far.
    unknown: Mutex<Vec<Unknown>>,
    /// Held while something starts or stops, as that happens one at a time.
    busy: Mutex<()>,
    /// Told when there is something to settle, once [`watch`] runs.
    wake: OnceLock<Arc<bus::ChangeWatch>>,
    /// A plugin has opened or taken back a service while it runs, see [`offers`].
    offered: AtomicBool,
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

    /// Files have come into the plugins folder while srs runs: the plugins in them, and what
    /// loaders may know. They are taken as those that were there when srs started.
    pub fn arrive(&self, context: &'static Context, plugins: Vec<Spec>, unknown: Vec<Unknown>) {
        let came: Vec<PathBuf> = unknown.iter().map(|file| file.path().to_path_buf()).collect();
        self.add(plugins);
        self.add_unknown(unknown);
        {
            let _busy = self.busy.lock().unwrap();
            self.ask_loaders(context);
        }
        self.configure(context);
        let unknown = self.unknown.lock().unwrap();
        for file in unknown.iter().filter(|f| f.is_dll() && came.iter().any(|p| p == f.path())) {
            dprintf!("Plugins: {} is not used: {}\n", file.file_name(), file.why());
        }
    }

    /// Files that still nobody knows, and why each is not used.
    pub fn unknown_files(&self) -> Vec<(String, String)> {
        let unknown = self.unknown.lock().unwrap();
        let dlls = unknown.iter().filter(|f| f.is_dll());
        dlls.map(|f| (f.file_name(), f.why().to_string())).collect()
    }

    /// `init` runs whenever all services `spec` uses are there, until `owner` stops. May be called
    /// from within plugins.
    pub fn when(&self, owner: &Arc<Plugin>, spec: Spec) {
        self.scopes.lock().unwrap().push((owner.clone(), spec));
        if let Some(wake) = self.wake.get() {
            wake.notify();
        }
    }

    /// A plugin has opened or taken back a service while it runs: those that use it start or stop.
    pub(crate) fn offers_changed(&self) {
        self.offered.store(true, Ordering::Release);
        if let Some(wake) = self.wake.get() {
            wake.notify();
        }
    }

    /// Takes note that `plugin` has taken back `service`. False if it had not opened it while it
    /// ran.
    pub(crate) fn withdraw(&self, plugin: &Arc<Plugin>, service: &str) -> bool {
        let units = self.units.lock().unwrap();
        let unit =
            units.iter().find(|u| u.run.as_ref().is_some_and(|run| Arc::ptr_eq(run, plugin)));
        unit.and_then(|u| u.live.as_ref()).is_some_and(|live| live.withdraw(service))
    }

    /// Waits until plugins have heard all that was said so far and those that had to start or
    /// stop for it have done so, as far as that takes no longer than a moment: a game that asks
    /// for its devices gets them as the plugins have them, and not as they were on the way.
    pub fn quiesce(&self, context: &'static Context) {
        for _ in 0..8 {
            let running: Vec<Arc<Plugin>> =
                self.units.lock().unwrap().iter().filter_map(|u| u.run.clone()).collect();
            for plugin in running {
                plugin.flush_within(Duration::from_secs(1));
            }
            if !self.needs_to_settle(context) {
                return;
            }
            self.settle(context);
        }
    }

    /// Plugins may call `when` or claim something at any time.
    fn needs_to_settle(&self, context: &Context) -> bool {
        let displaced = |d: &bus::Displaced| {
            self.running_as(&d.plugin).is_some_and(|id| !self.with(id, |u| u.spec.resident))
        };
        self.offered.load(Ordering::Acquire)
            || !self.scopes.lock().unwrap().is_empty()
            || context.bus.displaced().iter().any(displaced)
            || self.units.lock().unwrap().iter().any(|u| u.gets_something_back(context))
    }

    fn add_unit(&self, spec: Spec, parent: Option<Parent>) -> bool {
        let mut units = self.units.lock().unwrap();
        let scope = matches!(parent, Some(Parent::Scope(_)));
        if !scope {
            if let Some(other) = units
                .iter()
                .find(|u| u.spec.name == spec.name && !matches!(u.parent, Some(Parent::Scope(_))))
            {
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
        units.push(Unit {
            id: *next_id,
            spec: Arc::new(spec),
            parent,
            state,
            run: None,
            live: None,
            displaced_by: Vec::new(),
            told: None,
        });
        true
    }

    /// Starts and stops plugins until everything is as it should be. Must not be called from
    /// within a plugin.
    pub fn settle(&self, context: &'static Context) {
        let _busy = self.busy.lock().unwrap();
        self.settle_locked(context);
    }

    fn settle_locked(&self, context: &'static Context) {
        // Commands of the game can wait for this.
        let changing = context.bus.changing();
        self.offered.store(false, Ordering::Release);
        loop {
            self.take_scopes();
            // A service that a plugin had while it ran may be gone: whoever uses it stops, as
            // when the plugin had stopped.
            let left_alone = {
                let units = self.units.lock().unwrap();
                let plan = Plan(&units);
                let alone = |u: &&Unit| {
                    u.state == State::Running
                        && u.spec.uses.iter().any(|service| plan.provider(service).is_none())
                };
                units.iter().find(alone).map(|u| u.id)
            };
            if let Some(id) = left_alone {
                self.stop_tree(context, id);
                continue;
            }
            for unit in self.units.lock().unwrap().iter_mut() {
                if unit.gets_something_back(context) {
                    unit.state = State::Waiting;
                }
            }
            if self.displace(context) {
                continue;
            }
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
        // Before the others are told: what a plugin describes from here on, it tells itself, see
        // `describe_settings`.
        drop(changing);
        self.report(context);
        context.notify_settled();
    }

    fn running_as(&self, plugin: &Arc<Plugin>) -> Option<usize> {
        let units = self.units.lock().unwrap();
        units.iter().find(|u| u.run.as_ref().is_some_and(|p| Arc::ptr_eq(p, plugin))).map(|u| u.id)
    }

    /// Stops one of those that have lost what they have claimed. False if there are none.
    fn displace(&self, context: &'static Context) -> bool {
        for bus::Displaced { plugin, lost } in context.bus.displaced() {
            let Some(id) = self.running_as(&plugin) else { continue };
            if self.with(id, |u| u.spec.resident) {
                continue;
            }
            let dependents = Plan(&self.units.lock().unwrap()).tree(id);
            let culprit = lost.iter().find_map(|(what, by)| {
                let by = self.running_as(by).filter(|by| dependents.contains(by))?;
                Some((what, by))
            });
            if let Some((what, by)) = culprit {
                // It would stop itself that way, over and over again.
                let name = self.with(by, |u| u.spec.name.clone());
                let why = format!("it takes {what}, but needs '{}', which then stops", plugin.name);
                dprintf!("Plugins: WARNING: {name} is not used: {why}\n");
                self.stop_tree(context, by);
                self.with(by, |u| u.state = State::Failed);
                return true;
            }
            let why: Vec<_> =
                lost.iter().map(|(what, by)| format!("{what} belongs to '{}'", by.name)).collect();
            self.stop_tree(context, id);
            self.with(id, |u| {
                if u.state == State::Waiting {
                    u.state = State::Displaced(why.join(", "));
                    u.displaced_by = lost;
                }
            });
            return true;
        }
        false
    }

    fn take_scopes(&self) {
        for (owner, spec) in std::mem::take(&mut *self.scopes.lock().unwrap()) {
            // It may have stopped in the meantime.
            if let Some(parent) = self.running_as(&owner) {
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
        let live = match parent {
            Some(Parent::Scope(parent)) => {
                self.with(parent, |u| u.live.clone()).expect("the parent runs")
            }
            _ => Arc::new(Live::new(self.values(context, &spec))),
        };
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
        let provides = match parent {
            Some(Parent::Scope(parent)) => self.with(parent, |u| u.spec.provides.clone()),
            _ => spec.provides.clone(),
        };
        let ctx = make_ctx(&plugin, context, live.clone(), &spec, &provides);
        let hr = unsafe { (spec.init)(spec.init_data.get(), ctx) };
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
            // What it has declared to provide counts once it has opened it, see `Unit::has`.
            true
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
            u.live = Some(live);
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
        self.ask_loaders(context);
    }

    fn ask_loaders(&self, context: &'static Context) {
        let loaders = context.loaders.lock().unwrap().clone();
        for loader in loaders {
            let Some(parent) = self.running_as(&loader.plugin) else { continue };
            let files = std::mem::take(&mut *self.unknown.lock().unwrap());
            for file in files {
                match loader::load_hosted(&loader, &file) {
                    HostedLoad::Spec(spec) => {
                        _ = self.add_unit(*spec, Some(Parent::Loader(parent)))
                    }
                    HostedLoad::Ignored => {}
                    HostedLoad::Unknown => self.unknown.lock().unwrap().push(file),
                }
            }
        }
    }

    /// Stops a unit, and before that everything that depends on it.
    fn stop_tree(&self, context: &'static Context, id: usize) {
        let plugin = self.with(id, |u| {
            u.state = State::Waiting;
            u.live = None;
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
                                || u.spec.uses.iter().any(|s| {
                                    ours.provides.iter().any(|declared| offers(declared, s))
                                }))
                    })
                    .map(|u| u.id)
            };
            let Some(dependent) = dependent else { break };
            self.stop_tree(context, dependent);
        }
        let scope_stuck = self
            .units
            .lock()
            .unwrap()
            .iter()
            .any(|u| u.parent == Some(Parent::Scope(id)) && u.state == State::Stuck);
        if !context.bus.remove_plugin(&plugin) || scope_stuck {
            dprintf!("Plugins: WARNING: {} did not stop cleanly\n", plugin.file);
            self.with(id, |u| u.state = State::Stuck);
        }
        self.units.lock().unwrap().retain(|u| u.parent != Some(Parent::Scope(id)));
    }

    /// Stops and disables a running plugin whose handler hung past the timeout so it cannot keep
    /// blocking callers; a later config change or DLL replacement may start it again unless it
    /// failed to stop (`State::Stuck`).
    pub fn quarantine(&self, context: &'static Context, plugin: &Arc<Plugin>) {
        let _busy = self.busy.lock().unwrap();
        let _changing = context.bus.changing();
        let Some(mut id) = self.running_as(plugin) else {
            return;
        };
        let scope_parent = self.with(id, |u| match u.parent {
            Some(Parent::Scope(parent)) => Some(parent),
            _ => None,
        });
        if let Some(parent) = scope_parent {
            if !self.with(parent, |u| u.spec.resident) {
                id = parent;
            }
        }
        if self.with(id, |u| u.spec.resident) {
            return;
        }
        self.stop_tree(context, id);
        self.with(id, |u| {
            if u.state == State::Waiting {
                u.state = State::Failed;
            }
        });
        self.settle_locked(context);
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

    fn names(&self) -> BTreeSet<String> {
        let units = self.units.lock().unwrap();
        let top = units.iter().filter(|u| !matches!(u.parent, Some(Parent::Scope(_))));
        top.map(|u| u.spec.name.clone()).collect()
    }

    fn values(&self, context: &Context, spec: &Spec) -> config::Values {
        config::resolve(&spec.name, &spec.settings, &context.doc(), &self.names()).0
    }

    /// Follows the config: which plugins the user wants, how often, and with which settings. Then
    /// tells the user what is wrong with it.
    pub fn configure(&self, context: &'static Context) {
        self.configure_quietly(context);
        self.complain(context);
    }

    /// [`Self::configure`] for a config that may still change, so mistakes in it don't matter yet.
    pub fn configure_quietly(&self, context: &'static Context) {
        let _busy = self.busy.lock().unwrap();
        let _changing = context.bus.changing();
        self.configure_copies(context);
        let ids: Vec<usize> = {
            let units = self.units.lock().unwrap();
            let top = units.iter().filter(|u| !matches!(u.parent, Some(Parent::Scope(_))));
            top.map(|u| u.id).collect()
        };
        for id in ids {
            let (spec, state, live) =
                self.with(id, |u| (u.spec.clone(), u.state.clone(), u.live.clone()));
            match (loader::objection(context, &spec), state, live) {
                (Some(why), State::Running, _) if spec.resident => {
                    dprintf!("Plugins: {}: {why}, but that needs a restart of srs\n", spec.name);
                }
                (Some(why), state, _) => {
                    if state == State::Running {
                        self.stop_tree(context, id);
                        dprintf!("Plugins: {} has stopped\n", spec.name);
                    }
                    self.with(id, |u| u.state = State::Off(why));
                }
                (None, State::Off(_) | State::Failed, _) => {
                    self.with(id, |u| u.state = State::Waiting);
                }
                (None, State::Running, Some(live)) => {
                    let values = self.values(context, &spec);
                    if live.values() == values || self.update(id, &live, values) {
                        continue;
                    }
                    if spec.resident {
                        dprintf!("Plugins: {}: new settings need a restart of srs\n", spec.name);
                        continue;
                    }
                    dprintf!("Plugins: {} starts again with new settings\n", spec.name);
                    self.stop_tree(context, id);
                }
                _ => {}
            }
        }
        self.settle_locked(context);
    }

    /// Offers new settings to a running plugin. False if it does not take them.
    fn update(&self, id: usize, live: &Live, values: config::Values) -> bool {
        live.set_values(values);
        let Some(plugin) = self.with(id, |u| u.run.clone()) else { return false };
        let applied = plugin.enter().is_some_and(|_entered| live.update());
        if applied {
            dprintf!("Plugins: {} has new settings\n", plugin.name);
        }
        applied
    }

    /// Adds and removes instances as `use` says.
    fn configure_copies(&self, context: &'static Context) {
        let doc = context.doc();
        let mut wanted: Vec<(String, String)> = Vec::new();
        for key in doc.keys_with_prefix("") {
            let Some(name) = key.strip_suffix(".use").filter(|_| !config::is_core(key)) else {
                continue;
            };
            let plugin = doc.peek(key).and_then(|v| v.as_str()).unwrap_or_default();
            if plugin != name {
                wanted.push((name.to_string(), plugin.to_string()));
            }
        }
        let copies: Vec<(usize, String, String)> = {
            let units = self.units.lock().unwrap();
            let copies = units
                .iter()
                .filter_map(|u| Some((u.id, u.spec.name.clone(), u.spec.copy_of.clone()?)));
            copies.collect()
        };
        for (id, name, plugin) in copies {
            let pair = (name, plugin);
            match wanted.iter().position(|w| *w == pair) {
                Some(known) => _ = wanted.remove(known),
                None => {
                    self.stop_tree(context, id);
                    self.units.lock().unwrap().retain(|u| u.id != id);
                }
            }
        }
        for (name, plugin) in wanted {
            let original = {
                let units = self.units.lock().unwrap();
                let original = units.iter().find(|u| {
                    u.spec.name == plugin
                        && u.spec.copy_of.is_none()
                        && !matches!(u.parent, Some(Parent::Scope(_)))
                });
                original.map(|u| (u.spec.clone(), u.parent))
            };
            let why = match original {
                None => format!("there is no plugin called '{plugin}'"),
                Some((spec, _)) if spec.resident => format!("there can only be one '{plugin}'"),
                Some((spec, parent)) => {
                    // A service named after the plugin is its own rather than a role it plays, so each
                    // instance has one.
                    let provides = spec.provides.iter();
                    let provides =
                        provides.map(|s| if *s == plugin { name.clone() } else { s.clone() });
                    let copy = Spec {
                        name: name.clone(),
                        file: format!("{} ({name})", spec.file),
                        provides: provides.collect(),
                        copy_of: Some(plugin.clone()),
                        ..(*spec).clone()
                    };
                    self.add_unit(copy, parent);
                    continue;
                }
            };
            self.tell(format!("'{name}.use': {why}"));
        }
    }

    /// Reports mistakes in the config, each one once.
    pub fn complain(&self, context: &'static Context) {
        let (doc, names) = (context.doc(), self.names());
        for mistake in doc.unread() {
            self.tell(mistake);
        }
        let specs: Vec<Arc<Spec>> = {
            let units = self.units.lock().unwrap();
            let top = units.iter().filter(|u| !matches!(u.parent, Some(Parent::Scope(_))));
            top.map(|u| u.spec.clone()).collect()
        };
        for spec in specs {
            for mistake in config::resolve(&spec.name, &spec.settings, &doc, &names).1 {
                self.tell(mistake);
            }
        }
        for mistake in config::strays(&doc, &names) {
            self.tell(mistake);
        }
    }

    /// What each plugin, running or not, has said of its settings, what it has described while it
    /// runs, and the settings of its section that it has no use for: those to turn off, and
    /// those to remove, see `unused_settings`.
    fn said(&self) -> Vec<Said> {
        let units = self.units.lock().unwrap();
        let top = units.iter().filter(|u| !matches!(u.parent, Some(Parent::Scope(_))));
        top.map(|u| Said {
            spec: u.spec.clone(),
            described: u.live.as_ref().map_or_else(|| Arc::new([]) as _, |live| live.described()),
            refused: u.live.as_ref().map(|live| live.refused()).unwrap_or_default(),
        })
        .collect()
    }

    /// The settings that nothing uses, whether they are set or turned off (`TomlDoc::off`): no
    /// plugin that srs has, running or not, has said anything about them, or the plugin whose
    /// they are says that it has no use for them. What is turned off is in use again once a
    /// plugin names it, also while it runs.
    pub fn unused(&self, context: &Context) -> Vec<String> {
        let (doc, said) = (context.doc(), self.said());
        let registered: Vec<(&str, &[config::Setting])> =
            said.iter().map(|s| (s.spec.name.as_str(), &s.spec.settings[..])).collect();
        let named: Vec<(&str, Vec<config::Setting>)> = said
            .iter()
            .map(|s| (s.spec.name.as_str(), [&s.spec.settings[..], &s.described[..]].concat()))
            .collect();
        let named: Vec<(&str, &[config::Setting])> =
            named.iter().map(|(name, settings)| (*name, &settings[..])).collect();
        let set = doc.keys_with_prefix("").into_iter();
        let mut unused = config::unused(set, std::iter::empty(), &registered);
        let off = doc.off().keys().map(String::as_str);
        unused.extend(config::unused(std::iter::empty(), off, &named));
        let aside = said.iter().flat_map(|s| s.refused.0.iter().map(|key| s.full(key)));
        for key in aside.filter(|key| doc.peek(key).is_some()) {
            if !unused.contains(&key) {
                unused.push(key);
            }
        }
        unused
    }

    /// The settings that are to be removed from the config: the plugin whose they are says that
    /// they can be nothing to it.
    pub fn dropped(&self, context: &Context) -> Vec<String> {
        let (doc, said) = (context.doc(), self.said());
        let dropped = said.iter().flat_map(|s| s.refused.1.iter().map(|key| s.full(key)));
        dropped.filter(|key| doc.peek(key).is_some()).collect()
    }

    fn tell(&self, mistake: String) {
        if self.told.lock().unwrap().insert(mistake.clone()) {
            dprintf!("Config: WARNING: {mistake}\n");
        }
    }

    /// The settings of the plugin `name`, with defaults for those that are not in the config.
    pub fn settings_of(&self, context: &Context, name: &str) -> Option<config::Values> {
        let spec = {
            let units = self.units.lock().unwrap();
            units.iter().find(|u| u.spec.name == name)?.spec.clone()
        };
        Some(self.values(context, &spec))
    }

    /// What plugins say about their settings, for the config: those with defaults and the
    /// sections, with what users read about them in `lang`. Built-in plugins come first. Those of
    /// running plugins, and of those that are turned off: a plugin that is off until it is turned
    /// on would be nowhere in the file otherwise, and nobody would know that it is there.
    pub fn declared(&self, lang: &str) -> Vec<Declared> {
        let units = self.units.lock().unwrap();
        let listed = |u: &&Unit| match &u.state {
            State::Running => true,
            State::Off(why) => {
                why == loader::DISABLED && !matches!(u.parent, Some(Parent::Scope(_)))
            }
            _ => false,
        };
        let mut running: Vec<&Unit> = units.iter().filter(listed).collect();
        running.sort_by_key(|u| u.spec.order.external);
        let mut all = Vec::new();
        for unit in running {
            let spec = &unit.spec;
            // A `when` scope shares what its plugin has described while it runs.
            let described = match (&unit.live, unit.parent) {
                (Some(live), None | Some(Parent::Loader(_))) => live.described(),
                _ => Arc::new([]),
            };
            let settings = spec.settings.iter().chain(described.iter());
            for setting in settings.filter(|s| s.level != config::Level::Hidden) {
                let key = match setting.key.as_str() {
                    "" => spec.name.clone(),
                    key => format!("{}.{key}", spec.name),
                };
                let comment = config::comment(&setting.texts, setting.level, lang);
                match (&setting.default, setting.kind) {
                    (_, config::SECTION) => all.push(Declared::Section { table: key, comment }),
                    (Some(value), _) => {
                        all.push(Declared::Setting { key, value: value.clone(), comment })
                    }
                    (None, _) => {}
                }
            }
        }
        all
    }

    /// All plugins, running or not, by name.
    pub fn overview(&self, context: &Context) -> Vec<Overview> {
        let units = self.units.lock().unwrap();
        let top = units.iter().filter(|u| !matches!(u.parent, Some(Parent::Scope(_))));
        let mut all: Vec<Overview> = top
            .map(|unit| Overview {
                spec: unit.spec.clone(),
                described: unit.live.as_ref().map_or_else(|| Arc::new([]) as _, |l| l.described()),
                state: match unit.state {
                    State::Running => "running",
                    State::Waiting => "waiting",
                    State::Failed => "failed",
                    State::Stuck => "stuck",
                    State::Displaced(_) => "displaced",
                    State::Off(_) => "off",
                },
                why: Plan(&units).obstacle(unit).or_else(|| loader::objection(context, &unit.spec)),
            })
            .collect();
        all.sort_by(|a, b| a.spec.name.cmp(&b.spec.name));
        all
    }

    /// Lets everything clean up before srs ends. What plugins have said of their settings goes
    /// with them, which says nothing about the config: nobody is told (`describe_settings`).
    pub fn stop_all(&self, context: &'static Context) {
        let _busy = self.busy.lock().unwrap();
        let _changing = context.bus.changing();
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

    /// The DLLs of plugins, each once, with the place of its plugins.
    pub fn sources(&self) -> Vec<(loader::Source, PluginOrder)> {
        let units = self.units.lock().unwrap();
        let mut all: Vec<(loader::Source, PluginOrder)> = Vec::new();
        for unit in units.iter().filter(|u| u.parent.is_none()) {
            if let Some(source) = &unit.spec.source {
                if !all.iter().any(|(s, _)| s.path == source.path) {
                    all.push((source.clone(), unit.spec.order));
                }
            }
        }
        all
    }

    /// The plugins from DLLs that say where their updates are, each DLL once, whether they run or
    /// not, and after them those that srs does not load: an update may be one that it does.
    pub fn updatable(&self) -> Vec<Updatable> {
        let units = self.units.lock().unwrap();
        let mut all: Vec<Updatable> = Vec::new();
        for unit in units.iter().filter(|u| u.parent.is_none() && u.spec.copy_of.is_none()) {
            let spec = &unit.spec;
            let Some(source) = spec.source.as_ref().filter(|_| !spec.update_url.is_empty()) else {
                continue;
            };
            if !all.iter().any(|u| u.path == source.path) {
                all.push(Updatable {
                    name: spec.name.clone(),
                    version: spec.version.clone(),
                    url: spec.update_url.clone(),
                    path: source.path.clone(),
                    unused: false,
                });
            }
        }
        drop(units);
        for plugin in self.unknown.lock().unwrap().iter().filter_map(Unknown::updatable) {
            // Its name is what its settings and the user call it: one of each.
            if !all.iter().any(|u| u.name == plugin.name || u.path == plugin.path) {
                all.push(plugin);
            }
        }
        all
    }

    /// The DLL at `path` has changed to `stamp`, but cannot be used: it is not tried again until
    /// it changes once more.
    pub fn seen(&self, path: &Path, stamp: loader::Stamp) {
        for unit in self.units.lock().unwrap().iter_mut() {
            if let Some(source) = unit.spec.source.as_ref().filter(|s| s.path == path) {
                let source = Some(loader::Source { path: source.path.clone(), stamp });
                unit.spec = Arc::new(Spec { source, ..(*unit.spec).clone() });
            }
        }
    }

    /// The DLL at `path` has changed, and `new` has been loaded from it: what runs of the old one
    /// stops, and the new one takes its place, with as many instances.
    pub fn replace(&self, context: &'static Context, path: &Path, new: Spec) {
        let _busy = self.busy.lock().unwrap();
        let _changing = context.bus.changing();
        let ids: Vec<usize> = {
            let units = self.units.lock().unwrap();
            let from = |u: &&Unit| {
                u.parent.is_none() && u.spec.source.as_ref().is_some_and(|s| s.path == path)
            };
            units.iter().filter(from).map(|u| u.id).collect()
        };
        dprintf!("Plugins: {} has changed\n", new.file);
        for id in ids {
            let (old, state) = self.with(id, |u| (u.spec.clone(), u.state.clone()));
            if old.resident && state == State::Running {
                dprintf!("Plugins: {}: the new one needs a restart of srs\n", old.name);
                let source = new.source.clone();
                self.with(id, |u| u.spec = Arc::new(Spec { source, ..(*old).clone() }));
                continue;
            }
            if state == State::Running {
                self.stop_tree(context, id);
            }
            if self.with(id, |u| u.state == State::Stuck) {
                dprintf!(
                    "Plugins: {}: the old one did not stop, so the new one does not start\n",
                    old.name
                );
                continue;
            }
            let spec = match &old.copy_of {
                None => new.clone(),
                // As `use` has made it, see `configure_copies`.
                Some(plugin) => Spec {
                    name: old.name.clone(),
                    file: old.file.clone(),
                    provides: new
                        .provides
                        .iter()
                        .map(|s| if s == plugin { old.name.clone() } else { s.clone() })
                        .collect(),
                    copy_of: old.copy_of.clone(),
                    ..new.clone()
                },
            };
            self.with(id, |u| {
                u.spec = Arc::new(spec);
                if u.state == State::Failed {
                    u.state = State::Waiting;
                }
            });
        }
        self.settle_locked(context);
    }

    /// Names of those that don't run.
    pub fn idle(&self) -> Vec<String> {
        let units = self.units.lock().unwrap();
        let top = units.iter().filter(|u| !matches!(u.parent, Some(Parent::Scope(_))));
        top.filter(|u| u.state != State::Running).map(|u| u.spec.name.clone()).collect()
    }
}

/// How long a file has to stay as it is before it is taken: whoever writes it may do so in several
/// steps.
const QUIET: Duration = Duration::from_millis(300);

/// How long until a folder that cannot be watched, such as one that is not there, is tried again.
const NO_FOLDER: Duration = Duration::from_secs(1);

/// Runs `changed` whenever Windows says that a file in `dir` has changed, and once at first. As
/// long as it returns true, something is not settled yet: it runs again after [`QUIET`].
fn follow(dir: PathBuf, mut changed: impl FnMut() -> bool + Send + 'static) {
    std::thread::spawn(move || loop {
        let Some(changes) = Changes::of(&dir) else {
            std::thread::sleep(NO_FOLDER);
            continue;
        };
        let mut again = true;
        loop {
            if !again && changes.wait(None).is_none() {
                break;
            }
            again = changed();
            if again {
                std::thread::sleep(QUIET);
            }
        }
    });
}

/// Follows changes of the config and of the plugins folder, which had `files` when srs looked at
/// it, on threads of their own, as long as srs runs. Windows tells when files change.
pub fn watch(context: &'static Context, path: PathBuf, folder: PathBuf, files: Vec<PathBuf>) {
    let path = std::path::absolute(&path).unwrap_or(path);
    let mut last = loader::stamp(&path);
    if let Some(dir) = path.parent().map(Path::to_path_buf) {
        // The stamp of the config as it was a moment ago, while it may still be written.
        let mut written = None;
        follow(dir, move || {
            let now = loader::stamp(&path);
            if now == last {
                written = None;
                return false;
            }
            // Editors may write in several steps.
            if written != Some(now) {
                written = Some(now);
                return true;
            }
            (last, written) = (now, None);
            if config::reload(context, &path) {
                context.instances.configure(context);
            }
            false
        });
    }
    // Plugins that have to start or stop because of what others have done: the bus tells when who
    // has what changes, and `when` when a plugin wants something to run later.
    let claims = context.bus.claims();
    let _ = context.instances.wake.set(claims.clone());
    std::thread::spawn(move || {
        let mut seen = claims.seq();
        loop {
            if context.instances.needs_to_settle(context) {
                context.instances.settle(context);
            }
            seen = claims.wait_changed(seen, Duration::from_secs(3600));
        }
    });
    // Plugin DLLs, which may be replaced, and files that come into the folder.
    let mut known: BTreeMap<PathBuf, loader::Stamp> = BTreeMap::new();
    // Those that were no use as they were: they may have been half written.
    let mut useless: BTreeSet<PathBuf> = BTreeSet::new();
    // Files that have changed, as they were a moment ago, while they may still be written.
    let mut written: BTreeMap<PathBuf, loader::Stamp> = BTreeMap::new();
    let mut count = files.len();
    for file in files {
        let stamp = loader::stamp(&file);
        known.insert(file, stamp);
    }
    let dir = folder.clone();
    follow(dir, move || {
        // Whether `file`, which is `now`, has been so for a while.
        let mut quiet = |file: &Path, now: loader::Stamp| {
            let is = written.get(file) == Some(&now);
            match is {
                true => written.remove(file),
                false => written.insert(file.to_path_buf(), now),
            };
            is
        };
        let mut again = false;
        for file in loader::files(&folder) {
            let now = loader::stamp(&file);
            let new = !known.contains_key(&file);
            if !(new || (useless.contains(&file) && known.get(&file) != Some(&now))) {
                continue;
            }
            if !quiet(&file, now) {
                again = true;
                continue;
            }
            known.insert(file.clone(), now);
            let name = file.file_name().unwrap_or_default().to_string_lossy().into_owned();
            if new {
                dprintf!("Plugins: {name} has come\n");
                count += 1;
            }
            match loader::look(file.clone(), count - 1) {
                Ok((plugins, unknown)) => {
                    useless.remove(&file);
                    context.instances.arrive(context, plugins, unknown);
                }
                Err(why) => {
                    dprintf!("Plugins: {name} is not used: {why}\n");
                    useless.insert(file);
                }
            }
        }
        for (source, order) in context.instances.sources() {
            let now = loader::stamp(&source.path);
            if now.is_none() || now == source.stamp {
                continue;
            }
            // Linkers may write in several steps, too.
            if !quiet(&source.path, now) {
                again = true;
                continue;
            }
            if loader::deferred(&source.path, now) {
                let file = source.path.display();
                dprintf!("Plugins: {file} has been replaced; it is used when srs starts again\n");
                context.instances.seen(&source.path, now);
                continue;
            }
            match loader::load_native(&source.path, order) {
                Ok(new) => context.instances.replace(context, &source.path, new),
                Err(why) => {
                    let file = source.path.display();
                    dprintf!("Plugins: {file} has changed, but is not used: {why}\n");
                    context.instances.seen(&source.path, now);
                }
            }
        }
        again
    });
}

#[cfg(test)]
mod tests {
    use crate::host::test::TestDevices as _;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::time::Duration;

    use srs_plugin::command::{serve_mux, Commands, Dispatcher, Handlers, Request};
    use srs_plugin::device::{RawDevice, Transport};
    use srs_plugin::{config, Ctx, Flow, Interface, Registrar, Result, Update};

    use super::*;
    use crate::host::test::TestBus;
    use crate::loader::{builtin_spec, Host};

    impl Instances {
        /// What `enable` in the config does.
        pub fn switch(&self, context: &'static Context, name: &str, on: bool) {
            let _busy = self.busy.lock().unwrap();
            let id = self.units.lock().unwrap().iter().find(|u| u.spec.name == name).unwrap().id;
            if !on {
                self.stop_tree(context, id);
            }
            let state = if on { State::Waiting } else { State::Off(loader::DISABLED.into()) };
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
            let list = |services: &str| -> Vec<String> {
                services.split_whitespace().map(String::from).collect()
            };
            let (provides, uses) = (list(provides), list(uses));
            provides.iter().for_each(|s| _ = reg.provides(s));
            uses.iter().for_each(|s| _ = reg.uses(s));
            reg.on_init(move |ctx| {
                for svc in &provides {
                    ctx.provide(svc)?;
                }
                for svc in &uses {
                    ctx.service(svc)?;
                }
                Ok(())
            });
        });
    }

    /// What is registered, and by whom.
    fn registrations(context: &Context) -> Vec<(String, String)> {
        let mut all: Vec<_> = context
            .bus
            .registrations()
            .into_iter()
            .map(|(what, p)| (what, p.name.clone()))
            .collect();
        all.sort();
        all
    }

    /// What is registered once every plugin has handled what was posted to it, and what that
    /// posted in turn: no round of that changes it any more. Without who has asked for answers to
    /// be made again: whoever did is a source of that state from then on, and whether anybody had
    /// to while plugins start is up to which thread comes first.
    fn settled(context: &Context) -> Vec<(String, String)> {
        let registrations = |context| {
            let mut all = registrations(context);
            all.retain(|(what, _)| !what.ends_with(".refresh"));
            all
        };
        let mut before = registrations(context);
        for _ in 0..20 {
            for name in context.instances.running() {
                if let Some(plugin) = context.bus.find_plugin(&name) {
                    plugin.flush();
                }
            }
            let now = registrations(context);
            if now == before {
                return now;
            }
            before = now;
        }
        panic!("what is registered does not settle: {before:?}");
    }

    #[test]
    fn built_in_plugins_leave_nothing_behind_and_come_back() {
        let dir = std::env::temp_dir().join(format!("srs_instances_{}", std::process::id()));
        std::fs::create_dir_all(dir.join("plugins")).unwrap();
        std::env::set_var("SRS_PLUGINS", dir.join("plugins"));
        for game_id in ["SDEZ", "SDDT", "SDHD", "SDBT"] {
            let config = dir.join("srs.toml");
            // A port of its own: other tests have plugins listen as well, and http has to start.
            let text =
                format!("[srs.platform]\ngame_id = '{game_id}'\n[http]\nlisten = '127.0.0.1:0'\n");
            std::fs::write(&config, text).unwrap();
            let bus: &'static bus::Bus = Box::leak(Box::default());
            let host = Host::new(bus, crate::Core { config: config.clone(), ..Default::default() });
            host.start();
            let context = host.context();
            let before = settled(context);
            let names = context.instances.running();
            assert!(
                names.len() >= 12 && before.iter().any(|(what, _)| what == "raw.nfc.nfc"),
                "{names:?}"
            );
            // The plugin of the game says which files of it are for amdaemon.
            let files = context.bus.service("amdaemon").and_then(|amdaemon| {
                let states = amdaemon.states();
                let (_, files) = states.iter().find(|(name, _)| name == "files")?;
                Some(String::from_utf8_lossy(&files.value_bytes()?).into_owned())
            });
            let files = files.unwrap_or_default();
            let files: Vec<&str> = files.lines().collect();
            let common = ["config_common.json", "config_server.json", "config_client.json"];
            match game_id {
                "SDHD" => assert_eq!(
                    files,
                    [&common[..], &["config_cvt.json", "config_sp.json"]].concat()
                ),
                "SDBT" => assert_eq!(files, [""; 0]),
                _ => assert_eq!(files, common),
            }
            for name in &names {
                context.instances.switch(context, name, false);
                let left = context.instances.running();
                assert!(!left.contains(name));
                let mut owners = registrations(context).into_iter().map(|(_, owner)| owner);
                assert!(owners.all(|owner| left.contains(&owner)), "{name}");
                context.instances.switch(context, name, true);
                assert_eq!(context.instances.running(), names, "{name}");
                assert_eq!(settled(context), before, "{name}");
            }
            context.instances.stop_all(context);
            assert_eq!(registrations(context), []);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_new_dll_takes_the_place_of_the_old_one_with_as_many_instances() {
        let c = context();
        let log = Arc::new(Mutex::new(Vec::new()));
        let path = std::path::PathBuf::from(r"C:\plugins\p.dll");
        let spec = |version: &'static str| {
            let log = log.clone();
            let mut spec = builtin_spec(move |reg| {
                reg.name("p").provides("p");
                reg.on_init(move |ctx| {
                    ctx.provide("p")?;
                    let (log, name) = (log.clone(), ctx.name().to_string());
                    log.lock().unwrap().push(format!("{name} {version} starts"));
                    ctx.on_stop(move || {
                        log.lock().unwrap().push(format!("{name} {version} stops"))
                    });
                    Ok(())
                });
            });
            spec.order = PluginOrder::external(0, 0);
            spec.file = "p.dll".into();
            spec.source = Some(loader::Source { path: path.clone(), stamp: None });
            spec
        };
        let add_one = |c: &'static Context| {
            // Uses `p`, so it has to stop and start again, too.
            add(c, None, |reg| {
                reg.name("user").uses("p");
                reg.on_init(|ctx| ctx.service("p").map(|_| ()));
            });
        };
        c.instances.add([spec("1")]);
        add_one(c);
        c.set_doc(Arc::new(winhook::toml::TomlDoc::parse("[second]\nuse = 'p'\n")));
        c.instances.configure(c);
        assert_eq!(c.instances.running(), ["p", "second", "user"]);
        log.lock().unwrap().sort();
        assert_eq!(*log.lock().unwrap(), ["p 1 starts", "second 1 starts"]);
        log.lock().unwrap().clear();

        c.instances.replace(c, &path, spec("2"));
        assert_eq!(c.instances.running(), ["p", "second", "user"]);
        let mut happened = std::mem::take(&mut *log.lock().unwrap());
        happened.sort();
        assert_eq!(happened, ["p 1 stops", "p 2 starts", "second 1 stops", "second 2 starts"]);
        assert_eq!(c.bus.service_provider("second").as_deref(), Some("second"));
        assert_eq!(c.instances.sources().len(), 1, "one DLL");
        c.instances.stop_all(c);
    }

    #[test]
    fn dependents_stop_first_and_can_still_use_the_service() {
        let c = context();
        let log = Arc::new(Mutex::new(Vec::new()));
        add(c, None, |reg| {
            reg.name("base").provides("svc");
            reg.on_init(|ctx| {
                ctx.provide("svc")?.state("bye", srs_plugin::MergeMode::Highest).map(|_| ())
            });
        });
        for (name, uses) in [("middle", "svc"), ("top", "middle"), ("other", "svc")] {
            let seen = log.clone();
            add(c, None, |reg| {
                reg.name(name).provides(name).uses("svc").uses(uses);
                reg.on_init(move |ctx| {
                    ctx.provide(name)?;
                    let (svc, seen) = (ctx.service("svc")?, seen.clone());
                    ctx.on_stop(move || {
                        if svc.has("bye") {
                            seen.lock().unwrap().push(name.to_string());
                        }
                    });
                    Ok(())
                });
            });
        }
        let take = || std::mem::take(&mut *log.lock().unwrap());
        c.instances.settle(c);
        assert_eq!(c.instances.running(), ["base", "middle", "other", "top"]);
        c.instances.switch(c, "middle", false);
        assert_eq!(
            (take(), c.instances.running()),
            (vec!["top".into(), "middle".into()], vec!["base".into(), "other".into()])
        );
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
            reg.name("user").uses("nfc");
            reg.on_init(move |ctx| {
                count.fetch_add(1, Ordering::Relaxed);
                ctx.service("nfc").map(|_| ())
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
        // Does not open what it has declared: it may do so later, and until then another has it.
        add(c, Some(1), |reg| {
            reg.name("liar");
            reg.provides("reader");
            reg.on_init(|_| Ok(()));
        });
        let count = tries.clone();
        add(c, Some(2), |reg| {
            reg.name("broken").provides("vfd").uses("reader");
            reg.on_init(move |ctx| {
                ctx.provide("vfd")?;
                ctx.service("reader")?;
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
        assert_eq!(c.instances.running(), ["liar", "nfc", "reader", "vfd"]);
        assert_eq!(tries.load(Ordering::Relaxed), 1);
        // What it uses has changed, so it is worth another try.
        c.instances.switch(c, "reader", false);
        c.instances.switch(c, "reader", true);
        assert_eq!(tries.load(Ordering::Relaxed), 2);
        assert_eq!(c.instances.running(), ["liar", "nfc", "reader", "vfd"]);
        c.instances.stop_all(c);
        assert_eq!(registrations(c), []);
    }

    #[test]
    fn parts_come_and_go_with_their_services() {
        let c = context();
        let log = Arc::new(Mutex::new(Vec::new()));
        for name in ["one", "two"] {
            add(c, None, |reg| {
                reg.name(name).provides(name);
                reg.on_init(move |ctx| {
                    ctx.provide(name)?.state("event", srs_plugin::MergeMode::Latest).map(|_| ())
                });
            });
        }
        let events = log.clone();
        add(c, None, |reg| {
            reg.name("user").resident();
            reg.on_init(move |ctx| {
                let part = |what: &'static str| {
                    let events = events.clone();
                    move |ctx: Ctx, svc: Interface| -> Result<()> {
                        assert_eq!(ctx.name(), "user");
                        events.lock().unwrap().push(format!("+{what}"));
                        let gone = events.clone();
                        ctx.on_stop(move || gone.lock().unwrap().push(format!("-{what}")));
                        svc.state("event")?.subscribe(false, |_| {})?;
                        Ok(())
                    }
                };
                let (one, two, inner) = (part("one"), part("two"), part("inner"));
                let inner = Arc::new(inner);
                ctx.when_service("one", one)?;
                ctx.when_service("two", move |ctx, svc| {
                    two(ctx, svc)?;
                    let inner = inner.clone();
                    ctx.when_service("one", move |ctx, svc| inner(ctx, svc))
                })?;
                Ok(())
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
    fn what_a_part_returns_is_there_as_long_as_its_service() {
        let c = context();
        add(c, None, |reg| {
            reg.name("one").provides("one");
            reg.on_init(|ctx| {
                ctx.provide("one")?.state("state", srs_plugin::MergeMode::Highest).map(|_| ())
            });
        });
        let (tx, rx) = std::sync::mpsc::channel();
        let tx = Mutex::new(tx);
        add(c, None, |reg| {
            reg.name("user").resident();
            reg.on_init(move |ctx| {
                let state =
                    ctx.when_service("one", |_, svc| Ok((svc.state("state")?, Arc::new(()))))?;
                let broken = ctx.when_service("one", |_, _| {
                    Err::<(), _>("broken".parse::<u8>().unwrap_err().into())
                })?;
                assert!(state.get().is_none());
                Ok(tx.lock().unwrap().send((state, broken))?)
            });
        });
        c.instances.settle(c);
        let (state, broken) = rx.recv().unwrap();
        let (value, kept) = state.get().unwrap();
        assert!(value.set(&[1]) > 0);
        assert!(broken.get().is_none());
        c.instances.switch(c, "one", false);
        assert!(state.get().is_none());
        assert_eq!(Arc::strong_count(&kept), 1);
        c.instances.switch(c, "one", true);
        assert!(state.get().unwrap().0.set(&[1]) > 0);
        c.instances.stop_all(c);
        assert!(state.get().is_none());
    }

    #[test]
    fn plugins_start_and_stop_a_thousand_times_under_load() {
        let c = context();
        let t = TestBus { bus: c.bus, context: c };
        // Its services are taken from the bus, so the plan has to know about it, too.
        let (tx, rx) = std::sync::mpsc::channel();
        let tx = Mutex::new(tx);
        add(c, None, |reg| {
            reg.name("base").provides("svc").provides("commands");
            reg.on_init(move |ctx| {
                let commands = Dispatcher::provide(ctx, "commands", &[])?;
                Ok(tx.lock().unwrap().send((ctx.provide("svc")?, commands))?)
            });
        });
        c.instances.settle(c);
        let (svc, commands) = rx.recv().unwrap();
        let (hook, event) =
            (svc.hook("hook").unwrap(), svc.state("event", srs_plugin::MergeMode::Latest).unwrap());
        let state = svc.state("state", srs_plugin::MergeMode::Highest).unwrap();
        t.bus.test_device_with("dev", bus::Transport::Ioctl { path: "x".into() });

        struct Echo(Arc<()>);
        impl RawDevice for Echo {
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
            reg.name("restless").uses("svc").uses("commands");
            let (sentinel, calls) = (sentinel.clone(), calls.clone());
            reg.on_init(move |ctx| {
                let count = |i: usize| {
                    let (held, calls) = (sentinel.clone(), calls.clone());
                    move || {
                        assert!(Arc::strong_count(&held) > 1);
                        calls[i].fetch_add(1, Ordering::Relaxed);
                    }
                };
                let svc = ctx.service("svc")?;
                let (called, seen, answered, ran) = (count(0), count(1), count(2), count(3));
                let state = svc.state("state")?;
                let hook_state = state.clone();
                svc.on_hook("hook", move |h| {
                    called();
                    h.set(&[2]);
                    hook_state.set(&[3]);
                    Flow::Stop
                })?;
                svc.state("event")?.subscribe(false, move |u| {
                    if u.data.is_some() {
                        seen();
                    }
                })?;
                Commands::new(ctx.service("commands")?)?.claim(move |cmd| {
                    answered();
                    cmd.reply(&[4]);
                    Flow::Stop
                })?;
                ctx.register_transport("dev", &Transport::Ioctl { path: "x".into() })?
                    .claim(Echo(sentinel.clone()))?;
                ctx.spawn("busy", move |stop| {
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
        let (dev, reads, ev) = (t.bus.find_device("dev").unwrap(), calls.clone(), event.clone());
        let threads = [
            load(Box::new(move || {
                let (outcome, data) = hook.run(&[1]);
                assert_eq!(data, if outcome.stopped_by.is_some() { vec![2] } else { vec![] });
            })),
            load(Box::new(move || {
                ev.set(&[1]);
                std::thread::sleep(Duration::from_micros(50));
            })),
            load(Box::new(move || {
                let mut out = [0];
                let result = commands.dispatch(0, 1, &[], &mut out, 0, true);
                assert_eq!(out[0], if result.answered { 4 } else { 0 });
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
            // Mostly stop it while it is hardly running, but let events arrive now and then. They
            // arrive later, and timers of Windows may only tick every 15 ms, so wait for one.
            match i % 10 {
                0 => {
                    let seen = || calls[1].load(Ordering::Relaxed);
                    let (before, until) =
                        (seen(), std::time::Instant::now() + Duration::from_secs(1));
                    event.set(&[1]);
                    while seen() == before && std::time::Instant::now() < until {
                        std::thread::sleep(Duration::from_millis(1));
                    }
                }
                _ => std::thread::yield_now(),
            }
            c.instances.switch(c, "restless", false);
            assert!(state.value(|v| v.is_none()));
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

    /// The device `x` with all that usually belongs to it. Answers are the name of who gave them.
    mod layers {
        use super::*;

        pub struct Ioctls(Dispatcher);
        impl RawDevice for Ioctls {
            fn on_write(&self, _: &[u8]) -> i32 {
                0
            }
            fn on_read(&self, _: &mut [u8]) -> std::result::Result<usize, i32> {
                Ok(0)
            }
            fn on_ioctl(
                &self,
                code: u32,
                data: &[u8],
                out: &mut [u8],
            ) -> Option<std::result::Result<usize, i32>> {
                let answer = self.0.dispatch(0, code, data, out, 0, true);
                answer.answered.then_some(Ok(answer.len))
            }
        }

        pub fn parse(ctx: Ctx) -> Result<()> {
            let commands = Dispatcher::provide(ctx, "frame.x", &[])?;
            ctx.register_transport("x", &Transport::Ioctl { path: "x".into() })?
                .claim(Ioctls(commands))
        }

        pub fn multiplex(ctx: Ctx) -> Result<()> {
            serve_mux(ctx, "mux.x", Commands::new(ctx.service("frame.x")?)?)
        }

        pub fn answer(ctx: Ctx) -> impl Fn(&mut Request<'_>) -> Flow {
            move |cmd| {
                cmd.reply(ctx.name().as_bytes());
                Flow::Stop
            }
        }

        pub fn context() -> &'static Context {
            let c = super::context();
            c.bus.test_device_with("x", bus::Transport::Ioctl { path: "x".into() });
            add(c, None, |reg| {
                reg.name("frame.x").provides("frame.x").on_init(parse);
            });
            add(c, None, |reg| {
                reg.name("mux.x").provides("mux.x").uses("frame.x").on_init(multiplex);
            });
            add(c, None, |reg| {
                reg.name("emulate.x").provides("x").uses("mux.x").on_init(|ctx| {
                    let _ = ctx.provide("x")?.state("state", srs_plugin::MergeMode::Highest)?;
                    Handlers::new(ctx.service("mux.x")?)?.on_command(answer(ctx))
                });
            });
            add(c, Some(0), |reg| {
                reg.name("user").uses("x").on_init(|_| Ok(()));
            });
            c.instances.settle(c);
            c
        }

        /// What the game gets to hear.
        pub fn ask(c: &Context, data: &[u8]) -> String {
            let mut out = [0; 32];
            let raw = c.bus.find_device("x").unwrap().raw().expect("somebody has the device");
            let n = raw.on_ioctl(1, data, &mut out).unwrap_or(0);
            String::from_utf8_lossy(&out[..n]).into_owned()
        }
    }

    #[test]
    fn plugins_can_take_the_place_of_any_layer() {
        let c = layers::context();
        let running = || c.instances.running().join(" ");
        let all = "emulate.x frame.x mux.x user";
        assert_eq!((running().as_str(), layers::ask(c, &[]).as_str()), (all, "emulate.x"));

        // Side by side with the built-in one, which gets what the other does not want
        add(c, Some(1), |reg| {
            reg.name("beside").uses("mux.x").on_init(|ctx| {
                let answer = layers::answer(ctx);
                Handlers::new(ctx.service("mux.x")?)?.on_command(move |cmd| match cmd.data {
                    b"mine" => answer(cmd),
                    _ => Flow::Continue,
                })
            });
        });
        c.instances.settle(c);
        assert_eq!(
            (layers::ask(c, b"mine"), layers::ask(c, b"")),
            ("beside".into(), "emulate.x".into())
        );
        c.instances.switch(c, "emulate.x", false);
        assert_eq!(running(), "beside frame.x mux.x");
        assert_eq!((layers::ask(c, b"mine"), layers::ask(c, b"")), ("beside".into(), "".into()));
        c.instances.switch(c, "emulate.x", true);
        c.instances.switch(c, "beside", false);
        assert_eq!((running().as_str(), layers::ask(c, &[]).as_str()), (all, "emulate.x"));

        // All commands for itself
        add(c, Some(2), |reg| {
            reg.name("greedy")
                .uses("frame.x")
                .on_init(|ctx| Commands::new(ctx.service("frame.x")?)?.claim(layers::answer(ctx)));
        });
        c.instances.settle(c);
        assert_eq!(
            (running().as_str(), layers::ask(c, &[]).as_str()),
            ("frame.x greedy", "greedy")
        );
        let why = |name: &str| {
            let units = c.instances.units.lock().unwrap();
            units.iter().find(|u| u.spec.name == name).unwrap().told.clone().unwrap_or_default()
        };
        assert_eq!(why("mux.x"), "commands of 'frame.x' belongs to 'greedy'");
        assert_eq!(why("emulate.x"), "it needs service 'mux.x', which is not running");
        c.instances.switch(c, "greedy", false);
        assert_eq!((running().as_str(), layers::ask(c, &[]).as_str()), (all, "emulate.x"));

        // Another multiplexer, for those that need one
        add(c, Some(3), |reg| {
            reg.name("other_mux").provides("mux.x").uses("frame.x").on_init(layers::multiplex);
        });
        c.instances.settle(c);
        assert_eq!(running(), "emulate.x frame.x other_mux user");
        assert_eq!(layers::ask(c, &[]), "emulate.x");
        c.instances.switch(c, "other_mux", false);

        // The device for itself
        struct Raw;
        impl RawDevice for Raw {
            fn on_write(&self, _: &[u8]) -> i32 {
                0
            }
            fn on_read(&self, _: &mut [u8]) -> std::result::Result<usize, i32> {
                Ok(0)
            }
            fn on_ioctl(
                &self,
                _: u32,
                _: &[u8],
                out: &mut [u8],
            ) -> Option<std::result::Result<usize, i32>> {
                out[..3].copy_from_slice(b"raw");
                Some(Ok(3))
            }
        }
        add(c, Some(4), |reg| {
            reg.name("raw").on_init(|ctx| {
                ctx.register_transport("x", &Transport::Ioctl { path: "x".into() })?.claim(Raw)
            });
        });
        c.instances.settle(c);
        assert_eq!((running().as_str(), layers::ask(c, &[]).as_str()), ("raw", "raw"));
        assert_eq!(why("frame.x"), "x of 'raw.x' belongs to 'raw'");
        c.instances.switch(c, "raw", false);

        // Another parser, for all others
        add(c, Some(5), |reg| {
            reg.name("other_frame").provides("frame.x").on_init(layers::parse);
        });
        c.instances.settle(c);
        assert_eq!(running(), "emulate.x mux.x other_frame user");
        assert_eq!(layers::ask(c, &[]), "emulate.x");
        c.instances.switch(c, "other_frame", false);
        assert_eq!((running().as_str(), layers::ask(c, &[]).as_str()), (all, "emulate.x"));
        c.instances.stop_all(c);
        // The device of the test is of a plugin that is none of these.
        let left = [("svc.raw.x".to_string(), "devices.x".to_string())];
        assert_eq!(registrations(c), left);
    }

    #[test]
    fn nobody_can_saw_off_the_branch_they_sit_on() {
        let c = layers::context();
        add(c, Some(6), |reg| {
            reg.name("silly")
                .uses("frame.x")
                .uses("mux.x")
                .on_init(|ctx| Commands::new(ctx.service("frame.x")?)?.claim(layers::answer(ctx)));
        });
        c.instances.settle(c);
        assert_eq!(c.instances.running(), ["emulate.x", "frame.x", "mux.x", "user"]);
        assert_eq!(layers::ask(c, &[]), "emulate.x");
    }

    #[test]
    fn handles_are_harmless_after_the_end() {
        let t = TestBus::new("", "a = 1");
        let (_, base) = t.plugin_with("base", &["svc"], &[]);
        let svc = base.provide("svc").unwrap();
        let own = (
            svc.state("state", srs_plugin::MergeMode::Highest).unwrap(),
            svc.hook("hook").unwrap(),
        );
        let (plugin, ctx) = t.plugin_with("gone", &["own", "later"], &["svc"]);
        let own_hook = ctx.provide("own").unwrap().hook("h").unwrap();
        own_hook.attach(|_| Flow::Stop).unwrap();
        assert_eq!(own_hook.run(&[1]).0.stopped_by, Some(ctx.id()));
        let svc = ctx.service("svc").unwrap();
        let (state, hook) = (svc.state("state").unwrap(), svc.hook("hook").unwrap());
        assert!(state.set(&[1]) > 0);
        assert!(t.bus.remove_plugin(&plugin));

        own.0.value(|v| assert!(v.is_none(), "the value should be gone"));
        assert_eq!(state.set(&[1]), 0);
        state.release();
        state.value(|v| assert!(v.is_none(), "nothing to see"));
        assert!(hook.attach(|_| Flow::Stop).is_err() && own.1.is_empty());
        assert!(own_hook.attach(|_| Flow::Stop).is_err());
        assert_eq!(own_hook.run(&[1]).0.stopped_by, None);
        assert_eq!(own_hook.detach_stuck(Duration::ZERO), None);
        assert!(
            svc.state("state").is_err() && svc.state_as("x", "lbl").is_err() && !svc.has("state")
        );
        assert!(ctx.service("svc").is_err());
        assert!(ctx.provide("later").is_err());
        assert_eq!((ctx.name(), ctx.game_id()), ("gone", ""));
        let (tx, rx) = std::sync::mpsc::channel();
        ctx.on_stop(move || tx.send(()).unwrap());
        assert!(rx.try_recv().is_ok(), "there is nothing to wait for any more");
        ctx.spawn("late", |stop| while stop.sleep(Duration::from_secs(1)) {}).unwrap();
    }

    config! {
        #[name(en = "Tunable", zh = "可调")]
        struct Settings {
            #[name(en = "Level", zh = "等级")]
            #[doc(en = "Can change")]
            level: u8 = 1,
            #[doc(en = "Cannot", ja = "
                できない
            ")]
            #[advanced]
            port: String = "COM5",
            tags: Vec<String> = ["a", "b"],
            #[hidden]
            secret: bool = false,
            note: Option<String>,
        }
    }

    static LOG: Mutex<Vec<String>> = Mutex::new(Vec::new());

    struct Tunable {
        name: &'static str,
        port: String,
    }

    impl Drop for Tunable {
        fn drop(&mut self) {
            LOG.lock().unwrap().push(format!("{} gone", self.name));
        }
    }

    impl srs_plugin::Plugin for Tunable {
        const NAME: &'static str = "tunable";
        const PROVIDES: &'static [&'static str] = &["tunable"];
        type Config = Settings;
        type Uses = ();

        fn start(ctx: Ctx, c: Settings, (): ()) -> Result<Self> {
            ctx.provide("tunable")?;
            let line = format!(
                "{} {} {} {} {} {:?}",
                ctx.name(),
                c.level,
                c.port,
                c.tags.join("+"),
                c.secret,
                c.note
            );
            LOG.lock().unwrap().push(line);
            Ok(Self { name: ctx.name(), port: c.port })
        }

        fn update(&mut self, _: Ctx, c: Settings) -> Result<Update> {
            if c.port != self.port {
                return Ok(Update::Restart);
            }
            LOG.lock().unwrap().push(format!("{} now {}", self.name, c.level));
            Ok(Update::Applied)
        }
    }

    #[test]
    fn settings_are_checked_and_handed_over_to_any_number_of_instances() {
        let c = context();
        add(c, Some(0), srs_plugin::plugin::register::<Tunable>);
        let configure = |text: &str| {
            c.set_doc(Arc::new(winhook::toml::TomlDoc::parse(text)));
            c.instances.configure(c);
            let mut log = std::mem::take(&mut *LOG.lock().unwrap());
            log.sort();
            log
        };
        let told = || c.instances.told.lock().unwrap().iter().cloned().collect::<Vec<_>>();

        assert_eq!(configure(""), ["tunable 1 COM5 a+b false None"]);
        let show = |declared: &Declared| match declared {
            Declared::Setting { key, value, comment } => format!("{key} {value:?} {comment}"),
            Declared::Section { table, comment } => format!("[{table}] {comment}"),
        };
        let declared = |lang| c.instances.declared(lang).iter().map(show).collect::<Vec<_>>();
        let warning = |lang| config::comment(&[], config::Level::Advanced, lang);
        assert_eq!(
            declared("zh"),
            [
                "[tunable] 可调".to_string(),
                "tunable.level Int(1) 等级\nCan change".into(),
                format!("tunable.port Str(\"COM5\") Cannot\n{}", warning("zh")),
                "tunable.tags Array([Str(\"a\"), Str(\"b\")]) ".into(),
            ]
        );
        assert_eq!(
            declared("ja")[2],
            format!("tunable.port Str(\"COM5\") できない\n{}", warning("ja"))
        );
        // Writing down the defaults changes nothing.
        assert_eq!(configure("[tunable]\nlevel = 1\nport = 'COM5'"), [] as [&str; 0]);
        assert_eq!(configure("[tunable]\nlevel = 2"), ["tunable now 2"]);
        assert_eq!(
            configure("[tunable]\nlevel = 2\nport = 'COM6'\nnote = 'x'"),
            ["tunable 2 COM6 a+b false Some(\"x\")", "tunable gone"]
        );
        assert_eq!(told(), [] as [&str; 0]);

        let second = "[second]\nuse = 'tunable'\nlevel = 300\ntags = []\nprot = 1\n";
        assert_eq!(
            configure(&format!("{second}[tunable]\nport = 'COM6'\nnote = 'x'\nlevel = 2\n")),
            ["second 1 COM5  false None"]
        );
        assert_eq!(c.instances.running(), ["second", "tunable"]);
        assert_eq!(c.bus.service_provider("second").as_deref(), Some("second"));
        assert_eq!(c.bus.service_provider("tunable").as_deref(), Some("tunable"));
        assert_eq!(
            told(),
            [
                "'second.level' should be a number from 0 to 255",
                "there is no 'second.prot', did you mean 'port'?",
            ]
        );
        assert_eq!(configure(&format!("{second}[tunable]\nenable = false\n")), ["tunable gone"]);
        assert_eq!(
            configure("[third]\nuse = 'nobody'\n[tunable]\nenable = false\n"),
            ["second gone"]
        );
        assert!(told().contains(&"'third.use': there is no plugin called 'nobody'".into()));
        assert_eq!(c.instances.running(), [] as [&str; 0]);
    }

    #[test]
    fn hung_handler_that_returns_becomes_failed_and_can_restart() {
        use std::sync::mpsc;
        let c = context();
        c.bus.test_device_with("x", bus::Transport::Ioctl { path: "x".into() });
        add(c, None, |reg| {
            reg.name("frame.x").provides("frame.x").on_init(layers::parse);
        });
        add(c, None, |reg| {
            reg.name("mux.x").provides("mux.x").uses("frame.x").on_init(layers::multiplex);
        });
        add(c, None, |reg| {
            reg.name("emulate.x").provides("x").uses("mux.x").on_init(|ctx| {
                let _ = ctx.provide("x")?.state("state", srs_plugin::MergeMode::Highest)?;
                Handlers::new(ctx.service("mux.x")?)?.on_command(layers::answer(ctx))
            });
        });

        let (entered, in_hook) = mpsc::channel();
        let (release, wait) = mpsc::channel::<()>();
        let wait = Arc::new(Mutex::new(Some(wait)));
        add(c, Some(0), |reg| {
            reg.name("bad").uses("mux.x").on_init(move |ctx| {
                let entered = entered.clone();
                let wait = wait.clone();
                Handlers::new(ctx.service("mux.x")?)?.on_command(move |cmd| {
                    if cmd.data == b"hang" {
                        let _ = entered.send(());
                        if let Some(rx) = wait.lock().unwrap().take() {
                            let _ = rx.recv();
                        }
                        return Flow::Stop;
                    }
                    cmd.reply(ctx.name().as_bytes());
                    Flow::Stop
                })
            });
        });
        c.instances.settle(c);
        assert_eq!(layers::ask(c, &[]), "bad");

        assert_eq!(layers::ask(c, b"hang"), "");
        in_hook.recv().unwrap();
        assert_eq!(layers::ask(c, &[]), "emulate.x");

        // Unblock within test STOP_TIMEOUT (100 ms) so `bad` stops cleanly into `Failed`.
        drop(release);
        let until = std::time::Instant::now() + Duration::from_secs(2);
        while c.instances.running().contains(&"bad".to_string()) {
            assert!(std::time::Instant::now() < until, "bad was not quarantined in time");
            std::thread::sleep(Duration::from_millis(5));
        }
        let state = {
            let _busy = c.instances.busy.lock().unwrap();
            c.instances
                .units
                .lock()
                .unwrap()
                .iter()
                .find(|u| u.spec.name == "bad")
                .unwrap()
                .state
                .clone()
        };
        assert_eq!(state, State::Failed);

        // Next config pass gives `Failed` plugins another try.
        c.instances.configure(c);
        assert!(c.instances.running().contains(&"bad".to_string()));
        assert_eq!(layers::ask(c, &[]), "bad");
        c.instances.stop_all(c);
    }

    #[test]
    fn hung_handler_that_never_returns_becomes_stuck() {
        use std::sync::mpsc;
        let c = context();
        c.bus.test_device_with("x", bus::Transport::Ioctl { path: "x".into() });
        add(c, None, |reg| {
            reg.name("frame.x").provides("frame.x").on_init(layers::parse);
        });
        add(c, None, |reg| {
            reg.name("mux.x").provides("mux.x").uses("frame.x").on_init(layers::multiplex);
        });
        add(c, None, |reg| {
            reg.name("emulate.x").provides("x").uses("mux.x").on_init(|ctx| {
                let _ = ctx.provide("x")?.state("state", srs_plugin::MergeMode::Highest)?;
                Handlers::new(ctx.service("mux.x")?)?.on_command(layers::answer(ctx))
            });
        });

        let path = std::path::PathBuf::from(r"C:\plugins\bad.dll");
        let (entered, in_hook) = mpsc::channel();
        let (release, wait) = mpsc::channel::<()>();
        let (finished, done) = mpsc::channel();
        let wait = Arc::new(Mutex::new(Some(wait)));
        let mut spec1 = builtin_spec(move |reg| {
            reg.name("bad").uses("mux.x").on_init(move |ctx| {
                let (entered, wait, finished) = (entered.clone(), wait.clone(), finished.clone());
                Handlers::new(ctx.service("mux.x")?)?.on_command(move |cmd| {
                    if cmd.data == b"hang" {
                        let _ = entered.send(());
                        if let Some(rx) = wait.lock().unwrap().take() {
                            let _ = rx.recv();
                        }
                        let _ = finished.send(());
                        return Flow::Stop;
                    }
                    cmd.reply(ctx.name().as_bytes());
                    Flow::Stop
                })
            });
        });
        spec1.order = PluginOrder::external(0, 0);
        spec1.file = "bad.dll".into();
        spec1.source = Some(loader::Source { path: path.clone(), stamp: None });
        c.instances.add([spec1]);
        c.instances.settle(c);
        assert_eq!(layers::ask(c, &[]), "bad");

        assert_eq!(layers::ask(c, b"hang"), "");
        in_hook.recv().unwrap();
        assert_eq!(layers::ask(c, &[]), "emulate.x");

        // Keep `bad` blocked past STOP_TIMEOUT (5 s when `bus` is built as a dependency) so
        // quarantine marks it `Stuck`.
        let until = std::time::Instant::now() + Duration::from_secs(7);
        loop {
            let state = {
                let units = c.instances.units.lock().unwrap();
                units.iter().find(|u| u.spec.name == "bad").unwrap().state.clone()
            };
            if state == State::Stuck {
                break;
            }
            assert!(std::time::Instant::now() < until, "bad did not reach State::Stuck: {state:?}");
            std::thread::sleep(Duration::from_millis(5));
        }

        // Replacing the DLL refuses to double-start while the old one is still stuck.
        let mut spec2 = builtin_spec(|reg| {
            reg.name("bad").uses("mux.x").on_init(|ctx| {
                Handlers::new(ctx.service("mux.x")?)?.on_command(layers::answer(ctx))
            });
        });
        spec2.order = PluginOrder::external(0, 0);
        spec2.file = "bad.dll".into();
        spec2.source = Some(loader::Source { path: path.clone(), stamp: None });
        c.instances.replace(c, &path, spec2);
        assert!(!c.instances.running().contains(&"bad".to_string()));
        assert_eq!(layers::ask(c, &[]), "emulate.x");

        drop(release);
        done.recv().unwrap();
        c.instances.stop_all(c);
    }

    #[test]
    fn loader_can_consume_and_ignore_files_without_reporting_them_unknown() {
        let c = context();
        add(c, None, |reg| {
            reg.name("loader").on_init(|ctx| {
                ctx.add_loader(|file, reg| {
                    if file.has_export("handle") {
                        reg.name("handled").on_init(|_| Ok(()));
                        true
                    } else {
                        file.has_export("skip")
                    }
                })
            });
        });
        c.instances.add_unknown(vec![
            Unknown::for_test("a.dll", vec!["handle".into()]),
            Unknown::for_test("b.dll", vec!["skip".into()]),
            Unknown::for_test("c.dll", vec!["other".into()]),
        ]);
        c.instances.settle(c);
        assert_eq!(c.instances.running(), ["handled", "loader"]);
        let unknown = [("c.dll".to_string(), "it is not a plugin".to_string())];
        assert_eq!(c.instances.unknown_files(), unknown);
        c.instances.stop_all(c);
    }

    /// A file that comes into the plugins folder while srs runs is taken like one that was there.
    #[test]
    fn what_comes_into_the_folder_later_starts_like_what_was_there() {
        let c = context();
        add(c, None, |reg| {
            reg.name("loader").on_init(|ctx| {
                ctx.add_loader(|file, reg| {
                    if file.has_export("handle") {
                        reg.name("handled").on_init(|_| Ok(()));
                    }
                    file.has_export("handle")
                })
            });
        });
        c.instances.settle(c);
        assert_eq!(c.instances.running(), ["loader"]);
        let plugin = builtin_spec(|reg| {
            reg.name("late").on_init(|_| Ok(()));
        });
        c.instances.arrive(
            c,
            vec![plugin],
            vec![
                Unknown::for_test("a.dll", vec!["handle".into()]),
                Unknown::for_test("c.dll", vec!["other".into()]),
            ],
        );
        assert_eq!(c.instances.running(), ["handled", "late", "loader"]);
        let unknown = [("c.dll".to_string(), "it is not a plugin".to_string())];
        assert_eq!(c.instances.unknown_files(), unknown);
        c.instances.stop_all(c);
    }
}
