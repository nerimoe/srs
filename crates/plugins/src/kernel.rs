//! The service `srs`: what srs.exe itself knows, for plugins such as `launch` and `auto`.
//!
//! - `State`: `config`, `command`, `hook`, `dlls` (one per line), `debug` (`1` or nothing)
//! - `Input`: `exit`, with a `u32` exit code
//! - `Event`: `srs.hook.ready`, when a process with the hook has read its settings
//! - `Event`: `srs.defaults.missing`, settings of running plugins that are not in `srs.toml`: a
//!   TOML array of `[key, default, what it means]`

use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

use bus::{Bus, Member};
use srs_plugin::{Ctx, Plugin, Result};
use winhook::dprintf;
use winhook::toml::TomlValue;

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

/// Tells plugins which settings are not in the file: key, default and what it means.
pub(crate) fn defaults_missing(bus: &Bus, missing: &[(String, TomlValue, String)]) {
    if missing.is_empty() {
        return;
    }
    let items = missing.iter().map(|(key, value, doc)| {
        TomlValue::Array(vec![
            TomlValue::Str(key.clone()),
            value.clone(),
            TomlValue::Str(doc.clone()),
        ])
    });
    publish(bus, "srs.defaults.missing", &TomlValue::Array(items.collect()).encode());
}

pub struct Srs;

impl Plugin for Srs {
    const NAME: &'static str = "srs";
    const PROVIDES: &'static [&'static str] = &["srs"];
    type Config = ();
    type Uses = ();

    fn start(ctx: Ctx, (): (), (): ()) -> Result<Self> {
        let kernel = KERNEL.get().cloned().unwrap_or_default();
        let svc = ctx.provide("srs")?;
        svc.state("config")?.set(kernel.config.to_string_lossy().as_bytes());
        svc.state("command")?.set(kernel.command.as_bytes());
        svc.state("hook")?.set(kernel.hook.as_bytes());
        svc.state("dlls")?.set(kernel.dlls.join("\n").as_bytes());
        svc.state("debug")?.set(if kernel.debug { b"1" } else { b"" });
        svc.event("srs.hook.ready")?;
        svc.event("srs.defaults.missing")?;
        svc.input("exit", move |data| {
            let code = data.try_into().map_or(0, u32::from_le_bytes);
            match &kernel.exit {
                Some(exit) => exit(code),
                None => dprintf!("srs: asked to exit with {code}, but nobody listens\n"),
            }
        })?;
        Ok(Self)
    }
}
