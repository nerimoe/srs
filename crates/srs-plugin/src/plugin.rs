//! The usual way to write a plugin.

use std::sync::{Arc, Mutex};

use crate::settings::Config;
use crate::{Host, Registrar, Result, Uses};

/// A plugin. Export it with [`export!`](crate::export).
///
/// The value lives from [`Self::start`] until the plugin stops. By the time it is dropped, nothing
/// of it runs any more, so put whatever needs cleanup into it.
pub trait Plugin: Sized + Send + 'static {
    /// Its settings are in `[plugin.<NAME>]`.
    const NAME: &'static str;
    /// Empty for that of the crate.
    const VERSION: &'static str = "";
    /// IDs of the games it is for, such as `SDEZ`. Empty for all.
    const GAMES: &'static [&'static str] = &[];
    const MIN_SRS: &'static str = "";
    /// Services it offers to others, see [`Host::provide`].
    const PROVIDES: &'static [&'static str] = &[];
    /// It cannot be stopped before srs ends, because it cannot start over, e.g. as it has global
    /// state. Then it cannot use services except in [`Host::when`].
    const RESIDENT: bool = false;

    /// See [`config!`](crate::config). `()` for none.
    type Config: Config;
    /// Services it needs, such as `Nfc` or `(Nfc, Io4)`. It only runs while they are there, and
    /// starts again if one changes. `()` for none. See also [`Host::when`].
    type Uses: Uses;

    /// The game may be waiting, so be quick.
    fn start(host: &Host, config: Self::Config, uses: Self::Uses) -> Result<Self>;

    /// The user has changed the settings. Unless you can deal with that on the fly, the plugin
    /// starts again.
    fn update(&mut self, _host: &Host, _config: Self::Config) -> Result<Update> {
        Ok(Update::Restart)
    }
}

/// What to do after new settings.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Update {
    /// They are in use.
    Applied,
    Restart,
}

/// Tells srs about a plugin.
pub fn register<P: Plugin>(reg: &mut Registrar<'_>) {
    reg.name(P::NAME).games(P::GAMES);
    if !P::VERSION.is_empty() {
        reg.version(P::VERSION);
    }
    if !P::MIN_SRS.is_empty() {
        reg.min_srs(P::MIN_SRS);
    }
    for service in P::PROVIDES {
        reg.provides(service);
    }
    for service in P::Uses::names() {
        reg.uses(service);
    }
    if P::RESIDENT {
        reg.resident();
    }
    for setting in P::Config::describe() {
        reg.setting(&setting);
    }
    reg.on_init(|host| {
        let running: Arc<Mutex<Option<P>>> = Arc::default();
        // The first one added runs last.
        let last = running.clone();
        host.on_stop(move || drop(last.lock().unwrap().take()));
        let plugin = P::start(&host, P::Config::read(&host.settings()), P::Uses::get(&host)?)?;
        *running.lock().unwrap() = Some(plugin);
        host.on_update(move || match running.lock().unwrap().as_mut() {
            Some(plugin) => plugin.update(&host, P::Config::read(&host.settings())),
            None => Ok(Update::Restart),
        })
    });
}

/// Makes a DLL (`cdylib`) a plugin: `export!(MyPlugin);`
#[macro_export]
macro_rules! export {
    ($plugin:ty) => {
        $crate::export_fn!($crate::plugin::register::<$plugin>);
    };
}
