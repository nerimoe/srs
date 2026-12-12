//! The service `srs`: what srs.exe itself knows, for plugins such as `launch` and `auto`. Its
//! settings, `[srs.*]`, are for the hook in the game.
//!
//! - `State`: `config`, `command`, `hook`, `dlls` (one per line), `debug` (`1` or nothing)
//! - `Input`: `exit`, with a `u32` exit code
//! - `Event`: `srs.hook.ready`, when a process with the hook has read its settings
//! - `State`: `language` of what srs writes to the config, e.g. `zh`
//! - `Event`: `srs.settings.declared`, what running plugins say about their settings: a TOML array
//!   of `[key, default, comment]` for settings and `[table, comment]` for sections

use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

use bus::{Bus, Member};
use srs_plugin::settings::Section;
use srs_plugin::{config, Ctx, Plugin, Result, Update};
use winhook::dprintf;
use winhook::toml::TomlValue;

use crate::config;
use crate::instances::Declared;

/// What srs.exe was started with.
#[derive(Clone, Default)]
pub struct Kernel {
    pub config: PathBuf,
    /// What to start, from the command line. Empty for whatever the config says.
    pub command: String,
    /// The DLL that connects a process to srs.
    pub hook: String,
    /// More DLLs to load into every process.
    pub dlls: Vec<String>,
    pub debug: bool,
    /// Ends srs with an exit code.
    pub exit: Option<Arc<dyn Fn(u32) + Send + Sync>>,
}

static KERNEL: OnceLock<Kernel> = OnceLock::new();

/// Called once, before plugins start.
pub(crate) fn set(kernel: Kernel) {
    let _ = KERNEL.set(kernel);
}

fn publish(bus: &Bus, event: &str, data: &[u8]) {
    if let Some(Member::Event(event)) = bus.service("srs").and_then(|srs| srs.member(event)) {
        event.publish(data);
    }
}

/// Tells plugins that a process with the hook has read its settings.
pub fn hook_ready(bus: &Bus) {
    publish(bus, "srs.hook.ready", &[]);
}

/// Tells plugins, such as `auto`, what running plugins say about their settings: what they are
/// called and what they do, in `lang`, and their defaults.
pub(crate) fn settings_declared(bus: &Bus, declared: &[Declared]) {
    let items = declared.iter().map(|item| match item {
        Declared::Setting { key, value, comment } => TomlValue::Array(vec![
            TomlValue::Str(key.clone()),
            value.clone(),
            TomlValue::Str(comment.clone()),
        ]),
        Declared::Section { table, comment } => {
            TomlValue::Array(vec![TomlValue::Str(table.clone()), TomlValue::Str(comment.clone())])
        }
    });
    publish(bus, "srs.settings.declared", &TomlValue::Array(items.collect()).encode());
}

config! {
    /// What the hook does in the game. They are read when a game process starts.
    pub struct Settings {
        language: String = "",
        platform: Section<PlatformSettings>,
        keychip: Section<Keychip>,
        vfs: Section<Vfs>,
        dns: Section<Dns>,
        netenv: Section<Netenv>,
        pcbid: Section<Pcbid>,
        system: Section<System>,
        clock: Section<Clock>,
        amvideo: Section<Amvideo>,
        misc: Section<Misc>,
        openssl: Section<Openssl>,
        dvd: Section<Dvd>,
    }
}

config! {
    struct PlatformSettings {
        /// The game, e.g. SDEZ for maimai DX
        game_id: String = "SDEZ",
        /// The kind of cabinet, e.g. ACA1
        platform_id: String = "ACA1",
    }
}

config! {
    struct Keychip {
        enable: bool = true,
        /// The serial number of the keychip
        id: String = "A69E-01A88888888",
        /// Empty for that of [srs.platform]
        game_id: String = "",
        /// Empty for that of [srs.platform]
        platform_id: String = "",
        /// The network of the cabinets of a shop
        subnet: String = "192.168.100.0",
        region: u32 = 1,
        system_flag: u32 = 0x64,
    }
}

config! {
    struct Vfs {
        enable: bool = true,
        /// Folders the game takes for drives. Relative to where it runs
        amfs: String = "",
        option: String = "",
        appdata: String = "",
    }
}

config! {
    struct Dns {
        /// Where the game finds its servers
        default: String = "127.0.0.1",
        /// Empty for `default`
        router: String = "",
        /// Empty for `default`
        startup: String = "",
        /// Empty for `default`
        billing: String = "",
        /// Empty for `default`
        aimedb: String = "",
    }
}

config! {
    struct Netenv {
        /// Makes the game believe that it is in the network of a shop
        enable: bool = true,
        /// The last number of the address of this cabinet
        addr_suffix: u8 = 11,
        /// The last number of the address of the router
        router_suffix: u8 = 254,
        /// Empty for that of the network card
        mac_addr: String = "",
        /// Sends what goes to everyone in the network of the shop to `broadcast` instead
        redirect_broadcast: bool = true,
        /// Empty for that of the actual network
        broadcast: String = "",
    }
}

config! {
    struct Pcbid {
        enable: bool = true,
        /// The serial number of the board
        serial_no: String = "ACAE01A99999999",
    }
}

config! {
    struct System {
        enable: bool = true,
        freeplay: bool = false,
        /// DIP switches of the board. What they mean depends on the game
        dipsw1: bool = true,
        dipsw2: bool = false,
        dipsw3: bool = false,
        dipsw4: bool = false,
        dipsw5: bool = false,
        dipsw6: bool = false,
        dipsw7: bool = false,
        dipsw8: bool = false,
    }
}

config! {
    struct Clock {
        /// Tells the game that it is in Japan
        timezone: bool = true,
        /// Squeezes each day into 19 hours, so that the game never gets to its daily maintenance
        timewarp: bool = false,
        /// Lets the game change the clock of Windows
        writeable: bool = false,
    }
}

config! {
    struct Amvideo {
        enable: bool = true,
    }
}

config! {
    struct Misc {
        enable: bool = true,
        /// Lets the game restart Windows
        allow_reboot: bool = false,
    }
}

config! {
    struct Openssl {
        /// Works around a bug of OpenSSL on newer Intel CPUs
        enable: bool = true,
        force_override: bool = false,
    }
}

config! {
    struct Dvd {
        enable: bool = true,
    }
}

pub struct Srs {
    language: srs_plugin::State,
}

impl Plugin for Srs {
    const NAME: &'static str = "srs";
    const PROVIDES: &'static [&'static str] = &["srs"];
    type Config = Settings;
    type Uses = ();

    /// The hook gets its settings when a game process starts, and the others don't change.
    fn update(&mut self, _: Ctx, settings: Settings) -> Result<Update> {
        self.language.set(config::language(&settings.language).as_bytes());
        dprintf!("srs: new [srs.*] settings apply to game processes that start from now on\n");
        Ok(Update::Applied)
    }

    fn start(ctx: Ctx, settings: Settings, (): ()) -> Result<Self> {
        let kernel = KERNEL.get().cloned().unwrap_or_default();
        let svc = ctx.provide("srs")?;
        let language = svc.state("language")?;
        language.set(config::language(&settings.language).as_bytes());
        svc.state("config")?.set(kernel.config.to_string_lossy().as_bytes());
        svc.state("command")?.set(kernel.command.as_bytes());
        svc.state("hook")?.set(kernel.hook.as_bytes());
        svc.state("dlls")?.set(kernel.dlls.join("\n").as_bytes());
        svc.state("debug")?.set(if kernel.debug { b"1" } else { b"" });
        svc.event("srs.hook.ready")?;
        svc.event("srs.settings.declared")?;
        svc.input("exit", move |data| {
            let code = data.try_into().map_or(0, u32::from_le_bytes);
            match &kernel.exit {
                Some(exit) => exit(code),
                None => dprintf!("srs: asked to exit with {code}, but nobody listens\n"),
            }
        })?;
        Ok(Self { language })
    }
}
