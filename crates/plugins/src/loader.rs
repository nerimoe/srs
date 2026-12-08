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
use winhook::toml::TomlDoc;
use winhook::dprintf;

use crate::exports::{inspect, Dll};
use crate::host::{make_host, Context, Ctx, Loader, Version, SRS_VERSION};
use crate::{builtin, legacy};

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

/// Starts plugins in order, except that each one waits for those it requires. `start` returns
/// `None` if that failed, otherwise the plugins that turned up because of it. Returns the ones
/// that could not start, and why.
fn start_in_order<E>(
    mut waiting: Vec<Candidate<E>>,
    mut start: impl FnMut(Candidate<E>) -> Option<Vec<Candidate<E>>>,
) -> Vec<(Candidate<E>, String)> {
    let mut running = BTreeSet::from(["builtin".to_string(), "legacy".to_string()]);
    loop {
        waiting.sort_by_key(|p| p.order);
        let ready = |p: &Candidate<E>| p.requires.iter().all(|r| running.contains(r));
        let Some(next) = waiting.iter().position(ready) else {
            break;
        };
        let plugin = waiting.remove(next);
        let name = plugin.name.clone();
        if let Some(more) = start(plugin) {
            running.insert(name);
            waiting.extend(more);
        }
    }
    let names: Vec<String> = waiting.iter().map(|p| p.name.clone()).collect();
    let why = |plugin: &Candidate<E>| {
        let missing = plugin.requires.iter().find(|r| !running.contains(*r) && !names.contains(r));
        match missing {
            Some(missing) => format!("it requires {missing}, which is not running"),
            None => format!("it waits in vain for {}", plugin.requires.join(", ")),
        }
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
        let priority = doc.get_int(&format!("plugin.{}.priority", plugin.name), 0);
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
        let ok = start(self.context, &name, &file, |host| match entry {
            Entry::Native(init) => unsafe { init(host) },
            Entry::Hosted(init, ctx) => unsafe { init(ctx.get(), host) },
        });
        if !ok {
            self.idle.push(name);
            return None;
        }
        dprintf!("Plugins: {file} runs as '{name}' {version}\n");
        Some(self.ask_loaders())
    }
}

/// Starts `builtin` and `legacy`, then what is in the plugins folder. Returns the names of
/// plugins that are there but not running.
pub fn load_plugins(doc: &'static TomlDoc, game_id: &str, bus: &'static Bus) -> Vec<String> {
    let context: &'static Context = Box::leak(Box::new(Context {
        bus,
        doc,
        game_id: CString::new(game_id).unwrap_or_default(),
        loaders: Mutex::default(),
    }));
    start(context, "builtin", "builtin", |host| unsafe { run_init(host, builtin::init) });
    if doc.get_bool("plugin.legacy.enable", true) {
        start(context, "legacy", "legacy", |host| unsafe { run_init(host, legacy::init) });
    }

    let mut startup = Startup { context, unknown: Vec::new(), loaders_asked: 0, idle: Vec::new() };
    let mut plugins = startup.scan();
    plugins.extend(startup.ask_loaders());
    for (plugin, why) in start_in_order(plugins, |plugin| startup.start(plugin)) {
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
        let failed = start_in_order(plugins, |p| {
            started.push(p.name.clone());
            match p.name.as_str() {
                "broken" => None,
                // Like a script host that brings a script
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
}
