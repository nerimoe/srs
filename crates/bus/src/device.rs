use std::collections::BTreeMap;
use std::sync::{Arc, RwLock};

use windows_sys::core::HRESULT;
use windows_sys::Win32::Foundation::{S_FALSE, S_OK};

use winhook::dprintf;
use winhook::log::log_commands;

use crate::command::{Command, CommandFn};
use crate::plugin::Plugin;

/// Names a device gives to its opcodes. Others are called `0x<opcode>`.
pub type CommandNames = &'static [(u32, &'static str)];

/// Replaces a whole device, including its command parser.
pub trait RawDevice: Send + Sync {
    fn on_open(&self) -> HRESULT {
        S_OK
    }
    fn on_close(&self) {}
    fn on_write(&self, _data: &[u8]) -> HRESULT {
        S_OK
    }
    /// Must not block: return 0 when there is nothing to read.
    fn on_read(&self, _out: &mut [u8]) -> Result<usize, HRESULT> {
        Ok(0)
    }
    /// `Err(S_FALSE)` falls back to the usual handling.
    fn on_ioctl(&self, _code: u32, _data: &[u8], _out: &mut [u8]) -> Result<usize, HRESULT> {
        Err(S_FALSE)
    }
}

/// Handlers of a kind of device. Units of the same kind share them.
pub(crate) struct Kind {
    pub name: String,
    names: CommandNames,
    /// Per opcode, in load order.
    handlers: RwLock<BTreeMap<u32, Vec<(Arc<Plugin>, CommandFn)>>>,
}

impl Kind {
    pub fn new(name: &str, names: CommandNames) -> Self {
        Self {
            name: name.to_string(),
            names,
            handlers: RwLock::default(),
        }
    }

    fn opcode(&self, command: &str) -> Option<u32> {
        match command.strip_prefix("0x") {
            Some(hex) => u32::from_str_radix(hex, 16).ok(),
            None => self.names.iter().find(|(_, name)| *name == command).map(|(op, _)| *op),
        }
    }

    pub fn command_name(&self, opcode: u32) -> String {
        match self.names.iter().find(|(op, _)| *op == opcode) {
            Some((_, name)) => format!("cmd.{}.{name}", self.name),
            None => format!("cmd.{}.0x{opcode:02x}", self.name),
        }
    }

    /// False if there is no such command.
    pub fn add_handler(&self, plugin: &Arc<Plugin>, command: &str, handler: CommandFn) -> bool {
        let Some(opcode) = self.opcode(command) else {
            return false;
        };
        let mut handlers = self.handlers.write().unwrap();
        let chain = handlers.entry(opcode).or_default();
        chain.push((plugin.clone(), handler));
        chain.sort_by_key(|(plugin, _)| plugin.id);
        true
    }

    /// Who handles which command, the plugin that is asked first in front.
    pub fn chains(&self) -> Vec<(String, Vec<Arc<Plugin>>)> {
        let handlers = self.handlers.read().unwrap();
        let chains = handlers.iter().map(|(opcode, chain)| {
            let alive = chain.iter().rev().map(|(p, _)| p.clone()).filter(|p| p.alive());
            let mut plugins: Vec<_> = alive.collect();
            plugins.dedup_by_key(|p| p.id);
            (self.command_name(*opcode), plugins)
        });
        chains.collect()
    }
}

/// An emulated device, as its command parser sees it.
pub struct Device {
    /// `nfc`, or `led15070.0` if there can be several.
    pub id: String,
    pub(crate) kind: Arc<Kind>,
    pub(crate) unit: u32,
    claims: RwLock<Vec<(Arc<Plugin>, Arc<dyn RawDevice>)>>,
}

impl Device {
    pub(crate) fn new(id: String, kind: Arc<Kind>, unit: u32) -> Self {
        Self {
            id,
            kind,
            unit,
            claims: RwLock::default(),
        }
    }

    pub(crate) fn claim(&self, plugin: &Arc<Plugin>, raw: Arc<dyn RawDevice>) {
        let mut claims = self.claims.write().unwrap();
        claims.push((plugin.clone(), raw));
        claims.sort_by_key(|(plugin, _)| plugin.id);
    }

    /// The plugin that replaced this device. Of several, the one loaded last.
    pub fn raw(&self) -> Option<Arc<dyn RawDevice>> {
        let claims = self.claims.read().unwrap();
        claims.iter().rev().find(|(p, _)| p.alive()).map(|(_, raw)| raw.clone())
    }

    /// Plugins that replaced this device, the effective one first.
    pub(crate) fn claimants(&self) -> Vec<Arc<Plugin>> {
        let claims = self.claims.read().unwrap();
        claims.iter().rev().map(|(p, _)| p.clone()).filter(|p| p.alive()).collect()
    }

    /// Asks the plugins that handle `opcode`, the one loaded last first, until one does not
    /// pass. `None` if nobody is left.
    pub fn dispatch(&self, opcode: u32, cmd: &mut Command) -> Option<HRESULT> {
        cmd.unit = self.unit;
        // No lock is held while plugins run.
        let chain: Vec<_> = {
            let handlers = self.kind.handlers.read().unwrap();
            let chain = handlers.get(&opcode).into_iter().flatten().rev();
            chain.filter(|(plugin, _)| plugin.alive()).map(|(_, f)| f.clone()).collect()
        };
        let (status, reply) = (cmd.status, cmd.reply);
        let result = chain.iter().find_map(|handler| {
            let hr = handler(cmd);
            if hr != S_FALSE {
                cmd.out.truncate(cmd.out_cap);
                return Some(hr);
            }
            cmd.out.clear();
            cmd.status = status;
            cmd.reply = reply;
            None
        });
        if log_commands() {
            let (name, unit, data) = (self.kind.command_name(opcode), cmd.unit, cmd.data);
            match result {
                Some(hr) => {
                    dprintf!("{name}[{unit}] {data:02x?} -> 0x{hr:08x} {:02x?}\n", cmd.out)
                }
                None => dprintf!("{name}[{unit}] {data:02x?} -> nobody handles it\n"),
            }
        }
        result
    }
}
