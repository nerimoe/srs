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
use crate::host::{Context, Ctx, Loader, Version};
use crate::instances::{self, Spec};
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

/// A file that is not a plugin itself, but maybe some loader knows it.
pub struct Unknown {
    path: PathBuf,
    exports: Vec<String>,
    order: PluginOrder,
}

impl Unknown {
    /// Others may be anything, so there is no need to mention them.
    pub fn is_dll(&self) -> bool {
        !self.exports.is_empty()
    }

    pub fn file_name(&self) -> String {
        file_name(&self.path)
    }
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
    resident: bool,
    min_srs: String,
    init: Option<(InitFn, Ctx)>,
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
    state.uses.push(name);
    state.uses.len() as u32
}

unsafe extern "C" fn reg_set_resident(ctx: *mut c_void) {
    (*(ctx as *mut RegistrarState)).resident = true;
}

unsafe extern "C" fn reg_set_init(ctx: *mut c_void, init: Option<InitFn>, init_ctx: *mut c_void) {
    let state = &mut *(ctx as *mut RegistrarState);
    state.init = init.map(|init| (init, Ctx(init_ctx)));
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
        set_resident: reg_set_resident,
        set_init: reg_set_init,
    }
}

fn collect_registration(
    order: PluginOrder,
    file: String,
    run: impl FnOnce(&mut CRegistrar) -> HRESULT,
) -> Result<Spec, String> {
    let mut state = RegistrarState::default();
    let mut c_reg = make_c_registrar(&mut state);
    let hr = run(&mut c_reg);
    if hr == E_NOTIMPL {
        return Err("it was made for another version of srs".into());
    }
    if hr != S_OK {
        return Err(format!("register returned 0x{:08x}", hr as u32));
    }
    let (init, init_ctx) = state.init.ok_or("it has no init")?;
    let file = if file.is_empty() { state.name.clone() } else { file };
    Ok(Spec {
        order,
        file,
        name: state.name,
        version: state.version,
        games: state.games,
        min_srs: state.min_srs,
        provides: state.provides,
        uses: state.uses,
        resident: state.resident,
        init,
        init_ctx,
    })
}

/// How to start a plugin that is part of this program.
#[cfg(test)]
pub fn builtin_spec(register: impl FnOnce(&mut Registrar<'_>)) -> Spec {
    collect_builtin(PluginOrder::builtin(0, 0), register)
}

fn collect_builtin(
    order: PluginOrder,
    register: impl FnOnce(&mut Registrar<'_>),
) -> Spec {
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
fn load_native(path: &Path, order: PluginOrder) -> Result<Spec, String> {
    let lib = Library::load(path)?;
    let version = unsafe { lib.symbol::<*const u32>(ABI_EXPORT) }.ok_or("it has no ABI version")?;
    match unsafe { version.read_unaligned() } {
        ABI_VERSION => {}
        other => return Err(wrong_abi(Some(other))),
    }
    let register =
        unsafe { lib.symbol::<RegisterFn>("srs_plugin_register") }.ok_or("it has no register")?;
    collect_registration(order, file_name(path), |c_reg| unsafe {
        register(c_reg)
    })
}

/// Asks a loader whether it can make a plugin out of a file.
pub fn load_hosted(loader: &Loader, file: &Unknown) -> Option<Spec> {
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
    collect_registration(file.order, file_name(&file.path), |c_reg| unsafe {
        (loader.callback)(loader.ctx.get(), &c_file, c_reg)
    })
    .ok()
}

fn file_name(path: &Path) -> String {
    path.file_name().unwrap_or_default().to_string_lossy().into_owned()
}

pub fn parse_version(text: &str) -> Version {
    let mut parts = text.split('.').map(|part| part.parse().unwrap_or(0));
    let mut next = || parts.next().unwrap_or(0);
    (next(), next(), next())
}

/// Says why a plugin should not run here, if so.
pub fn objection(context: &Context, plugin: &Spec) -> Option<String> {
    let basic = plugin.provides.iter().any(|s| s == "auto" || s == "config");
    // These are there before the settings are.
    if basic || context.bus.service("config").is_none() {
        return None;
    }
    let doc = context.doc();
    let enabled = |key: &str, default| config::query_bool(context.bus, &doc, key, default);
    objection_by(plugin, enabled, &doc, &context.game_id_str())
}

fn objection_by(
    plugin: &Spec,
    enabled: impl Fn(&str, bool) -> bool,
    doc: &TomlDoc,
    game_id: &str,
) -> Option<String> {
    let valid = !plugin.name.is_empty()
        && !plugin.name.contains(' ')
        && plugin.name.split('.').all(|seg| !seg.is_empty());
    if !valid {
        return Some(format!("'{}' is not a valid name", plugin.name));
    }
    let mut wanted = true;
    let mut prefix = String::new();
    for seg in plugin.name.split('.') {
        if !prefix.is_empty() {
            prefix.push('.');
        }
        prefix.push_str(seg);
        wanted = enabled(&format!("plugin.{prefix}.enable"), wanted);
    }
    if !wanted {
        return Some("it is disabled".into());
    }
    let own_games = doc.get_string_list(&format!("plugin.{}.games", plugin.name));
    let games = if own_games.is_empty() { &plugin.games } else { &own_games };
    if !game_id.is_empty() && !games.is_empty() && !games.iter().any(|g| g == game_id) {
        return Some(format!("it is only for {}", games.join(", ")));
    }
    None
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

/// Looks at everything in the plugins folder.
fn scan() -> (Vec<Spec>, Vec<Unknown>) {
    let (mut plugins, mut unknown) = (Vec::new(), Vec::new());
    for (position, path) in find_files().into_iter().enumerate() {
        let order = PluginOrder::external(0, position);
        let is_dll = path.extension().is_some_and(|e| e.eq_ignore_ascii_case("dll"));
        let dll = match is_dll {
            true => std::fs::read(&path).map_or(Dll::Invalid, |bytes| inspect(&bytes)),
            false => Dll::Exports(Vec::new()),
        };
        let result = match dll {
            Dll::Exports(exports) if exports.iter().any(|e| e == ABI_EXPORT) => {
                load_native(&path, order)
            }
            Dll::Exports(exports) if exports.iter().any(|e| OLD_EXPORTS.contains(&e.as_str())) => {
                Err(wrong_abi(None))
            }
            Dll::Exports(exports) => {
                unknown.push(Unknown { path, exports, order });
                continue;
            }
            Dll::WrongArchitecture => Err("it is not a 64-bit DLL".to_string()),
            Dll::Invalid => Err("it is not a DLL".to_string()),
        };
        match result {
            Ok(plugin) => plugins.push(plugin),
            Err(why) => dprintf!("Plugins: {} is not used: {why}\n", file_name(&path)),
        }
    }
    (plugins, unknown)
}

/// Output of the plugin startup.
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
/// game plugins, `legacy`) and all external plugins, and starts those that can run. From then on
/// they follow changes of `config_path`.
pub fn load_plugins(bus: &'static Bus, config_path: &Path) -> LoadedPlugins {
    let context: &'static Context = Box::leak(Box::new(Context::new(
        bus,
        Arc::new(TomlDoc::default()),
        "",
    )));
    let (mut plugins, unknown) = scan();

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

    context.instances.add(plugins);
    context.instances.add_unknown(unknown);
    context.instances.settle(context);
    for file in context.instances.unknown_files() {
        dprintf!("Plugins: {file} is not used: it is not a plugin\n");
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
    // That is nothing new to the plugins, so it must not look like a change later.
    if bus.service_provider("config").as_deref() == Some("config") {
        config::reload(context, config_path);
    }

    // Resolve final game_id (supporting external `config` overrides via Service("config")).
    let game_id = config::query_str(bus, &doc, "platform.game_id", "SDEZ");
    context.set_game_id(&game_id);

    launch::emit_config_resolved(bus, &config_path.to_string_lossy());
    bus.log_handlers();

    instances::watch(context, config_path.to_path_buf());
    LoadedPlugins { doc, game_id, idle: context.instances.idle(), context }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plugin(name: &str) -> Spec {
        builtin_spec(|reg| {
            reg.name(name);
            reg.on_init(|_| Ok(()));
        })
    }

    #[test]
    fn plugins_say_where_they_belong_and_users_have_the_last_word() {
        let mut p = plugin("a");
        p.games = vec!["SDEZ".into(), "SDGA".into()];
        let check = |p: &Spec, config: &str, game: &str| {
            let doc = TomlDoc::parse(config);
            objection_by(p, |key, default| doc.get_bool(key, default), &doc, game).is_none()
        };
        assert!(check(&p, "", "SDGA"));
        assert!(!check(&p, "", "SDDT"));
        assert!(check(&p, "[plugin.a]\ngames = ['SDDT']", "SDDT"));
        assert!(!check(&p, "[plugin.a]\nenable = false", "SDEZ"));
    }

    #[test]
    fn namespace_enable_cascades_and_allows_child_override() {
        let check = |p: &Spec, cfg: &str, game: &str| {
            let doc = TomlDoc::parse(cfg);
            objection_by(p, |key, default| doc.get_bool(key, default), &doc, game).is_none()
        };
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
