use std::collections::BTreeSet;
use std::ffi::{c_void, CStr, CString};
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use windows_sys::core::HRESULT;
use windows_sys::Win32::Foundation::{GetLastError, HMODULE, S_FALSE, S_OK};
use windows_sys::Win32::System::LibraryLoader::{
    GetProcAddress, LoadLibraryExW, LOAD_WITH_ALTERED_SEARCH_PATH,
};

use bus::Bus;
use srs_plugin::abi::{CFile, CFound, Handle, Info, InfoFn, InitFn, Str, ABI_VERSION};
use srs_plugin::run_init;
use winhook::dprintf;
use winhook::toml::TomlDoc;

use crate::exports::{inspect, Dll};
use crate::host::{make_host, Context, Ctx, Loader, Version, SRS_VERSION};
use crate::{auto, builtin, games, launch, legacy};

/// A loaded plugin DLL. Never unloaded: it may have threads running, or callbacks in flight.
pub struct Library(HMODULE);

impl Library {
    /// `path` must be absolute. DLLs next to it are found, too.
    pub fn load(path: &Path) -> Result<Self, String> {
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
        let flags = LOAD_WITH_ALTERED_SEARCH_PATH;
        let module = unsafe { LoadLibraryExW(wide.as_ptr(), std::ptr::null_mut(), flags) };
        if module.is_null() {
            let code = unsafe { GetLastError() };
            return Err(format!("cannot load it: {}", std::io::Error::from_raw_os_error(code as i32)));
        }
        Ok(Self(module))
    }

    /// # Safety
    /// `F` must be the function pointer type of the exported symbol.
    pub unsafe fn symbol<F: Copy>(&self, name: &str) -> Option<F> {
        const { assert!(std::mem::size_of::<F>() == std::mem::size_of::<usize>()) };
        let c_name = CString::new(name).ok()?;
        let address = GetProcAddress(self.0, c_name.as_ptr().cast())?;
        Some(std::mem::transmute_copy(&address))
    }
}

enum Entry {
    Native(InitFn),
    /// Made by a loader.
    Hosted(unsafe extern "C" fn(*mut c_void, *mut Handle) -> HRESULT, Ctx),
    /// One of `builtin`'s device modules; skipped automatically if an external plugin already
    /// provided its service.
    BuiltinModule(std::sync::Arc<bus::Plugin>, &'static str, fn(srs_plugin::Host, srs_plugin::Device) -> srs_plugin::Result<()>),
    /// Built-in game or legacy plugin.
    BuiltinPlugin(fn(srs_plugin::Host) -> srs_plugin::Result<()>),
}

/// A file that is not a plugin itself, but maybe some loader knows it.
struct Unknown {
    path: PathBuf,
    exports: Vec<String>,
}

/// A plugin that is ready to start, and what it said about itself.
struct Candidate<E> {
    /// Start order: priority, then position in the folder.
    order: (i64, usize),
    file: String,
    name: String,
    version: String,
    games: Vec<String>,
    requires: Vec<String>,
    provides: Vec<String>,
    uses: Vec<String>,
    optional: Vec<String>,
    min_srs: String,
    entry: E,
}

unsafe fn text(s: Str) -> String {
    match s.is_null() {
        true => String::new(),
        false => CStr::from_ptr(s).to_string_lossy().into_owned(),
    }
}

fn words(text: &str) -> Vec<String> {
    text.split_whitespace().map(String::from).collect()
}

/// Loads a DLL that has `srs_plugin_info`. `Err` says why it is not used.
fn load_native(path: &Path) -> Result<Candidate<Entry>, String> {
    let lib = Library::load(path)?;
    let info = unsafe { lib.symbol::<InfoFn>("srs_plugin_info") }.ok_or("it has no info")?;
    let info: &Info = unsafe { info().as_ref() }.ok_or("it says nothing about itself")?;
    if info.abi_version > ABI_VERSION {
        return Err("it was made for a newer srs, please update srs".into());
    }
    let init = info.init.ok_or("it has no init")?;
    unsafe {
        Ok(Candidate {
            order: (0, 0),
            file: file_name(path),
            name: text(info.name),
            version: text(info.version),
            games: words(&text(info.games)),
            requires: words(&text(info.requires)),
            provides: words(&text(info.provides)),
            uses: words(&text(info.uses)),
            optional: words(&text(info.optional)),
            min_srs: text(info.min_srs),
            entry: Entry::Native(init),
        })
    }
}

/// Asks a loader whether it can make a plugin out of a file.
fn load_hosted(loader: &Loader, file: &Unknown) -> Option<Candidate<Entry>> {
    let path = CString::new(file.path.to_str()?).ok()?;
    let exports: Vec<CString> =
        file.exports.iter().filter_map(|e| CString::new(e.as_str()).ok()).collect();
    let exports: Vec<Str> = exports.iter().map(|e| e.as_ptr()).collect();
    let c_file = CFile {
        struct_size: std::mem::size_of::<CFile>() as u32,
        path: path.as_ptr(),
        exports: exports.as_ptr(),
        export_count: exports.len(),
    };
    let mut found: CFound = unsafe { std::mem::zeroed() };
    found.struct_size = std::mem::size_of::<CFound>() as u32;
    if unsafe { (loader.callback)(loader.ctx.get(), &c_file, &mut found) } != S_OK {
        return None;
    }
    unsafe {
        Some(Candidate {
            order: (0, 0),
            file: file_name(&file.path),
            name: text(found.name),
            version: text(found.version),
            games: words(&text(found.games)),
            requires: words(&text(found.requires)),
            provides: words(&text(found.provides)),
            uses: words(&text(found.uses)),
            optional: words(&text(found.optional)),
            min_srs: text(found.min_srs),
            entry: Entry::Hosted(found.init?, Ctx(found.ctx)),
        })
    }
}

fn file_name(path: &Path) -> String {
    path.file_name().unwrap_or_default().to_string_lossy().into_owned()
}

fn parse_version(text: &str) -> Version {
    let mut parts = text.split('.').map(|part| part.parse().unwrap_or(0));
    let mut next = || parts.next().unwrap_or(0);
    (next(), next(), next())
}

/// Says why a plugin should not run here, if so.
fn objection<E>(plugin: &Candidate<E>, doc: &TomlDoc, game_id: &str) -> Option<String> {
    let key = |key: &str| format!("plugin.{}.{key}", plugin.name);
    if plugin.name.is_empty() || plugin.name.contains(['.', ' ']) {
        return Some(format!("'{}' is not a valid name", plugin.name));
    }
    let own_games = doc.get_string_list(&key("games"));
    let games = if own_games.is_empty() { &plugin.games } else { &own_games };
    if !doc.get_bool(&key("enable"), true) {
        return Some("it is disabled".into());
    }
    if !games.is_empty() && !games.iter().any(|g| g == game_id) {
        return Some(format!("it is only for {}", games.join(", ")));
    }
    if parse_version(&plugin.min_srs) > SRS_VERSION {
        return Some(format!("it needs srs {} or newer", plugin.min_srs));
    }
    None
}

/// Starts plugins in order, respecting:
/// - `requires` (legacy plugin-name dependencies)
/// - `uses` (required global services)
/// - `optional` (best-effort wait if a waiting plugin provides that service)
/// - `provides` conflicts (when two waiting plugins provide the same service, the higher-order
///   one starts first so it wins `provide_service`).
fn start_in_order<E>(
    already_running: BTreeSet<String>,
    already_provided: BTreeSet<String>,
    mut waiting: Vec<Candidate<E>>,
    mut start: impl FnMut(Candidate<E>) -> Option<Vec<Candidate<E>>>,
) -> Vec<(Candidate<E>, String)> {
    let mut running = already_running;
    let mut provided = already_provided;
    loop {
        waiting.sort_by_key(|p| p.order);
        let base_ready = |p: &Candidate<E>| {
            p.requires.iter().all(|r| running.contains(r))
                && p.uses.iter().all(|s| provided.contains(s))
        };
        // If another waiting candidate provides the same service with strictly higher priority,
        // defer the lower-priority provider so the higher-priority one wins `provide_service`.
        let deferred_by_provider = |idx: usize| -> bool {
            let p = &waiting[idx];
            p.provides.iter().any(|svc| {
                !provided.contains(svc)
                    && waiting.iter().enumerate().any(|(j, other)| {
                        j != idx
                            && other.order > p.order
                            && other.provides.iter().any(|s| s == svc)
                    })
            })
        };
        let optional_ready = |idx: usize| -> bool {
            let p = &waiting[idx];
            p.optional.iter().all(|opt| {
                provided.contains(opt)
                    || !waiting
                        .iter()
                        .enumerate()
                        .any(|(j, other)| j != idx && other.provides.iter().any(|s| s == opt))
            })
        };

        let next = (0..waiting.len())
            .find(|&i| base_ready(&waiting[i]) && !deferred_by_provider(i) && optional_ready(i))
            .or_else(|| {
                // Break optional-only waits (e.g. mutual optional) if nothing else is ready.
                (0..waiting.len()).find(|&i| base_ready(&waiting[i]) && !deferred_by_provider(i))
            })
            .or_else(|| {
                // Fallback if a higher-priority provider is itself deadlocked on missing deps.
                (0..waiting.len()).find(|&i| base_ready(&waiting[i]))
            });

        let Some(next) = next else {
            break;
        };
        let plugin = waiting.remove(next);
        let name = plugin.name.clone();
        let provides = plugin.provides.clone();
        if let Some(more) = start(plugin) {
            running.insert(name);
            for svc in provides {
                provided.insert(svc);
            }
            waiting.extend(more);
        }
    }
    let names: Vec<String> = waiting.iter().map(|p| p.name.clone()).collect();
    let future_services: BTreeSet<String> =
        waiting.iter().flat_map(|p| p.provides.iter().cloned()).collect();
    let why = |plugin: &Candidate<E>| {
        if let Some(missing) =
            plugin.requires.iter().find(|r| !running.contains(*r) && !names.contains(r))
        {
            return format!("it requires {missing}, which is not running");
        }
        if let Some(missing) =
            plugin.uses.iter().find(|s| !provided.contains(*s) && !future_services.contains(*s))
        {
            return format!("it uses service '{missing}', which no plugin provides");
        }
        let mut deps = plugin.requires.clone();
        deps.extend(plugin.uses.iter().map(|s| format!("service:{s}")));
        format!("it waits in vain for {}", deps.join(", "))
    };
    waiting
        .into_iter()
        .map(|plugin| {
            let why = why(&plugin);
            (plugin, why)
        })
        .collect()
}

/// Registers a plugin and runs its init. Undoes everything if that fails.
fn start(
    context: &'static Context,
    name: &str,
    file: &str,
    init: impl FnOnce(*mut Handle) -> HRESULT,
) -> bool {
    let Some(plugin) = context.bus.add_plugin(name, file) else {
        return false;
    };
    let hr = init(make_host(&plugin, context));
    let ok = hr >= 0 && hr != S_FALSE;
    if !ok {
        context.bus.remove_plugin(&plugin);
        dprintf!("Plugins: {file} is not used, it returned 0x{:08x}\n", hr as u32);
    }
    ok
}

/// Everything in the plugins folder, by name.
fn find_files() -> Vec<PathBuf> {
    let dir = std::env::var_os("SRS_PLUGINS").map_or_else(|| "plugins".into(), PathBuf::from);
    let Ok(dir) = std::path::absolute(dir) else {
        return Vec::new();
    };
    let entries = std::fs::read_dir(&dir).into_iter().flatten().flatten();
    let mut paths: Vec<PathBuf> = entries.map(|e| e.path()).filter(|p| p.is_file()).collect();
    paths.sort_by_key(|p| p.to_string_lossy().to_lowercase());
    dprintf!("Plugins: looking in {}\n", dir.display());
    paths
}

struct Startup {
    context: &'static Context,
    /// Files nobody knows so far, with their position in the folder.
    unknown: Vec<(usize, Unknown)>,
    loaders_asked: usize,
    /// Plugins that are there but not running.
    idle: Vec<String>,
}

impl Startup {
    fn reject(&mut self, plugin: Candidate<Entry>, why: &str) {
        dprintf!("Plugins: {} is not used: {why}\n", plugin.file);
        self.idle.push(plugin.name);
    }

    /// Looks up the user's settings for a plugin. `None` if it should not run.
    fn admit(&mut self, mut plugin: Candidate<Entry>, position: usize) -> Option<Candidate<Entry>> {
        let doc = self.context.doc;
        let priority =
            doc.get_int(&format!("plugin.{}.priority", plugin.name), 0);
        plugin.order = (priority, position);
        if let Some(why) = objection(&plugin, doc, &self.context.game_id.to_string_lossy()) {
            self.reject(plugin, &why);
            return None;
        }
        Some(plugin)
    }

    /// Sorts the files into plugins and unknown ones. Each file ends up in one place only: a DLL
    /// that is a plugin is never offered to loaders, whatever else it exports.
    fn scan(&mut self) -> Vec<Candidate<Entry>> {
        let mut plugins = Vec::new();
        for (position, path) in find_files().into_iter().enumerate() {
            let is_dll = path.extension().is_some_and(|e| e.eq_ignore_ascii_case("dll"));
            let dll = match is_dll {
                true => std::fs::read(&path).map_or(Dll::Invalid, |bytes| inspect(&bytes)),
                false => Dll::Exports(Vec::new()),
            };
            let result = match dll {
                Dll::Exports(exports) if exports.iter().any(|e| e == "srs_plugin_info") => {
                    load_native(&path)
                }
                Dll::Exports(exports) => {
                    self.unknown.push((position, Unknown { path, exports }));
                    continue;
                }
                Dll::WrongArchitecture => Err("it is not a 64-bit DLL".to_string()),
                Dll::Invalid => Err("it is not a DLL".to_string()),
            };
            match result {
                Ok(plugin) => plugins.extend(self.admit(plugin, position)),
                Err(why) => dprintf!("Plugins: {} is not used: {why}\n", file_name(&path)),
            }
        }
        plugins
    }

    /// Offers the unknown files to loaders that were added since the last time.
    fn ask_loaders(&mut self) -> Vec<Candidate<Entry>> {
        let mut plugins = Vec::new();
        let loaders = self.context.loaders.lock().unwrap().clone();
        let new = loaders[self.loaders_asked..].iter().filter(|l| l.plugin.alive());
        for loader in new {
            for (position, file) in std::mem::take(&mut self.unknown) {
                match load_hosted(loader, &file) {
                    Some(plugin) => plugins.extend(self.admit(plugin, position)),
                    None => self.unknown.push((position, file)),
                }
            }
        }
        self.loaders_asked = loaders.len();
        plugins
    }

    fn start(&mut self, plugin: Candidate<Entry>) -> Option<Vec<Candidate<Entry>>> {
        let Candidate { file, name, version, entry, .. } = plugin;
        match entry {
            Entry::BuiltinModule(builtin_plugin, svc, init) => {
                if let Some(owner) = self.context.bus.service_provider(svc) {
                    dprintf!("Plugins: builtin.{svc} skipped: service '{svc}' is provided by '{owner}'\n");
                    return Some(Vec::new());
                }
                let host = make_host(&builtin_plugin, self.context);
                let hr = unsafe {
                    run_init(host, move |h| match h.device(svc) {
                        Ok(dev) => init(h, dev),
                        Err(_) => Ok(()),
                    })
                };
                if hr < 0 || hr == S_FALSE {
                    dprintf!("Plugins: builtin.{svc} failed with 0x{:08x}\n", hr as u32);
                    return None;
                }
                return Some(Vec::new());
            }
            Entry::BuiltinPlugin(init) => {
                let ok = start(self.context, &name, &file, |host| unsafe { run_init(host, init) });
                if !ok {
                    self.idle.push(name);
                    return None;
                }
                return Some(self.ask_loaders());
            }
            Entry::Native(init) => {
                let ok = start(self.context, &name, &file, |host| unsafe { init(host) });
                if !ok {
                    self.idle.push(name);
                    return None;
                }
                dprintf!("Plugins: {file} runs as '{name}' {version}\n");
                Some(self.ask_loaders())
            }
            Entry::Hosted(init, ctx) => {
                let ok = start(self.context, &name, &file, |host| unsafe { init(ctx.get(), host) });
                if !ok {
                    self.idle.push(name);
                    return None;
                }
                dprintf!("Plugins: {file} runs as '{name}' {version}\n");
                Some(self.ask_loaders())
            }
        }
    }
}

/// Bootstraps the independent `launch` and `auto` plugins before config loading, invokes
/// `Hook("pre_launch")` unconditionally, and then reads `config_path` from disk.
pub fn bootstrap_launch(bus: &'static Bus, config_path: &Path) -> Result<TomlDoc, String> {
    let empty_doc: &'static TomlDoc = Box::leak(Box::new(TomlDoc::default()));
    let boot_ctx: &'static Context = Box::leak(Box::new(Context {
        bus,
        doc: empty_doc,
        game_id: CString::new("").unwrap_or_default(),
        loaders: Mutex::default(),
    }));

    if !bus.has_plugin("launch") {
        let _ = start(boot_ctx, "launch", "launch", |host| unsafe { run_init(host, launch::init) });
    }

    let auto_enabled = std::env::var("SRS_AUTO")
        .map(|v| !matches!(v.to_ascii_lowercase().as_str(), "0" | "false" | "no"))
        .unwrap_or(true);
    if auto_enabled && !bus.has_plugin("auto") {
        let _ = start(boot_ctx, "auto", "auto", |host| unsafe { run_init(host, auto::init) });
    }

    launch::run_pre_launch(bus)?;

    let doc = TomlDoc::load_file(config_path).unwrap_or_else(|| {
        dprintf!("Config: cannot read {}, using defaults\n", config_path.display());
        TomlDoc::default()
    });
    launch::emit_config_resolved(bus, &config_path.to_string_lossy());
    Ok(doc)
}

/// Starts `builtin` modules, independent built-in plugins (`launch`, `auto`, `legacy`, games),
/// and plugins from the plugins folder in unified service-dependency order. External plugins
/// declaring `provides` for a built-in service (e.g. `"nfc"`) run ahead of `builtin`'s module
/// and override it; if they fail, `builtin` runs as automatic fallback.
pub fn load_plugins(doc: &'static TomlDoc, game_id: &str, bus: &'static Bus) -> Vec<String> {
    let context: &'static Context = Box::leak(Box::new(Context {
        bus,
        doc,
        game_id: CString::new(game_id).unwrap_or_default(),
        loaders: Mutex::default(),
    }));
    let mut running = BTreeSet::new();
    let mut provided = BTreeSet::new();
    let mut startup = Startup { context, unknown: Vec::new(), loaders_asked: 0, idle: Vec::new() };
    let mut plugins = startup.scan();

    if bus.has_plugin("launch") {
        running.insert("launch".into());
        if bus.service_provider("launch").is_some() {
            provided.insert("launch".into());
        }
    } else if doc.get_bool("plugin.launch.enable", true) {
        plugins.push(Candidate {
            order: (i64::MIN, 0),
            file: "launch".to_string(),
            name: "launch".to_string(),
            version: String::new(),
            games: Vec::new(),
            requires: Vec::new(),
            provides: vec!["launch".to_string()],
            uses: Vec::new(),
            optional: Vec::new(),
            min_srs: String::new(),
            entry: Entry::BuiltinPlugin(launch::init),
        });
    } else {
        startup.idle.push("launch".to_string());
    }

    if bus.has_plugin("auto") {
        running.insert("auto".into());
        let _ = doc.get_bool("plugin.auto.enable", true);
        let _ = doc.get_bool("plugin.auto.write_file", true);
    } else if doc.get_bool("plugin.auto.enable", true) {
        plugins.push(Candidate {
            order: (i64::MIN + 2, 1),
            file: "auto".to_string(),
            name: "auto".to_string(),
            version: String::new(),
            games: Vec::new(),
            requires: Vec::new(),
            provides: Vec::new(),
            uses: vec!["launch".to_string()],
            optional: Vec::new(),
            min_srs: String::new(),
            entry: Entry::BuiltinPlugin(auto::init),
        });
    } else {
        startup.idle.push("auto".to_string());
    }

    if let Some(builtin_plugin) = bus.add_plugin("builtin", "builtin") {
        running.insert("builtin".into());
        for (idx, (svc, init)) in builtin::MODULES.iter().enumerate() {
            plugins.push(Candidate {
                order: (i64::MIN, idx),
                file: format!("builtin.{svc}"),
                name: format!("builtin.{svc}"),
                version: String::new(),
                games: Vec::new(),
                requires: Vec::new(),
                provides: vec![(*svc).to_string()],
                uses: Vec::new(),
                optional: Vec::new(),
                min_srs: String::new(),
                entry: Entry::BuiltinModule(builtin_plugin.clone(), svc, *init),
            });
        }
    }

    for (idx, game) in games::ALL.iter().enumerate() {
        let key = |k: &str| format!("plugin.{}.{k}", game.name);
        let own_games = doc.get_string_list(&key("games"));
        let matches = match own_games.is_empty() {
            true => game.games.contains(&game_id),
            false => own_games.iter().any(|g| g == game_id),
        };
        if matches && doc.get_bool(&key("enable"), true) {
            plugins.push(Candidate {
                order: (i64::MIN + 1, idx),
                file: game.name.to_string(),
                name: game.name.to_string(),
                version: String::new(),
                games: Vec::new(),
                requires: Vec::new(),
                provides: Vec::new(),
                uses: Vec::new(),
                optional: vec!["io4".to_string()],
                min_srs: String::new(),
                entry: Entry::BuiltinPlugin(game.init),
            });
        }
    }

    if doc.get_bool("plugin.legacy.enable", true) {
        plugins.push(Candidate {
            order: (i64::MIN + 2, 0),
            file: "legacy".to_string(),
            name: "legacy".to_string(),
            version: String::new(),
            games: Vec::new(),
            requires: Vec::new(),
            provides: Vec::new(),
            uses: Vec::new(),
            optional: vec![
                "nfc".to_string(),
                "io4".to_string(),
                "vfd".to_string(),
                "led15070".to_string(),
            ],
            min_srs: String::new(),
            entry: Entry::BuiltinPlugin(legacy::init),
        });
    }

    plugins.extend(startup.ask_loaders());
    for (plugin, why) in start_in_order(running, provided, plugins, |plugin| startup.start(plugin))
    {
        startup.reject(plugin, &why);
    }
    for (_, file) in &startup.unknown {
        // Anything else is probably some plugin's data.
        if !file.exports.is_empty() {
            dprintf!("Plugins: {} is not used: it is not a plugin\n", file_name(&file.path));
        }
    }
    bus.log_handlers();
    startup.idle
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plugin(name: &str, requires: &str) -> Candidate<()> {
        Candidate {
            order: (0, 0),
            file: format!("{name}.dll"),
            name: name.to_string(),
            version: String::new(),
            games: Vec::new(),
            requires: words(requires),
            provides: Vec::new(),
            uses: Vec::new(),
            optional: Vec::new(),
            min_srs: String::new(),
            entry: (),
        }
    }

    #[test]
    fn plugins_start_after_those_they_require() {
        let plugins = vec![
            plugin("a", "c builtin"),
            plugin("b", ""),
            plugin("c", ""),
            plugin("d", "gone"),
            plugin("e", "f"),
            plugin("f", "e"),
            plugin("g", "broken"),
            plugin("broken", ""),
        ];
        let mut started = Vec::new();
        let base = BTreeSet::from(["builtin".to_string(), "legacy".to_string()]);
        let failed = start_in_order(base, BTreeSet::new(), plugins, |p| {
            started.push(p.name.clone());
            match p.name.as_str() {
                "broken" => None,
                "c" => Some(vec![plugin("script", "")]),
                _ => Some(Vec::new()),
            }
        });
        assert_eq!(started, ["b", "c", "a", "broken", "script"]);
        let failed: Vec<_> = failed.iter().map(|(p, why)| format!("{}: {why}", p.name)).collect();
        assert_eq!(
            failed,
            [
                "d: it requires gone, which is not running",
                "e: it waits in vain for f",
                "f: it waits in vain for e",
                "g: it requires broken, which is not running",
            ]
        );
    }

    #[test]
    fn service_provides_uses_optional_and_priority_resolution() {
        let mut consumer = plugin("ui", "");
        consumer.uses = words("net");
        consumer.optional = words("hinata.remote");

        let mut low_net = plugin("net_default", "");
        low_net.provides = words("net");
        low_net.order = (0, 0);

        let mut high_net = plugin("net_custom", "");
        high_net.provides = words("net");
        high_net.order = (10, 1);

        let mut hinata = plugin("hinata", "");
        hinata.provides = words("hinata.remote");
        hinata.uses = words("nfc");
        hinata.order = (0, 2);

        let mut orphan = plugin("orphan", "");
        orphan.uses = words("missing_svc");

        let mut started = Vec::new();
        let base_services = BTreeSet::from(["nfc".to_string()]);
        let failed = start_in_order(
            BTreeSet::new(),
            base_services,
            vec![consumer, low_net, high_net, hinata, orphan],
            |p| {
                started.push(p.name.clone());
                Some(Vec::new())
            },
        );
        // `net_custom` (priority 10) starts before `net_default` (priority 0) to win `"net"`;
        // `ui` waits for both `"net"` (uses) and `"hinata.remote"` (optional) before starting!
        let pos = |n: &str| started.iter().position(|x| x == n).unwrap();
        assert!(pos("net_custom") < pos("net_default"));
        assert!(pos("net_custom") < pos("ui"));
        assert!(pos("hinata") < pos("ui"));
        assert_eq!(failed.len(), 1);
        assert_eq!(failed[0].0.name, "orphan");
    }

    #[test]
    fn plugins_say_where_they_belong_and_users_have_the_last_word() {
        let mut p = plugin("a", "");
        p.games = words("SDEZ SDGA");
        let check = |p: &Candidate<()>, config: &str, game: &str| {
            objection(p, &TomlDoc::parse(config), game).is_none()
        };
        assert!(check(&p, "", "SDGA"));
        assert!(!check(&p, "", "SDDT"));
        assert!(check(&p, "[plugin.a]\ngames = ['SDDT']", "SDDT"));
        assert!(!check(&p, "[plugin.a]\nenable = false", "SDEZ"));
        p.min_srs = "0.1".into();
        assert!(check(&p, "", "SDEZ"));
        p.min_srs = "99.0.1".into();
        assert!(!check(&p, "", "SDEZ"));
    }

    #[test]
    fn external_provider_overrides_builtin_and_falls_back_on_failure() {
        let mut builtin_nfc = plugin("builtin.nfc", "");
        builtin_nfc.provides = words("nfc");
        builtin_nfc.order = (i64::MIN, 0);

        let mut custom_nfc = plugin("custom_nfc", "");
        custom_nfc.provides = words("nfc");
        custom_nfc.order = (0, 0);

        let mut consumer = plugin("consumer", "");
        consumer.uses = words("nfc");
        consumer.order = (0, 1);

        // Case 1: custom_nfc succeeds -> runs before builtin.nfc and consumer.
        let mut started = Vec::new();
        let failed = start_in_order(
            BTreeSet::new(),
            BTreeSet::new(),
            vec![builtin_nfc, custom_nfc, consumer],
            |p| {
                started.push(p.name.clone());
                Some(Vec::new())
            },
        );
        assert!(failed.is_empty());
        assert_eq!(started, ["custom_nfc", "builtin.nfc", "consumer"]);

        // Case 2: custom_nfc fails init -> builtin.nfc runs as fallback, consumer still starts!
        let mut builtin_nfc = plugin("builtin.nfc", "");
        builtin_nfc.provides = words("nfc");
        builtin_nfc.order = (i64::MIN, 0);
        let mut broken_nfc = plugin("broken_nfc", "");
        broken_nfc.provides = words("nfc");
        broken_nfc.order = (0, 0);
        let mut consumer = plugin("consumer", "");
        consumer.uses = words("nfc");
        consumer.order = (0, 1);

        let mut started = Vec::new();
        let failed = start_in_order(
            BTreeSet::new(),
            BTreeSet::new(),
            vec![builtin_nfc, broken_nfc, consumer],
            |p| {
                started.push(p.name.clone());
                if p.name == "broken_nfc" { None } else { Some(Vec::new()) }
            },
        );
        assert!(failed.is_empty());
        assert_eq!(started, ["broken_nfc", "builtin.nfc", "consumer"]);
    }
}
