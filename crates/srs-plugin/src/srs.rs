//! Typed wrapper for the core `"srs"` service.

use std::ops::Deref;

use crate::{Error, Flow, Import, Interface, Result, State, Subscription};

/// What srs itself offers (`"srs"`): what it was started with, and a way to end it.
#[derive(Clone, Copy)]
pub struct Srs {
    pub interface: Interface,
}

impl Deref for Srs {
    type Target = Interface;
    fn deref(&self) -> &Interface {
        &self.interface
    }
}

impl Import for Srs {
    const INTERFACE: &'static str = "srs";
    fn new(interface: Interface) -> Result<Self> {
        Ok(Self { interface })
    }
}

impl Srs {
    fn text(&self, state: &str) -> Result<String> {
        Ok(self.interface.state(state)?.value(|data| {
            data.map(|d| String::from_utf8_lossy(d).into_owned()).unwrap_or_default()
        }))
    }

    /// The path of `srs.toml`.
    pub fn config(&self) -> Result<String> {
        self.text("config")
    }

    /// The path of the plugins folder.
    pub fn plugins(&self) -> Result<String> {
        self.text("plugins")
    }

    /// The version of srs, e.g. `0.1.0`.
    pub fn version(&self) -> Result<String> {
        self.text("version")
    }

    /// The git commit srs was built from, if known.
    pub fn commit(&self) -> Result<String> {
        self.text("commit")
    }

    /// What to start, if it was given on the command line of srs. Empty otherwise.
    pub fn command(&self) -> Result<String> {
        self.text("command")
    }

    /// The DLLs that connect a process to srs, one for each kind of process (x64 and x86).
    pub fn hooks(&self) -> Result<Vec<String>> {
        Ok(self.text("hooks")?.lines().map(String::from).collect())
    }

    /// More DLLs for every process, from the command line of srs.
    pub fn dlls(&self) -> Result<Vec<String>> {
        Ok(self.text("dlls")?.lines().map(String::from).collect())
    }

    /// The language of what srs writes to the config, e.g. `zh`.
    pub fn language(&self) -> Result<String> {
        self.text("language")
    }

    /// Whether srs was asked for debug output.
    pub fn debug(&self) -> Result<bool> {
        Ok(self.text("debug")? == "1")
    }

    /// Whether srs only says what plugins say (`srs.exe --describe`), so that nothing is to start.
    pub fn describing(&self) -> Result<bool> {
        Ok(self.text("describe")? == "1")
    }

    /// Ends srs, with `code` for whoever started it.
    pub fn exit(&self, code: u32) -> Result<()> {
        let state = self.interface.state("exit")?;
        if state.has_subscribers() {
            state.set(&code.to_le_bytes());
            Ok(())
        } else {
            Err(Error("no subscriber for 'exit'".into()))
        }
    }

    /// Fired when a process with the hook has read its settings.
    pub fn on_hook_ready(&self, f: impl Fn() + Send + Sync + 'static) -> Result<Subscription> {
        self.interface.state("srs.hook.ready")?.subscribe(false, move |u| {
            if u.data.is_some() {
                f();
            }
        })
    }

    /// Runs when a process with the hook connects, before it learns its devices and settings.
    pub fn on_handshake(&self, f: impl Fn() + Send + Sync + 'static) -> Result<()> {
        self.interface.hook("handshake")?.attach(move |_| {
            f();
            Flow::Continue
        })
    }

    /// DIP switch `n` (1 to 8) of the cabinet. The hook reads it when the game starts.
    pub fn dipsw(&self, n: u8) -> Result<DipSwitch> {
        self.interface.state(&format!("dipsw.{n}")).map(DipSwitch)
    }
}

/// A DIP switch of the cabinet, see [`Srs::dipsw`].
#[must_use]
#[derive(Clone)]
pub struct DipSwitch(pub State);

impl DipSwitch {
    pub fn set(&self, on: bool) {
        self.0.set(&[u8::from(on)]);
    }
}
