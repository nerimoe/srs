use std::collections::BTreeSet;
use std::ffi::{CStr, CString, OsStr};
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use windows_sys::core::HRESULT;
use windows_sys::Win32::Foundation::{GetLastError, HMODULE, S_FALSE};
use windows_sys::Win32::System::LibraryLoader::{
    GetProcAddress, LoadLibraryExW, LOAD_WITH_ALTERED_SEARCH_PATH,
};

use bus::Bus;
use srs_plugin::abi::{Handle, Info, InfoFn, InitFn, Str, ABI_VERSION};
use srs_plugin::{run_init, Error};
use winhook::toml::TomlDoc;
use winhook::{dprintf, hr_from_win32};

use crate::exports::{inspect, Dll};
use crate::host::{make_host, Context, Version, SRS_VERSION};
use crate::{builtin, compat};

/// A loaded plugin DLL. Never unloaded: it may have threads running, or callbacks in flight.
pub struct Library(HMODULE);

impl Library {
    /// `path` must be absolute. DLLs next to it are found, too.
    fn load(path: &Path) -> Result<Self, HRESULT> {
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
        let flags = LOAD_WITH_ALTERED_SEARCH_PATH;
        let module = unsafe { LoadLibraryExW(wide.as_ptr(), std::ptr::null_mut(), flags) };
        if module.is_null() {
            return Err(hr_from_win32(unsafe { GetLastError() }));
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
    /// An `aimeio` / `mai2io` DLL.
    Legacy(Library),
}

/// A plugin that is ready to start, and what it said about itself.
struct Candidate<E> {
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

/// Loads a DLL if it is a plugin. `Err` says why it is not used.
fn load(path: &Path) -> Result<Candidate<Entry>, String> {
    let file = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
    let bytes = std::fs::read(path).map_err(|e| e.to_string())?;
    let exports = match inspect(&bytes) {
        Dll::Exports(names) => names,
        Dll::WrongArchitecture => return Err("it is not a 64-bit DLL".into()),
        Dll::Invalid => return Err("it is not a DLL".into()),
    };
    let has = |name: &str| exports.iter().any(|e| e == name);
    if !has("srs_plugin_info") && !has("aime_io_nfc_poll") && !has("mai2_io_poll") {
        return Err("it is not a plugin".into());
    }

    let lib = Library::load(path).map_err(|hr| format!("cannot load it: 0x{:08x}", hr as u32))?;
    let Some(info) = (unsafe { lib.symbol::<InfoFn>("srs_plugin_info") }) else {
        let name = path.file_stem().unwrap_or_default().to_string_lossy().into_owned();
        return Ok(Candidate {
            file,
            name,
            version: String::new(),
            games: Vec::new(),
            requires: Vec::new(),
            min_srs: String::new(),
            entry: Entry::Legacy(lib),
        });
    };
    let info: &Info = unsafe { info().as_ref() }.ok_or("it says nothing about itself")?;
    if info.abi_version > ABI_VERSION {
        return Err("it was made for a newer srs, please update srs".into());
    }
    let (name, init) = (unsafe { text(info.name) }, info.init);
    let Some(init) = init.filter(|_| !name.is_empty() && !name.contains(['.', ' '])) else {
        return Err("it lacks a valid name or init".into());
    };
    unsafe {
        Ok(Candidate {
            file,
            name,
            version: text(info.version),
            games: words(&text(info.games)),
            requires: words(&text(info.requires)),
            min_srs: text(info.min_srs),
            entry: Entry::Native(init),
        })
    }
}

fn parse_version(text: &str) -> Version {
    let mut parts = text.split('.').map(|part| part.parse().unwrap_or(0));
    let mut next = || parts.next().unwrap_or(0);
    (next(), next(), next())
}

/// Says why a plugin should not run here, if so.
fn objection<E>(plugin: &Candidate<E>, doc: &TomlDoc, game_id: &str) -> Option<String> {
    let key = |key: &str| format!("plugin.{}.{key}", plugin.name);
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

/// Starts plugins in order, except that each one waits for those it requires. Returns the ones
/// that could not start, and why.
fn start_in_order<E>(
    mut waiting: Vec<Candidate<E>>,
    mut start: impl FnMut(Candidate<E>) -> bool,
) -> Vec<(Candidate<E>, String)> {
    let mut running = BTreeSet::from(["builtin".to_string()]);
    while let Some(next) =
        waiting.iter().position(|p| p.requires.iter().all(|r| running.contains(r)))
    {
        let plugin = waiting.remove(next);
        let name = plugin.name.clone();
        if start(plugin) {
            running.insert(name);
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

/// DLLs in the plugins folder, by name.
fn find_dlls() -> Vec<PathBuf> {
    let dir = std::env::var_os("SRS_PLUGINS").map_or_else(|| "plugins".into(), PathBuf::from);
    let Ok(dir) = std::path::absolute(dir) else {
        return Vec::new();
    };
    let entries = std::fs::read_dir(&dir).into_iter().flatten().flatten();
    let is_dll = |p: &PathBuf| p.extension().and_then(OsStr::to_str).is_some_and(|e| e.eq_ignore_ascii_case("dll"));
    let mut paths: Vec<PathBuf> = entries.map(|e| e.path()).filter(is_dll).collect();
    paths.sort_by_key(|p| p.to_string_lossy().to_lowercase());
    dprintf!("Plugins: {} DLLs in {}\n", paths.len(), dir.display());
    paths
}

/// Starts `builtin`, then what is in the plugins folder. Returns the names of plugins that are
/// there but not running.
pub fn load_plugins(doc: &'static TomlDoc, game_id: &str, bus: &'static Bus) -> Vec<String> {
    let context: &'static Context = Box::leak(Box::new(Context {
        bus,
        doc,
        game_id: CString::new(game_id).unwrap_or_default(),
    }));
    start(context, "builtin", "builtin", |host| unsafe { run_init(host, builtin::init) });

    let (mut plugins, mut idle) = (Vec::new(), Vec::new());
    for path in find_dlls() {
        let plugin = match load(&path) {
            Ok(plugin) => plugin,
            Err(why) => {
                let file = path.file_name().unwrap_or_default().to_string_lossy();
                dprintf!("Plugins: {file} is not used: {why}\n");
                continue;
            }
        };
        let priority = doc.get_int(&format!("plugin.{}.priority", plugin.name), 0);
        match objection(&plugin, doc, game_id) {
            Some(why) => {
                dprintf!("Plugins: {} is not used: {why}\n", plugin.file);
                idle.push(plugin.name);
            }
            None => plugins.push((priority, plugin)),
        }
    }
    // Stable, so file names decide among equals.
    plugins.sort_by_key(|(priority, _)| *priority);
    let plugins = plugins.into_iter().map(|(_, plugin)| plugin).collect();

    let failed = start_in_order(plugins, |plugin| {
        let Candidate { file, name, version, entry, .. } = plugin;
        let ok = start(context, &name, &file, |host| match entry {
            Entry::Native(init) => unsafe { init(host) },
            Entry::Legacy(lib) => unsafe {
                run_init(host, |host| match compat::attach(lib, host)? {
                    true => Ok(()),
                    false => Err(Error("it is neither a plugin nor a legacy IO DLL".into())),
                })
            },
        });
        match ok {
            true => dprintf!("Plugins: {file} runs as '{name}' {version}\n"),
            false => idle.push(name),
        }
        ok
    });
    for (plugin, why) in failed {
        dprintf!("Plugins: {} is not used: {why}\n", plugin.file);
        idle.push(plugin.name);
    }
    bus.log_handlers();
    idle
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plugin(name: &str, requires: &str) -> Candidate<()> {
        Candidate {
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
            p.name != "broken"
        });
        assert_eq!(started, ["b", "c", "a", "broken"]);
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
