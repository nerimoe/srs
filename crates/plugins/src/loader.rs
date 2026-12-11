use std::collections::BTreeSet;
use std::ffi::{c_void, CStr, CString};
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use windows_sys::core::HRESULT;
use windows_sys::Win32::Foundation::{GetLastError, HMODULE, S_OK};
use windows_sys::Win32::System::LibraryLoader::{
    GetProcAddress, LoadLibraryExW, LOAD_WITH_ALTERED_SEARCH_PATH,
};

use bus::{Bus, PluginOrder};
use srs_plugin::abi::{CFile, CRegistrar, InitFn, RegisterFn, Str, ABI_VERSION, E_NOTIMPL};
use srs_plugin::Registrar;
use winhook::dprintf;
use winhook::toml::TomlDoc;

use crate::exports::{inspect, Dll};
use crate::host::{Context, Ctx, Loader, Version, SRS_VERSION};
use crate::instances::Spec;
use crate::{auto, config, devices, emulate, games, launch, legacy};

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

struct Entry {
    init: InitFn,
    ctx: Ctx,
}

/// A file that is not a plugin itself, but maybe some loader knows it.
struct Unknown {
    path: PathBuf,
    exports: Vec<String>,
}

/// A plugin that is ready to start, and what it declared during `register`.
struct Candidate<E> {
    /// Runtime priority order: built-in vs external tier, then folder/registration position.
    order: PluginOrder,
    file: String,
    name: String,
    version: String,
    games: Vec<String>,
    provides: Vec<String>,
    uses: Vec<String>,
    optional: Vec<String>,
    /// Unified 1-based token table for `uses` + `optional` services.
    imports: Vec<String>,
    min_srs: String,
    /// The plugin whose loader has made this one.
    parent: Option<String>,
    entry: E,
}

unsafe fn text(s: Str) -> String {
    match s.is_null() {
        true => String::new(),
        false => CStr::from_ptr(s).to_string_lossy().into_owned(),
    }
}

#[derive(Default)]
struct RegistrarState {
    name: String,
    version: String,
    games: Vec<String>,
    provides: Vec<String>,
    uses: Vec<String>,
    optional: Vec<String>,
    imports: Vec<String>,
    min_srs: String,
    init: Option<Entry>,
}

unsafe extern "C" fn reg_set_name(ctx: *mut c_void, name: Str) {
    (*(ctx as *mut RegistrarState)).name = text(name);
}

unsafe extern "C" fn reg_set_version(ctx: *mut c_void, version: Str) {
    (*(ctx as *mut RegistrarState)).version = text(version);
}

unsafe extern "C" fn reg_add_game(ctx: *mut c_void, game_id: Str) {
    let g = text(game_id);
    if !g.is_empty() {
        (*(ctx as *mut RegistrarState)).games.push(g);
    }
}

unsafe extern "C" fn reg_set_min_srs(ctx: *mut c_void, min_srs: Str) {
    (*(ctx as *mut RegistrarState)).min_srs = text(min_srs);
}


unsafe extern "C" fn reg_provide_service(ctx: *mut c_void, name: Str) -> u32 {
    let state = &mut *(ctx as *mut RegistrarState);
    let name = text(name);
    if name.is_empty() {
        return 0;
    }
    state.provides.push(name);
    state.provides.len() as u32
}

unsafe extern "C" fn reg_use_service(ctx: *mut c_void, name: Str) -> u32 {
    let state = &mut *(ctx as *mut RegistrarState);
    let name = text(name);
    if name.is_empty() {
        return 0;
    }
    state.uses.push(name.clone());
    state.imports.push(name);
    state.imports.len() as u32
}

unsafe extern "C" fn reg_optional_service(ctx: *mut c_void, name: Str) -> u32 {
    let state = &mut *(ctx as *mut RegistrarState);
    let name = text(name);
    if name.is_empty() {
        return 0;
    }
    state.optional.push(name.clone());
    state.imports.push(name);
    state.imports.len() as u32
}

unsafe extern "C" fn reg_set_init(ctx: *mut c_void, init: Option<InitFn>, init_ctx: *mut c_void) {
    let state = &mut *(ctx as *mut RegistrarState);
    state.init = init.map(|init| Entry { init, ctx: Ctx(init_ctx) });
}

fn make_c_registrar(state: &mut RegistrarState) -> CRegistrar {
    CRegistrar {
        struct_size: std::mem::size_of::<CRegistrar>() as u32,
        abi_version: ABI_VERSION,
        ctx: (state as *mut RegistrarState).cast(),
        set_name: reg_set_name,
        set_version: reg_set_version,
        add_game: reg_add_game,
        set_min_srs: reg_set_min_srs,
        provide_service: reg_provide_service,
        use_service: reg_use_service,
        optional_service: reg_optional_service,
        set_init: reg_set_init,
    }
}

fn collect_registration(
    order: PluginOrder,
    file: String,
    run: impl FnOnce(&mut CRegistrar) -> HRESULT,
) -> Result<Candidate<Entry>, String> {
    let mut state = RegistrarState::default();
    let mut c_reg = make_c_registrar(&mut state);
    let hr = run(&mut c_reg);
    if hr == E_NOTIMPL {
        return Err("it was made for another version of srs".into());
    }
    if hr != S_OK {
        return Err(format!("register returned 0x{:08x}", hr as u32));
    }
    let entry = state.init.ok_or("it has no init")?;
    let file = if file.is_empty() { state.name.clone() } else { file };
    Ok(Candidate {
        order,
        file,
        name: state.name,
        version: state.version,
        games: state.games,
        provides: state.provides,
        uses: state.uses,
        optional: state.optional,
        imports: state.imports,
        min_srs: state.min_srs,
        parent: None,
        entry,
    })
}

impl Candidate<Entry> {
    fn spec(&self) -> Spec {
        Spec {
            order: self.order,
            file: self.file.clone(),
            name: self.name.clone(),
            provides: self.provides.clone(),
            imports: self.imports.clone(),
            parent: self.parent.clone(),
            init: self.entry.init,
            init_ctx: self.entry.ctx,
        }
    }
}

/// How to start a plugin that is part of this program.
#[cfg(test)]
pub fn builtin_spec(register: impl FnOnce(&mut Registrar<'_>)) -> Spec {
    collect_builtin(PluginOrder::builtin(0, 0), register).spec()
}

fn collect_builtin(
    order: PluginOrder,
    register: impl FnOnce(&mut Registrar<'_>),
) -> Candidate<Entry> {
    collect_registration(order, String::new(), |c_reg| {
        let mut reg = unsafe { Registrar::from_raw(c_reg) };
        register(&mut reg);
        S_OK
    })
    .expect("built-in plugin registration failed")
}

/// A `u32` that tells the plugin's ABI version before anything in it is called.
const ABI_EXPORT: &str = "srs_plugin_abi";
/// What plugins exported before there was `srs_plugin_abi`, that is up to ABI 4.
const OLD_EXPORTS: [&str; 3] = ["srs_plugin_register", "srs_plugin_info", "srs_plugin_init"];

fn wrong_abi(version: Option<u32>) -> String {
    match version {
        Some(v) if v > ABI_VERSION => format!(
            "it was made for a newer srs (plugin ABI {v}, this srs has {ABI_VERSION}), please \
             update srs"
        ),
        _ => format!(
            "it was made for an older srs (plugin ABI {}, this srs has {ABI_VERSION}), please \
             update the plugin",
            version.map_or("4 or older".into(), |v| v.to_string())
        ),
    }
}

/// Loads a DLL that exports `srs_plugin_register`. `Err` says why it is not used.
fn load_native(path: &Path) -> Result<Candidate<Entry>, String> {
    let lib = Library::load(path)?;
    let version = unsafe { lib.symbol::<*const u32>(ABI_EXPORT) }.ok_or("it has no ABI version")?;
    match unsafe { version.read_unaligned() } {
        ABI_VERSION => {}
        other => return Err(wrong_abi(Some(other))),
    }
    let register =
        unsafe { lib.symbol::<RegisterFn>("srs_plugin_register") }.ok_or("it has no register")?;
    collect_registration(PluginOrder::external(0, 0), file_name(path), |c_reg| unsafe {
        register(c_reg)
    })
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
    collect_registration(PluginOrder::external(0, 0), file_name(&file.path), |c_reg| unsafe {
        (loader.callback)(loader.ctx.get(), &c_file, c_reg)
    })
    .ok()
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
fn objection<E>(
    plugin: &Candidate<E>,
    bus: Option<&Bus>,
    doc: &TomlDoc,
    game_id: &str,
) -> Option<String> {
    let key = |key: &str| format!("plugin.{}.{key}", plugin.name);
    let valid = !plugin.name.is_empty()
        && !plugin.name.contains(' ')
        && plugin.name.split('.').all(|seg| !seg.is_empty());
    if !valid {
        return Some(format!("'{}' is not a valid name", plugin.name));
    }
    let mut enabled = true;
    let mut prefix = String::new();
    for seg in plugin.name.split('.') {
        if !prefix.is_empty() {
            prefix.push('.');
        }
        prefix.push_str(seg);
        let enable_key = format!("plugin.{prefix}.enable");
        enabled = match bus {
            Some(bus) => config::query_bool(bus, doc, &enable_key, enabled),
            None => doc.get_bool(&enable_key, enabled),
        };
    }
    if !enabled {
        return Some("it is disabled".into());
    }
    let own_games = doc.get_string_list(&key("games"));
    let games = if own_games.is_empty() { &plugin.games } else { &own_games };
    if !game_id.is_empty() && !games.is_empty() && !games.iter().any(|g| g == game_id) {
        return Some(format!("it is only for {}", games.join(", ")));
    }
    if parse_version(&plugin.min_srs) > SRS_VERSION {
        return Some(format!("it needs srs {} or newer", plugin.min_srs));
    }
    None
}

/// Starts plugins in a single flat topological pass, respecting:
/// - `uses` (required global services)
/// - `optional` (best-effort wait if a waiting plugin provides that service)
/// - `provides` conflicts (higher-order plugin starts first to win `provide_service`; if it
///   fails, lower-order providers run as automatic fallback).
fn start_in_order<E>(
    provided: &mut BTreeSet<String>,
    mut waiting: Vec<Candidate<E>>,
    mut start: impl FnMut(Candidate<E>) -> Option<Vec<Candidate<E>>>,
) -> Vec<(Candidate<E>, String)> {
    loop {
        waiting.sort_by_key(|p| p.order);
        let base_ready = |p: &Candidate<E>| p.uses.iter().all(|s| provided.contains(s));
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
                (0..waiting.len()).find(|&i| base_ready(&waiting[i]) && !deferred_by_provider(i))
            })
            .or_else(|| (0..waiting.len()).find(|&i| base_ready(&waiting[i])));

        let Some(next) = next else {
            break;
        };
        let plugin = waiting.remove(next);
        let provides = plugin.provides.clone();
        if let Some(more) = start(plugin) {
            for svc in provides {
                provided.insert(svc);
            }
            waiting.extend(more);
        }
    }
    let future_services: BTreeSet<String> =
        waiting.iter().flat_map(|p| p.provides.iter().cloned()).collect();
    let why = |plugin: &Candidate<E>| {
        if let Some(missing) =
            plugin.uses.iter().find(|s| !provided.contains(*s) && !future_services.contains(*s))
        {
            return format!("it uses service '{missing}', which no plugin provides");
        }
        let deps: Vec<_> = plugin.uses.iter().map(|s| format!("service:{s}")).collect();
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
    unknown: Vec<(usize, Unknown)>,
    /// Plugins are numbered as they start: loaders of those below have been asked.
    loaders_asked: usize,
    idle: Vec<String>,
}

impl Startup {
    fn reject(&mut self, plugin: Candidate<Entry>, why: &str) {
        dprintf!("Plugins: {} is not used: {why}\n", plugin.file);
        self.idle.push(plugin.name);
    }

    fn prepare_external(&self, mut plugin: Candidate<Entry>, position: usize) -> Candidate<Entry> {
        plugin.order = PluginOrder::external(0, position);
        plugin
    }

    fn scan(&mut self) -> Vec<Candidate<Entry>> {
        let mut plugins = Vec::new();
        for (position, path) in find_files().into_iter().enumerate() {
            let is_dll = path.extension().is_some_and(|e| e.eq_ignore_ascii_case("dll"));
            let dll = match is_dll {
                true => std::fs::read(&path).map_or(Dll::Invalid, |bytes| inspect(&bytes)),
                false => Dll::Exports(Vec::new()),
            };
            let result = match dll {
                Dll::Exports(exports) if exports.iter().any(|e| e == ABI_EXPORT) => {
                    load_native(&path)
                }
                Dll::Exports(exports)
                    if exports.iter().any(|e| OLD_EXPORTS.contains(&e.as_str())) =>
                {
                    Err(wrong_abi(None))
                }
                Dll::Exports(exports) => {
                    self.unknown.push((position, Unknown { path, exports }));
                    continue;
                }
                Dll::WrongArchitecture => Err("it is not a 64-bit DLL".to_string()),
                Dll::Invalid => Err("it is not a DLL".to_string()),
            };
            match result {
                Ok(plugin) => plugins.push(self.prepare_external(plugin, position)),
                Err(why) => dprintf!("Plugins: {} is not used: {why}\n", file_name(&path)),
            }
        }
        plugins
    }

    fn ask_loaders(&mut self) -> Vec<Candidate<Entry>> {
        let mut plugins = Vec::new();
        let loaders = self.context.loaders.lock().unwrap().clone();
        for loader in &loaders {
            if loader.plugin.id < self.loaders_asked {
                continue;
            }
            self.loaders_asked = loader.plugin.id + 1;
            for (position, file) in std::mem::take(&mut self.unknown) {
                match load_hosted(loader, &file) {
                    Some(mut plugin) => {
                        plugin.parent = Some(loader.plugin.name.clone());
                        plugins.push(self.prepare_external(plugin, position));
                    }
                    None => self.unknown.push((position, file)),
                }
            }
        }
        plugins
    }

    fn start(&mut self, plugin: Candidate<Entry>) -> Option<Vec<Candidate<Entry>>> {
        // Built-in provider whose services were all already provided by a higher-priority plugin:
        // skip cleanly without failing.
        if !plugin.order.external
            && !plugin.provides.is_empty()
            && plugin.provides.iter().all(|svc| self.context.bus.service_provider(svc).is_some())
        {
            if let Some(svc) = plugin.provides.first() {
                if let Some(owner) = self.context.bus.service_provider(svc) {
                    dprintf!(
                        "Plugins: {} skipped: service '{svc}' is provided by '{owner}'\n",
                        plugin.name
                    );
                }
            }
            return Some(Vec::new());
        }

        // Once `config` is available, enforce `[plugin.<name>] enable`, `games`, and `min_srs`
        // before running `init` so disabled or wrong-game plugins never execute.
        if self.context.bus.service("config").is_some() {
            let doc = self.context.doc();
            let game_id = self.context.game_id_str();
            if let Some(why) = objection(&plugin, Some(self.context.bus), &doc, &game_id) {
                self.reject(plugin, &why);
                return None;
            }
        } else if parse_version(&plugin.min_srs) > SRS_VERSION {
            let why = format!("it needs srs {} or newer", plugin.min_srs);
            self.reject(plugin, &why);
            return None;
        }

        let spec = Arc::new(plugin.spec());
        let Candidate { order, file, name, version, .. } = plugin;
        let ok = self.context.instances.start(self.context, spec);
        if ok && order.external {
            dprintf!("Plugins: {file} runs as '{name}' {version}\n");
        }
        if !ok {
            self.idle.push(name);
            return None;
        }
        // The built-in `config` did this itself. With any other, everything below that reads
        // settings on the host side (`games`, `min_srs`, `enable`) has to go through the service.
        if order.external && self.context.bus.service_provider("config").as_deref() == Some(&name) {
            self.context.set_doc(Arc::new(config::snapshot(self.context.bus)));
            let doc = self.context.doc();
            let game_id = config::query_str(self.context.bus, &doc, "platform.game_id", "SDEZ");
            self.context.set_game_id(&game_id);
        }
        Some(self.ask_loaders())
    }
}

/// Output of the unified single-pass plugin startup.
pub struct LoadedPlugins {
    pub doc: Arc<TomlDoc>,
    pub game_id: String,
    pub idle: Vec<String>,
    pub(crate) context: &'static Context,
}

impl LoadedPlugins {
    /// Lets plugins clean up before srs exits.
    pub fn stopper(&self) -> impl FnOnce() {
        let context = self.context;
        move || context.instances.stop_all(context)
    }
}

/// Loads all built-in plugins (`auto`, `config`, `emulate`, `launch`, 7 hardware device plugins,
/// game plugins, `legacy`) and all external plugins in a single flat topological pass.
pub fn load_plugins(bus: &'static Bus, config_path: &Path) -> LoadedPlugins {
    let context: &'static Context = Box::leak(Box::new(Context::new(
        bus,
        Arc::new(TomlDoc::default()),
        "",
    )));
    let mut startup = Startup { context, unknown: Vec::new(), loaders_asked: 0, idle: Vec::new() };
    let mut plugins = startup.scan();

    // Tier 0: core infrastructure (`auto` -> `config` -> `emulate`, `launch`)
    plugins.push(collect_builtin(PluginOrder::builtin(0, 0), auto::register));

    let cfg_path = config_path.to_path_buf();
    plugins.push(collect_builtin(PluginOrder::builtin(0, 1), move |reg| {
        config::register(reg, &cfg_path, context);
    }));

    plugins.push(collect_builtin(PluginOrder::builtin(0, 2), |reg| {
        devices::register(reg);
    }));

    plugins.push(collect_builtin(PluginOrder::builtin(0, 3), launch::register));

    // Tier 1: `emulate.*` built-in device & subsystem emulators
    for (idx, register) in emulate::register_all().into_iter().enumerate() {
        plugins.push(collect_builtin(PluginOrder::builtin(1, idx), register));
    }

    // Tier 2: `game.*` cabinet control plugins (`game.mai2`, `game.mu3`, `game.chusan`, `game.chuni`)
    for (idx, game) in games::ALL.iter().enumerate() {
        plugins.push(collect_builtin(PluginOrder::builtin(2, idx), game.register));
    }

    // Tier 3: `legacy` loader for old aimeio / mai2io DLLs
    plugins.push(collect_builtin(PluginOrder::builtin(3, 0), legacy::register));

    let mut provided = BTreeSet::new();
    for (plugin, why) in start_in_order(&mut provided, plugins, |p| startup.start(p))
    {
        startup.reject(plugin, &why);
    }

    for (_, file) in &startup.unknown {
        if !file.exports.is_empty() {
            dprintf!("Plugins: {} is not used: it is not a plugin\n", file_name(&file.path));
        }
    }

    // Touch `[plugin.auto]` keys on the final doc so auto config never triggers unused warnings.
    let loaded = context.doc();
    let used = loaded.used_keys(); // Before the snapshot reads everything
    let doc = Arc::new(config::snapshot(bus));
    for key in used {
        doc.mark_used(&key);
    }
    for key in doc.unused_keys() {
        // Only the built-in `config` knows which settings plugins have read.
        let untracked = context.bus.service_provider("config").as_deref() != Some("config")
            && key.starts_with("plugin.");
        if untracked || loaded.keys_with_prefix(key).first() != Some(&key) {
            doc.mark_used(key);
        }
    }
    let _ = doc.get_bool("plugin.auto.enable", true);
    let _ = doc.get_bool("plugin.auto.write_file", true);

    // Flush any missing external-plugin defaults captured during startup into `srs.toml`.
    auto::flush_defaults(bus);

    // Resolve final game_id (supporting external `config` overrides via Service("config")).
    let game_id = config::query_str(bus, &doc, "platform.game_id", "SDEZ");
    context.set_game_id(&game_id);

    launch::emit_config_resolved(bus, &config_path.to_string_lossy());
    bus.log_handlers();

    LoadedPlugins { doc, game_id, idle: startup.idle, context }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(text: &str) -> Vec<String> {
        text.split_whitespace().map(String::from).collect()
    }

    fn plugin(name: &str) -> Candidate<()> {
        Candidate {
            order: PluginOrder::external(0, 0),
            file: format!("{name}.dll"),
            name: name.to_string(),
            version: String::new(),
            games: Vec::new(),
            provides: Vec::new(),
            uses: Vec::new(),
            optional: Vec::new(),
            imports: Vec::new(),
            min_srs: String::new(),
            parent: None,
            entry: (),
        }
    }

    #[test]
    fn plugins_start_after_services_they_use() {
        let mut a = plugin("a");
        a.uses = words("svc_c core");
        let b = plugin("b");
        let mut c = plugin("c");
        c.provides = words("svc_c");
        let mut d = plugin("d");
        d.uses = words("gone");
        let mut e = plugin("e");
        e.provides = words("svc_e");
        e.uses = words("svc_f");
        let mut f = plugin("f");
        f.provides = words("svc_f");
        f.uses = words("svc_e");
        let mut g = plugin("g");
        g.uses = words("svc_broken");
        let mut broken = plugin("broken");
        broken.provides = words("svc_broken");

        let mut started = Vec::new();
        let mut provided = BTreeSet::from(["core".to_string()]);
        let failed = start_in_order(&mut provided, vec![a, b, c, d, e, f, g, broken], |p| {
            started.push(p.name.clone());
            match p.name.as_str() {
                "broken" => None,
                "c" => Some(vec![plugin("script")]),
                _ => Some(Vec::new()),
            }
        });
        assert_eq!(started, ["b", "c", "a", "broken", "script"]);
        let failed: Vec<_> = failed.iter().map(|(p, why)| format!("{}: {why}", p.name)).collect();
        assert_eq!(
            failed,
            [
                "d: it uses service 'gone', which no plugin provides",
                "e: it waits in vain for service:svc_f",
                "f: it waits in vain for service:svc_e",
                "g: it uses service 'svc_broken', which no plugin provides",
            ]
        );
    }

    #[test]
    fn service_provides_uses_optional_and_priority_resolution() {
        let mut consumer = plugin("ui");
        consumer.uses = words("net");
        consumer.optional = words("hinata.remote");

        let mut low_net = plugin("net_default");
        low_net.provides = words("net");
        low_net.order = PluginOrder::external(0, 0);

        let mut high_net = plugin("net_custom");
        high_net.provides = words("net");
        high_net.order = PluginOrder::external(0, 1);

        let mut hinata = plugin("hinata");
        hinata.provides = words("hinata.remote");
        hinata.uses = words("nfc");
        hinata.order = PluginOrder::external(0, 2);

        let mut orphan = plugin("orphan");
        orphan.uses = words("missing_svc");

        let mut started = Vec::new();
        let mut base_services = BTreeSet::from(["nfc".to_string()]);
        let failed = start_in_order(
            &mut base_services,
            vec![consumer, low_net, high_net, hinata, orphan],
            |p| {
                started.push(p.name.clone());
                Some(Vec::new())
            },
        );
        let pos = |n: &str| started.iter().position(|x| x == n).unwrap();
        assert!(pos("net_custom") < pos("net_default"));
        assert!(pos("net_custom") < pos("ui"));
        assert!(pos("hinata") < pos("ui"));
        assert_eq!(failed.len(), 1);
        assert_eq!(failed[0].0.name, "orphan");
    }

    #[test]
    fn plugins_say_where_they_belong_and_users_have_the_last_word() {
        let mut p = plugin("a");
        p.games = words("SDEZ SDGA");
        let check = |p: &Candidate<()>, config: &str, game: &str| {
            objection(p, None, &TomlDoc::parse(config), game).is_none()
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
        let mut builtin_nfc = plugin("nfc");
        builtin_nfc.provides = words("nfc");
        builtin_nfc.order = PluginOrder::builtin(1, 0);

        let mut custom_nfc = plugin("custom_nfc");
        custom_nfc.provides = words("nfc");
        custom_nfc.order = PluginOrder::external(0, 0);

        let mut consumer = plugin("consumer");
        consumer.uses = words("nfc");
        consumer.order = PluginOrder::external(0, 1);

        let mut started = Vec::new();
        let mut provided = BTreeSet::new();
        let failed = start_in_order(
            &mut provided,
            vec![builtin_nfc, custom_nfc, consumer],
            |p| {
                started.push(p.name.clone());
                Some(Vec::new())
            },
        );
        assert!(failed.is_empty());
        assert_eq!(started, ["custom_nfc", "nfc", "consumer"]);

        let mut builtin_nfc = plugin("nfc");
        builtin_nfc.provides = words("nfc");
        builtin_nfc.order = PluginOrder::builtin(1, 0);
        let mut broken_nfc = plugin("broken_nfc");
        broken_nfc.provides = words("nfc");
        broken_nfc.order = PluginOrder::external(0, 0);
        let mut consumer = plugin("consumer");
        consumer.uses = words("nfc");
        consumer.order = PluginOrder::external(0, 1);

        let mut started = Vec::new();
        let mut provided = BTreeSet::new();
        let failed = start_in_order(
            &mut provided,
            vec![builtin_nfc, broken_nfc, consumer],
            |p| {
                started.push(p.name.clone());
                if p.name == "broken_nfc" { None } else { Some(Vec::new()) }
            },
        );
        assert!(failed.is_empty());
        assert_eq!(started, ["broken_nfc", "nfc", "consumer"]);
    }

    #[test]
    fn single_flat_topology_orders_auto_config_devices_and_external_overrides() {
        let mut b_auto = plugin("auto");
        b_auto.provides = words("auto");
        b_auto.order = PluginOrder::builtin(0, 0);

        let mut b_config = plugin("config");
        b_config.provides = words("config");
        b_config.optional = words("auto");
        b_config.order = PluginOrder::builtin(0, 1);

        let mut b_emulate = plugin("emulate");
        b_emulate.provides = words("emulate");
        b_emulate.uses = words("config");
        b_emulate.order = PluginOrder::builtin(0, 2);

        let mut ext_config = plugin("ini_config");
        ext_config.provides = words("config");
        ext_config.optional = words("auto");
        ext_config.order = PluginOrder::external(0, 0);

        let mut ext_user = plugin("pad");
        ext_user.uses = words("config emulate");
        ext_user.order = PluginOrder::external(0, 1);

        let mut started = Vec::new();
        let mut provided = BTreeSet::new();
        let failed = start_in_order(
            &mut provided,
            vec![b_auto, b_config, b_emulate, ext_config, ext_user],
            |p| {
                started.push(p.name.clone());
                Some(Vec::new())
            },
        );
        assert!(failed.is_empty());
        let pos = |n: &str| started.iter().position(|x| x == n).unwrap();
        // auto runs first -> external ini_config beats built-in config -> emulate -> pad
        assert!(pos("auto") < pos("ini_config"));
        assert!(pos("ini_config") < pos("config"));
        assert!(pos("ini_config") < pos("emulate"));
        assert!(pos("emulate") < pos("pad"));
    }
    #[test]
    fn namespace_enable_cascades_and_allows_child_override() {
        let check = |p: &Candidate<()>, cfg: &str, game: &str| objection(p, None, &TomlDoc::parse(cfg), game).is_none();
        let p_nfc = plugin("emulate.nfc");
        let p_io4 = plugin("emulate.io4");
        let p_nested = plugin("emulate.ext.nfc");
        let p_other = plugin("game.mai2");

        // Disabled at parent namespace cascades to all descendants.
        let cfg = "[plugin.emulate]\nenable = false\n";
        assert!(!check(&p_nfc, cfg, "SDEZ"));
        assert!(!check(&p_io4, cfg, "SDEZ"));
        assert!(!check(&p_nested, cfg, "SDEZ"));
        assert!(check(&p_other, cfg, "SDEZ"));

        // Child re-enable overrides parent disable; sibling remains disabled.
        let cfg = "[plugin.emulate]\nenable = false\n[plugin.emulate.nfc]\nenable = true\n";
        assert!(check(&p_nfc, cfg, "SDEZ"));
        assert!(!check(&p_io4, cfg, "SDEZ"));

        // Intermediate namespace disable cascades to its subtree only.
        let cfg = "[plugin.emulate.ext]\nenable = false\n";
        assert!(!check(&p_nested, cfg, "SDEZ"));
        assert!(check(&p_nfc, cfg, "SDEZ"));

        // Invalid dotted names are rejected.
        assert!(!check(&plugin(".leading"), "", "SDEZ"));
        assert!(!check(&plugin("trailing."), "", "SDEZ"));
        assert!(!check(&plugin("empty..seg"), "", "SDEZ"));
    }
}
