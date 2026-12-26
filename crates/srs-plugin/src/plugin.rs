//! The usual way to write a plugin.

use std::sync::{Arc, Mutex};

use crate::game_files::GameFiles;
use crate::settings::Config;
use crate::{Ctx, Registrar, Result, Uses};

/// A plugin. Export it with [`export!`](crate::export).
///
/// The value lives from [`Self::start`] until the plugin stops. By the time it is dropped, nothing
/// of it runs any more, so put whatever needs cleanup into it.
pub trait Plugin: Sized + Send + 'static {
    /// Its settings are in `[<NAME>]`.
    const NAME: &'static str;
    /// Empty for that of the crate.
    const VERSION: &'static str = "";
    /// IDs of the games it is for, such as `SDEZ`. Empty for all.
    const GAMES: &'static [&'static str] = &[];
    const MIN_SRS: &'static str = "";
    /// Services it offers to others, see [`Ctx::provide`].
    const PROVIDES: &'static [&'static str] = &[];
    /// It cannot be stopped before srs ends, because it cannot start over, e.g. as it has global
    /// state. Then it cannot use services except in [`Ctx::when`].
    const RESIDENT: bool = false;
    /// Where srs looks for new versions of the DLL: the URL of an update manifest, see "Updates" in
    /// `docs/plugins.md`. Empty for none.
    const UPDATE_URL: &'static str = "";
    /// What it is for, see [`Category`]. Lists of plugins show those of a category together.
    const CATEGORY: Category = Category::NONE;
    /// For the plugin of a game: what the game looks like on disk. srs recognizes it by that, and
    /// then runs the plugins that are for it. Usually one; several for a game with several exes.
    const GAME_FILES: &'static [GameFiles] = &[];

    /// See [`config!`](crate::config). `()` for none.
    type Config: Config;
    /// Services it needs, such as `Nfc` or `(Nfc, Io4)`. It only runs while they are there, and
    /// starts again if one changes. `()` for none. See also [`Ctx::when`].
    type Uses: Uses;

    /// The game may be waiting, so be quick.
    fn start(ctx: Ctx, config: Self::Config, uses: Self::Uses) -> Result<Self>;

    /// The user has changed the settings. Unless you can deal with that on the fly, the plugin
    /// starts again.
    fn update(&mut self, _ctx: Ctx, _config: Self::Config) -> Result<Update> {
        Ok(Update::Restart)
    }
}

/// What a plugin is for, in a word, such as "Lights": lists of plugins show those of a category
/// together, under its name in the language of the reader, and the categories by their `order`.
/// srs does not know what any of them means. For plugins of SEGA's cabinets there are some in
/// `srs_sega::category`; a plugin for something else makes its own.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Category {
    /// Categories with a lower number come first.
    pub order: u32,
    /// The name by language, such as `("en", "Lights")`.
    pub texts: &'static [(&'static str, &'static str)],
}

impl Category {
    /// For a plugin that says nothing: it is listed after all others.
    pub const NONE: Self = Self { order: u32::MAX, texts: &[] };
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
    if !P::UPDATE_URL.is_empty() {
        reg.update_url(P::UPDATE_URL);
    }
    reg.category(&P::CATEGORY);
    for files in P::GAME_FILES {
        reg.game_files(files.text());
    }
    for setting in P::Config::describe() {
        reg.setting(&setting);
    }
    reg.on_init(|ctx| {
        let running: Arc<Mutex<Option<P>>> = Arc::default();
        // The first one added runs last.
        let last = running.clone();
        ctx.on_stop(move || drop(last.lock().unwrap().take()));
        let plugin = P::start(ctx, P::Config::read(&ctx.settings()), P::Uses::get(ctx)?)?;
        *running.lock().unwrap() = Some(plugin);
        ctx.on_update(move || match running.lock().unwrap().as_mut() {
            Some(plugin) => plugin.update(ctx, P::Config::read(&ctx.settings())),
            None => Ok(Update::Restart),
        })
    });
}

/// Makes a DLL (`cdylib`) a plugin: `export!(MyPlugin);`
#[macro_export]
macro_rules! export {
    ($plugin:ty) => {
        $crate::export_fn!(
            $crate::plugin::register::<$plugin>,
            $crate::interface::CInterface::of(
                <$plugin as $crate::Plugin>::NAME,
                $crate::interface::CInterface::either(
                    <$plugin as $crate::Plugin>::VERSION,
                    env!("CARGO_PKG_VERSION"),
                ),
                <$plugin as $crate::Plugin>::UPDATE_URL,
            )
        );
    };
}
