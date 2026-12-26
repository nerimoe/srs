use std::ffi::{c_void, CStr, CString};
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::SystemTime;

use windows_sys::core::HRESULT;
use windows_sys::Win32::Foundation::{GetLastError, HMODULE, S_OK};
use windows_sys::Win32::System::LibraryLoader::{
    AddDllDirectory, GetProcAddress, LoadLibraryExW, LOAD_LIBRARY_SEARCH_DEFAULT_DIRS,
    LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR,
};

use bus::{Bus, PluginOrder};
use srs_plugin::abi::{
    CFile, CRegistrar, CSetting, InitFn, RegisterFn, Str, ABI_VERSION, E_NOTIMPL, SETTING_ADVANCED,
    SETTING_HIDDEN, SETTING_SECRET,
};
use srs_plugin::interface::{self, CInterface, Shape};
use srs_plugin::plugin::register;
use srs_plugin::Registrar;
use winhook::dprintf;
use winhook::toml::{TomlDoc, TomlValue};

use crate::config::{Level, Setting, Text, SECTION};
use crate::core::{self, Core, CoreBridge};
use crate::exports::{exported, inspect, Dll};
use crate::host::{Context, Loader, UserData, Version};
use crate::instances::{self, Spec};
use crate::{
    allnet, amdaemon, amvideo, auto, clock, config, data, devices, display, dns, duolinguo, dvd,
    emulate, frame, games, http, keyboard, keychip, launch, legacy, manage, mux, netenv, patch,
    pcbid, real, relay, system, system_info, update, vfs, webui, windows,
};

/// A loaded plugin DLL. Never unloaded: it may have threads running, or callbacks in flight.
pub struct Library(HMODULE);

impl Library {
    /// Loads a copy of `path`, so that it can be replaced while it runs. DLLs next to `path` are
    /// found, too. The copy stays, as the DLL is never unloaded.
    pub fn load_copy(path: &Path) -> Result<Self, String> {
        static COPIES: AtomicUsize = AtomicUsize::new(0);
        static FOLDERS: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());
        let dir = copies();
        std::fs::create_dir_all(&dir).map_err(|e| format!("cannot copy it: {e}"))?;
        let n = COPIES.fetch_add(1, Ordering::SeqCst);
        let copy = dir.join(format!("{n}-{}", file_name(path)));
        std::fs::copy(path, &copy).map_err(|e| format!("cannot copy it: {e}"))?;
        if let Some(folder) = path.parent() {
            let mut folders = FOLDERS.lock().unwrap();
            if !folders.iter().any(|f| f == folder) {
                let wide: Vec<u16> = folder.as_os_str().encode_wide().chain([0]).collect();
                unsafe { AddDllDirectory(wide.as_ptr()) };
                folders.push(folder.to_path_buf());
            }
        }
        let wide: Vec<u16> = copy.as_os_str().encode_wide().chain([0]).collect();
        let flags = LOAD_LIBRARY_SEARCH_DEFAULT_DIRS | LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR;
        let module = unsafe { LoadLibraryExW(wide.as_ptr(), std::ptr::null_mut(), flags) };
        if module.is_null() {
            let code = unsafe { GetLastError() };
            return Err(format!(
                "cannot load it: {}",
                std::io::Error::from_raw_os_error(code as i32)
            ));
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

/// Where the copies of [`Library::load_copy`] are, for this srs. Those of earlier ones are removed,
/// as far as they are not in use.
fn copies() -> PathBuf {
    static DIR: OnceLock<PathBuf> = OnceLock::new();
    DIR.get_or_init(|| {
        let all = std::env::temp_dir().join("srs-plugins");
        let stale = std::time::Duration::from_secs(60);
        for old in std::fs::read_dir(&all).into_iter().flatten().flatten() {
            let expired = old
                .metadata()
                .and_then(|m| m.modified())
                .is_ok_and(|t| t.elapsed().is_ok_and(|d| d > stale));
            if expired {
                let _ = std::fs::remove_dir_all(old.path());
            }
        }
        all.join(std::process::id().to_string())
    })
    .clone()
}

/// When a file was last written, and how long it is.
pub type Stamp = Option<(SystemTime, u64)>;

pub fn stamp(path: &Path) -> Stamp {
    let meta = std::fs::metadata(path).ok()?;
    Some((meta.modified().ok()?, meta.len()))
}

/// The DLL that a plugin has been loaded from, as it was then. Once it changes, the plugin starts
/// again from it, see [`Library::load_copy`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Source {
    pub path: PathBuf,
    pub stamp: Stamp,
}

/// DLLs that have been replaced for the next start of srs, as they are now: until then, the
/// plugins from them go on as they are, instead of starting again from the new one.
static DEFERRED: Mutex<Vec<(PathBuf, Stamp)>> = Mutex::new(Vec::new());

/// The DLL at `path` is about to be replaced by one with `stamp`, for the next start of srs. Say so
/// before replacing it, so that srs never starts the new one before then.
pub fn defer(path: &Path, stamp: Stamp) {
    let mut deferred = DEFERRED.lock().unwrap();
    deferred.retain(|(p, _)| p != path);
    deferred.push((path.to_path_buf(), stamp));
}

/// The DLL at `path` has not been replaced after all.
pub fn undefer(path: &Path) {
    DEFERRED.lock().unwrap().retain(|(p, _)| p != path);
}

/// Whether the DLL at `path`, as it is at `stamp`, is for the next start of srs.
pub fn deferred(path: &Path, stamp: Stamp) -> bool {
    DEFERRED.lock().unwrap().iter().any(|(p, s)| p == path && *s == stamp)
}

/// A file that is not a plugin itself, but maybe some loader knows it.
pub struct Unknown {
    path: PathBuf,
    exports: Vec<String>,
    order: PluginOrder,
    /// For a plugin of srs that srs does not load itself, why not.
    why: Option<String>,
    /// And what it says of itself in its file, if anything.
    said: Option<CInterface>,
}

impl Unknown {
    #[cfg(test)]
    pub fn for_test(path: impl Into<PathBuf>, exports: Vec<String>) -> Self {
        let order = PluginOrder::external(0, 0);
        Self { path: path.into(), exports, order, why: None, said: None }
    }

    /// A plugin of srs that srs does not load, which says this of itself in its file.
    #[cfg(test)]
    pub fn plugin_for_test(path: impl Into<PathBuf>, said: CInterface) -> Self {
        let why = Some("it is for another interface".to_string());
        Self { why, said: Some(said), ..Self::for_test(path, vec![REGISTER.into()]) }
    }

    /// A plugin of srs that srs does not load, if it says in its file what it is called and where
    /// its updates are: a later version may be one that srs loads.
    pub fn updatable(&self) -> Option<instances::Updatable> {
        let said =
            self.said.as_ref().filter(|s| !s.name().is_empty() && !s.update_url().is_empty())?;
        Some(instances::Updatable {
            name: said.name().to_string(),
            version: said.version().to_string(),
            url: said.update_url().to_string(),
            path: self.path.clone(),
            unused: true,
        })
    }

    /// Why it is not used, if no loader takes it.
    pub fn why(&self) -> &str {
        self.why.as_deref().unwrap_or("it is not a plugin")
    }

    /// Others may be anything, so there is no need to mention them.
    pub fn is_dll(&self) -> bool {
        !self.exports.is_empty()
    }

    pub fn file_name(&self) -> String {
        file_name(&self.path)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

/// Result of asking a loader to handle a non-native file in the plugins folder.
pub enum HostedLoad {
    Spec(Box<Spec>),
    /// The loader recognized the file and intentionally skipped it (returned `true` without `on_init`).
    Ignored,
    /// The loader did not recognize the file; leave it for other loaders or unknown reporting.
    Unknown,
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
    settings: Vec<Setting>,
    min_srs: String,
    update_url: String,
    game_files: Vec<String>,
    category: crate::instances::Category,
    init: Option<(InitFn, UserData)>,
}

unsafe extern "C" fn reg_set_name(user_data: *mut c_void, name: Str) {
    (*(user_data as *mut RegistrarState)).name = text(name);
}

unsafe extern "C" fn reg_set_version(user_data: *mut c_void, version: Str) {
    (*(user_data as *mut RegistrarState)).version = text(version);
}

unsafe extern "C" fn reg_add_game(user_data: *mut c_void, game_id: Str) {
    let g = text(game_id);
    if !g.is_empty() {
        (*(user_data as *mut RegistrarState)).games.push(g);
    }
}

unsafe extern "C" fn reg_set_min_srs(user_data: *mut c_void, min_srs: Str) {
    (*(user_data as *mut RegistrarState)).min_srs = text(min_srs);
}

unsafe extern "C" fn reg_add_category(user_data: *mut c_void, order: u32, lang: Str, name: Str) {
    let category = &mut (*(user_data as *mut RegistrarState)).category;
    category.order = order;
    category.texts.push((text(lang), text(name)));
}

unsafe extern "C" fn reg_set_update_url(user_data: *mut c_void, url: Str) {
    (*(user_data as *mut RegistrarState)).update_url = text(url);
}

unsafe extern "C" fn reg_add_game_files(user_data: *mut c_void, files: Str) {
    let files = text(files);
    if !files.trim().is_empty() {
        (*(user_data as *mut RegistrarState)).game_files.push(files);
    }
}

unsafe extern "C" fn reg_provide_service(user_data: *mut c_void, name: Str) {
    (*(user_data as *mut RegistrarState)).provides.push(text(name));
}

unsafe extern "C" fn reg_use_service(user_data: *mut c_void, name: Str) {
    (*(user_data as *mut RegistrarState)).uses.push(text(name));
}

unsafe extern "C" fn reg_add_setting(user_data: *mut c_void, setting: *const CSetting) {
    let Some(setting) = setting.as_ref() else { return };
    add_setting(&mut (*(user_data as *mut RegistrarState)).settings, setting);
}

/// Adds what a plugin says of a setting to `settings`.
pub(crate) unsafe fn add_setting(settings: &mut Vec<Setting>, setting: &CSetting) {
    let default = (!setting.default_value.is_null())
        .then(|| std::slice::from_raw_parts(setting.default_value, setting.default_len));
    let level = match setting.flags {
        flags if flags & SETTING_HIDDEN != 0 => Level::Hidden,
        flags if flags & SETTING_ADVANCED != 0 => Level::Advanced,
        _ => Level::Normal,
    };
    let key = text(setting.key);
    // Texts may have come first.
    let texts = match settings.iter().position(|s| s.key == key && s.kind == SECTION) {
        Some(at) => settings.remove(at).texts,
        None => Vec::new(),
    };
    settings.push(Setting {
        key,
        kind: setting.kind as u8,
        default: default.and_then(TomlValue::decode),
        range: (setting.min, setting.max),
        level,
        secret: setting.flags & SETTING_SECRET != 0,
        texts,
    });
}

/// Goes with the setting of that key, or else with the section.
unsafe extern "C" fn reg_add_text(
    user_data: *mut c_void,
    key: Str,
    lang: Str,
    name: Str,
    doc: Str,
) {
    add_text(&mut (*(user_data as *mut RegistrarState)).settings, key, lang, name, doc);
}

/// Adds a text to the setting of that key in `settings`, or else to the section.
pub(crate) unsafe fn add_text(
    settings: &mut Vec<Setting>,
    key: Str,
    lang: Str,
    name: Str,
    doc: Str,
) {
    let (key, lang) = (text(key), text(lang));
    if lang.is_empty() {
        return;
    }
    let setting = match settings.iter().position(|s| s.key == key) {
        Some(at) => &mut settings[at],
        None => {
            settings.push(Setting { key, kind: SECTION, ..Setting::any() });
            settings.last_mut().unwrap()
        }
    };
    setting.add_text(Text { lang, name: text(name), doc: text(doc) });
}

unsafe extern "C" fn reg_set_resident(user_data: *mut c_void) {
    (*(user_data as *mut RegistrarState)).resident = true;
}

unsafe extern "C" fn reg_set_init(
    user_data: *mut c_void,
    init: Option<InitFn>,
    init_data: *mut c_void,
) {
    let state = &mut *(user_data as *mut RegistrarState);
    state.init = init.map(|init| (init, UserData(init_data)));
}

fn make_c_registrar(state: &mut RegistrarState) -> CRegistrar {
    CRegistrar {
        struct_size: std::mem::size_of::<CRegistrar>() as u32,
        abi_version: ABI_VERSION,
        opaque: (state as *mut RegistrarState).cast(),
        set_name: reg_set_name,
        set_version: reg_set_version,
        add_game: reg_add_game,
        set_min_srs: reg_set_min_srs,
        provide_service: reg_provide_service,
        use_service: reg_use_service,
        add_setting: reg_add_setting,
        add_text: reg_add_text,
        set_resident: reg_set_resident,
        set_init: reg_set_init,
        set_update_url: reg_set_update_url,
        add_game_files: reg_add_game_files,
        add_category: reg_add_category,
    }
}

fn spec_from_state(
    order: PluginOrder,
    file: String,
    state: RegistrarState,
) -> Result<Spec, String> {
    let (init, init_data) = state.init.ok_or("it has no init")?;
    let file = if file.is_empty() { state.name.clone() } else { file };
    Ok(Spec {
        order,
        file,
        name: state.name,
        copy_of: None,
        settings: state.settings.into(),
        version: state.version,
        games: state.games,
        min_srs: state.min_srs,
        provides: state.provides,
        uses: state.uses,
        resident: state.resident,
        update_url: state.update_url,
        game_files: state.game_files,
        category: state.category,
        source: None,
        init,
        init_data,
    })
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
    spec_from_state(order, file, state)
}

/// How to start a plugin that is part of this program.
pub fn builtin_spec(register: impl FnOnce(&mut Registrar<'_>)) -> Spec {
    collect_builtin(PluginOrder::builtin(0, 0), register)
}

pub(crate) fn collect_builtin(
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

/// What a DLL exports that is a plugin of srs.
pub const REGISTER: &str = "srs_plugin_register";

/// Whether the plugin DLL `file` is for the interface that this srs has, which it says in what
/// it exports ([`srs_plugin::interface`]). `Err` says why it is not, for the user. Read from the
/// file, so that nothing of a DLL that does not fit runs: its calls would go to other functions
/// than it means, or to none.
pub fn fits(file: &[u8]) -> Result<(), String> {
    let Some(said) = said(file) else {
        return Err("it does not say which interface of srs it is for, as plugins made for an \
                    earlier srs do not: it needs to be updated"
            .into());
    };
    if Shape::own().takes(&said) {
        return Ok(());
    }
    let what = match (said.name(), said.version()) {
        ("", _) => "it is".to_string(),
        (name, "") => format!("it is {name}, which is"),
        (name, version) => format!("it is {name} {version}, which is"),
    };
    Err(format!("{what} for another interface of srs than this srs has: update it, and srs"))
}

/// What the plugin DLL `file` says of itself in what it exports, read from the file.
fn said(file: &[u8]) -> Option<CInterface> {
    exported(file, interface::EXPORT).and_then(CInterface::read)
}

/// Loads a DLL that exports `srs_plugin_register`, from a copy. `Err` says why it is not used.
pub fn load_native(path: &Path, order: PluginOrder) -> Result<Spec, String> {
    let stamp = stamp(path);
    let spec = register_native(&Library::load_copy(path)?, path, order)?;
    Ok(Spec { source: Some(Source { path: path.to_path_buf(), stamp }), ..spec })
}

/// What the plugin DLL at `path` registers, from a copy that is loaded but not started. For a
/// new version of a DLL, before it takes the place of the old one.
pub fn register_copy(path: &Path) -> Result<Spec, String> {
    fits(&std::fs::read(path).map_err(|e| e.to_string())?)?;
    register_native(&Library::load_copy(path)?, path, PluginOrder::external(0, 0))
}

/// Has a plugin DLL that fits ([`fits`]) say what it is.
fn register_native(lib: &Library, path: &Path, order: PluginOrder) -> Result<Spec, String> {
    let register = unsafe { lib.symbol::<RegisterFn>(REGISTER) }.ok_or("it has no register")?;
    collect_registration(order, file_name(path), |c_reg| unsafe { register(c_reg) })
}

/// Asks a loader whether it can make a plugin out of a file.
pub fn load_hosted(loader: &Loader, file: &Unknown) -> HostedLoad {
    let Some(path) = file.path.to_str().and_then(|s| CString::new(s).ok()) else {
        return HostedLoad::Unknown;
    };
    let exports: Vec<CString> =
        file.exports.iter().filter_map(|e| CString::new(e.as_str()).ok()).collect();
    let exports: Vec<Str> = exports.iter().map(|e| e.as_ptr()).collect();
    let c_file = CFile {
        struct_size: std::mem::size_of::<CFile>() as u32,
        path: path.as_ptr(),
        exports: exports.as_ptr(),
        export_count: exports.len(),
    };
    let mut state = RegistrarState::default();
    let mut c_reg = make_c_registrar(&mut state);
    let hr = unsafe { (loader.callback)(loader.user_data.get(), &c_file, &mut c_reg) };
    if hr != S_OK {
        return HostedLoad::Unknown;
    }
    match spec_from_state(file.order, file_name(&file.path), state) {
        Ok(spec) => HostedLoad::Spec(Box::new(spec)),
        Err(_) => HostedLoad::Ignored,
    }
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
    objection_by(plugin, &context.doc(), &context.game_id_str())
}

/// Whether the player wants `plugin`: `enable` of its section, else of one that its name is under,
/// else what it says itself.
pub fn enabled(plugin: &Spec, doc: &TomlDoc) -> bool {
    let mut wanted = plugin
        .settings
        .iter()
        .find(|s| s.key == "enable")
        .and_then(|s| match s.default {
            Some(winhook::toml::TomlValue::Bool(b)) => Some(b),
            _ => None,
        })
        .unwrap_or(true);
    let mut prefix = String::new();
    for seg in plugin.name.split('.') {
        if !prefix.is_empty() {
            prefix.push('.');
        }
        prefix.push_str(seg);
        wanted = doc.get_bool(&format!("{prefix}.enable"), wanted);
    }
    wanted
}

/// Why a plugin is off that the user has turned off, or that is off until it is turned on.
pub(crate) const DISABLED: &str = "it is disabled";

pub(crate) fn objection_by(plugin: &Spec, doc: &TomlDoc, game_id: &str) -> Option<String> {
    let valid = !plugin.name.is_empty()
        && !plugin.name.contains(' ')
        && plugin.name.split('.').all(|seg| !seg.is_empty());
    if !valid {
        return Some(format!("'{}' is not a valid name", plugin.name));
    }
    // `[srs.*]` are the settings of srs itself.
    if plugin.order.external && config::is_core(&plugin.name) {
        return Some(format!("the name '{}' belongs to srs itself", plugin.name));
    }
    if !enabled(plugin, doc) {
        return Some(DISABLED.into());
    }
    let own_games = doc.get_string_list(&format!("{}.games", plugin.name));
    let games = if own_games.is_empty() { &plugin.games } else { &own_games };
    if !game_id.is_empty() && !games.is_empty() && !games.iter().any(|g| g == game_id) {
        return Some(format!("it is only for {}", games.join(", ")));
    }
    None
}

/// Everything in the plugins folder `dir`, by name.
pub fn files(dir: &Path) -> Vec<PathBuf> {
    let Ok(dir) = std::path::absolute(dir) else {
        return Vec::new();
    };
    let entries = std::fs::read_dir(&dir).into_iter().flatten().flatten();
    let mut paths: Vec<PathBuf> = entries.map(|e| e.path()).filter(|p| p.is_file()).collect();
    paths.sort_by_key(|p| p.to_string_lossy().to_lowercase());
    paths
}

/// What the file at `path` in the plugins folder is: a plugin, something a loader may know, or
/// nothing that can be used, which `Err` says why. `position` is its place among the files.
pub fn look(
    path: PathBuf,
    position: usize,
) -> std::result::Result<(Vec<Spec>, Vec<Unknown>), String> {
    let order = PluginOrder::external(0, position);
    let is_dll = path.extension().is_some_and(|e| e.eq_ignore_ascii_case("dll"));
    let bytes = if is_dll { std::fs::read(&path).unwrap_or_default() } else { Vec::new() };
    let dll = match is_dll {
        true => inspect(&bytes),
        false => Dll::Exports { names: Vec::new(), native: true },
    };
    match dll {
        Dll::Exports { names, native } if names.iter().any(|e| e == REGISTER) => {
            match (native, fits(&bytes)) {
                (false, _) => Err("it is not a 64-bit DLL".to_string()),
                (true, Ok(())) => {
                    load_native(&path, order).map(|plugin| (vec![plugin], Vec::new()))
                }
                // A loader may know how to run a plugin of another interface.
                (true, Err(why)) => {
                    let (why, said) = (Some(why), said(&bytes));
                    Ok((Vec::new(), vec![Unknown { path, exports: names, order, why, said }]))
                }
            }
        }
        // Loaders may know what to do with it, also with one of another kind.
        Dll::Exports { names, .. } => {
            let file = Unknown { path, exports: names, order, why: None, said: None };
            Ok((Vec::new(), vec![file]))
        }
        Dll::Invalid => Err("it is not a DLL".to_string()),
    }
}

/// Looks at everything in the plugins folder, which has `files`.
fn scan(files: &[PathBuf]) -> (Vec<Spec>, Vec<Unknown>) {
    let (mut plugins, mut unknown) = (Vec::new(), Vec::new());
    for (position, path) in files.iter().enumerate() {
        match look(path.clone(), position) {
            Ok((specs, files)) => {
                plugins.extend(specs);
                unknown.extend(files);
            }
            Err(why) => dprintf!("Plugins: {} is not used: {why}\n", file_name(path)),
        }
    }
    (plugins, unknown)
}

/// The plugins that are part of srs, in no particular order: what starts when is only a matter of the
/// services they use.
fn builtin() -> impl Iterator<Item = fn(&mut Registrar<'_>)> {
    let all: [&[fn(&mut Registrar<'_>)]; 11] = [
        &[
            register::<core::Srs>,
            register::<auto::Auto>,
            register::<update::Updater>,
            register::<patch::Patch>,
            register::<devices::DeviceTable>,
            register::<launch::Launch>,
            register::<amdaemon::Amdaemon>,
            register::<dns::Dns>,
            register::<netenv::Netenv>,
            register::<keychip::Keychip>,
            register::<system_info::SystemInfo>,
            register::<system::System>,
            register::<amvideo::Amvideo>,
            register::<allnet::Allnet>,
            register::<pcbid::Pcbid>,
            register::<clock::Clock>,
            register::<display::DisplayPlugin>,
            register::<dvd::Dvd>,
            register::<windows::Windows>,
            register::<vfs::Vfs>,
        ],
        frame::ALL,
        mux::ALL,
        &emulate::ALL,
        &games::ALL,
        &keyboard::ALL,
        &real::ALL,
        &relay::ALL,
        &http::ALL,
        webui::ALL,
        &[legacy::register, duolinguo::register, data::register],
    ];
    all.into_iter().flatten().copied()
}

/// srs, as far as plugins are concerned.
#[derive(Clone, Copy)]
pub struct Host {
    context: &'static Context,
    config: &'static Path,
    bridge: &'static Arc<CoreBridge>,
}

impl Host {
    /// Reads the settings. Plugins wait for [`Self::start`].
    pub fn new(bus: &'static Bus, core: Core) -> Self {
        let config: &'static Path = Box::leak(core.config.clone().into_boxed_path());
        let bridge: &'static Arc<CoreBridge> =
            Box::leak(Box::new(Arc::new(CoreBridge::new(core).on(bus))));
        let context: &'static Context =
            Box::leak(Box::new(Context::new(bus, Arc::new(TomlDoc::default()), "")));
        let settled_bridge = Arc::clone(bridge);
        context.set_on_settled(move |ctx| {
            let lang = config::language(&ctx.doc().get_str("srs.language", ""));
            settled_bridge.settings_unused(&ctx.instances.unused(ctx));
            settled_bridge.settings_dropped(&ctx.instances.dropped(ctx));
            settled_bridge.settings_declared(&ctx.instances.declared(lang));
            settled_bridge.plugins_updatable(&ctx.instances.updatable());
        });
        let host = Self { context, config, bridge };
        host.read();
        host
    }

    fn read(&self) {
        let doc = config::load(self.config).unwrap_or_default();
        self.context.set_game_id(&doc.get_str("srs.platform.game_id", ""));
        self.context.set_doc(Arc::new(doc));
    }

    /// The settings as they are now.
    pub fn doc(&self) -> Arc<TomlDoc> {
        self.context.doc()
    }

    /// The settings of the plugin `name` as it gets them, with defaults where the config has none.
    pub fn settings_of(&self, name: &str) -> TomlDoc {
        let values = self.context.instances.settings_of(self.context, name).unwrap_or_default();
        TomlDoc::from_entries(values)
    }

    /// Lets plugins tell a process with the hook what it needs to know, before it asks.
    pub fn handshake(&self) {
        // The game learns its devices now, and for good: what plugins are about to say counts.
        self.context.instances.quiesce(self.context);
        self.bridge.handshake();
    }

    /// Tells plugins that a process with the hook has read its settings.
    pub fn hook_ready(&self) {
        self.bridge.hook_ready();
    }

    /// Tells plugins that a process with the hook has written to a file that they watch.
    pub fn file_written(&self, path: &str) {
        self.bridge.file_written(path);
    }

    /// What a process with the hook gets: the settings of `srs`, and what plugins say of the
    /// cabinet, such as its DIP switches.
    pub fn hook_settings(&self) -> TomlDoc {
        let values = self.context.instances.settings_of(self.context, "srs").unwrap_or_default();
        TomlDoc::from_entries(self.bridge.hook_settings(values))
    }

    pub fn game_id(&self) -> String {
        self.context.game_id_str()
    }

    /// Loads all built-in plugins and those in the plugins folder, and starts those that can run.
    /// From then on they follow changes of the settings, and files that come into the folder are
    /// taken like those that were there.
    pub fn start(&self) {
        let context = self.context;
        // Whoever waits for plugins, such as the game, waits for all of them.
        let _changing = context.bus.changing();
        let folder = self.bridge.plugins_dir(&self.doc().get_str("srs.plugins", ""));
        let folder = std::path::absolute(&folder).unwrap_or(folder);
        dprintf!("Plugins: looking in {}\n", folder.display());
        // As it is before any plugin runs: what comes later is taken when it comes.
        let files = files(&folder);
        let (mut plugins, unknown) = scan(&files);
        for (position, register) in builtin().enumerate() {
            let spec = if position == 0 {
                core::spec(PluginOrder::builtin(0, position), Arc::clone(self.bridge))
            } else {
                collect_builtin(PluginOrder::builtin(0, position), register)
            };
            plugins.push(spec);
        }
        // Like `srs`, more than a plugin of its own: it can see and change the settings of all.
        let position = plugins.len();
        let config = self.config;
        plugins.push(webui::settings_page(PluginOrder::builtin(0, position), move |request| {
            manage::answer(context, config, request)
        }));
        // Before any plugin runs: which of them are for the game depends on which game it is.
        self.bridge.know_games(&plugins);

        let stamp = || std::fs::metadata(self.config).and_then(|m| m.modified()).ok();
        let before = stamp();
        context.instances.add(plugins);
        context.instances.add_unknown(unknown);
        context.instances.configure_quietly(context);
        // Plugins may write the file as they start, such as `auto`. Nothing runs the game yet, so
        // everything may change.
        if stamp() != before {
            self.read();
            context.instances.configure_quietly(context);
        }
        context.instances.complain(context);
        if !self.config.exists() {
            dprintf!("Config: there is no {}, using defaults\n", self.config.display());
        }
        for (file, why) in context.instances.unknown_files() {
            dprintf!("Plugins: {file} is not used: {why}\n");
        }

        context.bus.log_handlers();
        instances::watch(context, self.config.to_path_buf(), folder, files);
    }

    /// Lets plugins clean up before srs exits.
    pub fn stop(&self) {
        self.context.instances.stop_all(self.context);
    }

    #[cfg(test)]
    pub(crate) fn context(&self) -> &'static Context {
        self.context
    }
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

    /// Users read about every setting that is written to their config, in their language.
    #[test]
    fn built_in_settings_are_told_about_in_every_language() {
        use crate::config::Level;
        let (mut missing, mut checked) = (Vec::new(), 0);
        for register in builtin() {
            let spec = collect_builtin(PluginOrder::builtin(0, 0), register);
            let shown = spec.settings.iter().filter(|s| s.level != Level::Hidden && s.key != "*");
            for setting in shown.filter(|s| s.default.is_some() || s.kind == crate::config::SECTION)
            {
                let text = |lang: &str| setting.texts.iter().find(|t| t.lang == lang);
                let any_doc = setting.texts.iter().any(|t| !t.doc.is_empty());
                checked += 1;
                for lang in ["en", "zh", "ja"] {
                    let ok = text(lang)
                        .is_some_and(|t| !t.name.is_empty() && (!any_doc || !t.doc.is_empty()));
                    if !ok {
                        missing.push(format!("{}.{} {lang}", spec.name, setting.key));
                    }
                }
            }
        }
        assert_eq!(missing, [] as [String; 0]);
        assert!(checked > 80, "{checked}");
    }

    #[test]
    fn plugins_say_where_they_belong_and_users_have_the_last_word() {
        let mut p = plugin("a");
        p.games = vec!["SDEZ".into(), "SDGA".into()];
        let check = |p: &Spec, config: &str, game: &str| {
            let doc = TomlDoc::parse(config);
            objection_by(p, &doc, game).is_none()
        };
        assert!(check(&p, "", "SDGA"));
        assert!(!check(&p, "", "SDDT"));
        assert!(check(&p, "[a]\ngames = ['SDDT']", "SDDT"));
        assert!(!check(&p, "[a]\nenable = false", "SDEZ"));
    }

    #[test]
    fn namespace_enable_cascades_and_allows_child_override() {
        let check = |p: &Spec, cfg: &str, game: &str| {
            let doc = TomlDoc::parse(cfg);
            objection_by(p, &doc, game).is_none()
        };
        let p_nfc = plugin("emulate.nfc");
        let p_io4 = plugin("emulate.io4");
        let p_nested = plugin("emulate.ext.nfc");
        let p_other = plugin("game.mai2");

        // Disabled at parent namespace cascades to all descendants.
        let cfg = "[emulate]\nenable = false\n";
        assert!(!check(&p_nfc, cfg, "SDEZ"));
        assert!(!check(&p_io4, cfg, "SDEZ"));
        assert!(!check(&p_nested, cfg, "SDEZ"));
        assert!(check(&p_other, cfg, "SDEZ"));

        // Child re-enable overrides parent disable; sibling remains disabled.
        let cfg = "[emulate]\nenable = false\n[emulate.nfc]\nenable = true\n";
        assert!(check(&p_nfc, cfg, "SDEZ"));
        assert!(!check(&p_io4, cfg, "SDEZ"));

        // Intermediate namespace disable cascades to its subtree only.
        let cfg = "[emulate.ext]\nenable = false\n";
        assert!(!check(&p_nested, cfg, "SDEZ"));
        assert!(check(&p_nfc, cfg, "SDEZ"));

        // Invalid dotted names are rejected.
        assert!(!check(&plugin(".leading"), "", "SDEZ"));
        assert!(!check(&plugin("trailing."), "", "SDEZ"));
        assert!(!check(&plugin("empty..seg"), "", "SDEZ"));
    }
}
