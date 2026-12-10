use std::sync::{Arc, RwLock};

use windows_sys::core::HRESULT;
use windows_sys::Win32::Foundation::{S_FALSE, S_OK};

use winhook::dprintf;
use winhook::log::log_commands;

use crate::command::{Chain, Command, CommandFn};
use crate::interface::{Event, HookFlow};
use crate::plugin::Plugin;

/// Names a device gives to its opcodes, used for readable command logging.
pub type CommandNames = &'static [(u32, &'static str)];

/// Which hook point on a `Device` a handler attaches to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeviceHook {
    /// Pre-execution command handler chain (`Flow::Stop` handles the command; `Flow::Continue`
    /// falls through to the next handler / default).
    Command,
    /// Post-execution reply hook chain (mutates `cmd.out`/`cmd.status`/`cmd.reply` after the
    /// command handler finishes, without bypassing builtin logic, simple `State`, or `Event`s).
    Reply,
}

/// What a device's command parser talks to: either a local `Device` (in unit tests) or an IPC
/// proxy to `srs.exe`.
pub trait Endpoint: Send + Sync {
    /// Returns `true` if a plugin handled `opcode`, `false` if unimplemented.
    fn dispatch(&self, opcode: u32, cmd: &mut Command) -> bool;
    fn raw(&self) -> Option<Arc<dyn RawDevice>>;
}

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

/// Device-level hooks (`command`, `reply`) and broadcast (`device.<kind>.command`) shared by all
/// units of a device kind.
pub(crate) struct Kind {
    pub name: String,
    names: RwLock<CommandNames>,
    /// `command` hook chain: ordered by `Plugin::priority_key` descending (highest priority first).
    command_hooks: RwLock<Chain>,
    /// `reply` hook chain: post-execution reply modifiers.
    reply_hooks: RwLock<Chain>,
    /// Broadcasts `device.<kind>.command` snapshots when at least one plugin subscribes.
    command_event: Arc<Event>,
}

impl Kind {
    pub fn new(name: &str, names: CommandNames) -> Self {
        Self {
            name: name.to_string(),
            names: RwLock::new(names),
            command_hooks: RwLock::new(Arc::from(Vec::new())),
            reply_hooks: RwLock::new(Arc::from(Vec::new())),
            command_event: Arc::new(Event::default()),
        }
    }

    pub fn command_name(&self, opcode: u32) -> String {
        match self.names.read().unwrap().iter().find(|(op, _)| *op == opcode) {
            Some((_, name)) => format!("cmd.{}.{name}", self.name),
            None => format!("cmd.{}.0x{opcode:02x}", self.name),
        }
    }

    pub fn attach_hook(&self, which: DeviceHook, plugin: &Arc<Plugin>, handler: CommandFn) {
        let slot = match which {
            DeviceHook::Command => &self.command_hooks,
            DeviceHook::Reply => &self.reply_hooks,
        };
        let mut handlers = slot.write().unwrap();
        let mut list = handlers.to_vec();
        list.push((plugin.clone(), handler));
        list.sort_by_key(|(p, _)| std::cmp::Reverse(p.priority_key()));
        *handlers = list.into();
    }

    pub fn set_command_names(&self, names: CommandNames) {
        *self.names.write().unwrap() = names;
    }

    pub fn has_command_hooks(&self) -> bool {
        self.command_hooks.read().unwrap().iter().any(|(p, _)| p.alive())
    }

    pub fn command_event(&self) -> Arc<Event> {
        self.command_event.clone()
    }

    pub fn hooks_chain(&self, which: DeviceHook) -> Vec<Arc<Plugin>> {
        let slot = match which {
            DeviceHook::Command => &self.command_hooks,
            DeviceHook::Reply => &self.reply_hooks,
        };
        let handlers = slot.read().unwrap();
        let mut plugins: Vec<_> = handlers
            .iter()
            .filter(|(p, _)| p.alive())
            .map(|(p, _)| p.clone())
            .collect();
        plugins.dedup_by_key(|p| p.id);
        plugins
    }
}

/// Raw OS transport that exposes a device to the game process.
///
/// The hook DLL only knows how to proxy these generic transports over IPC; it has no knowledge
/// of device-specific protocols (which live in the `emulate` plugin).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Transport {
    /// Bus-only device (no Win32 hook in the game process).
    Virtual,
    /// Virtual COM port (`COM<port>`).
    Serial {
        port: u32,
        baud_rate: u32,
        throttle_async_read: bool,
    },
    /// Virtual HID device registered via SetupAPI under `HID_GUID`.
    Hid { path: String },
    /// Virtual Win32 IOCTL driver path (e.g. `\??\FddDriver`, `\\.\sghwmonitor`).
    Ioctl { path: String },
    /// Network control plane (DNS resolver hook + optional netenv override).
    Net,
}

/// An emulated device, as its command parser sees it.
pub struct Device {
    /// `nfc`, or `led15070.0` if there can be several.
    pub id: String,
    pub(crate) kind: Arc<Kind>,
    pub(crate) unit: u32,
    pub transport: Transport,
    claims: RwLock<Vec<(Arc<Plugin>, Arc<dyn RawDevice>)>>,
}

impl Device {
    pub(crate) fn new(id: String, kind: Arc<Kind>, unit: u32, transport: Transport) -> Self {
        Self {
            id,
            kind,
            unit,
            transport,
            claims: RwLock::default(),
        }
    }

    pub(crate) fn claim(&self, plugin: &Arc<Plugin>, raw: Arc<dyn RawDevice>) {
        let mut claims = self.claims.write().unwrap();
        claims.push((plugin.clone(), raw));
        claims.sort_by_key(|(plugin, _)| plugin.priority_key());
    }

    pub fn set_command_names(&self, names: CommandNames) {
        self.kind.set_command_names(names);
    }

    /// True when at least one live plugin has claimed the raw transport or hooked commands.
    pub fn is_active(&self) -> bool {
        self.raw().is_some() || self.kind.has_command_hooks()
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

    /// Runs the `command` hook chain (stopping on `HookFlow::Stop`), then the `reply` hook chain
    /// if handled, and finally broadcasts `device.<kind>.command` if subscribed.
    pub fn dispatch(&self, opcode: u32, cmd: &mut Command) -> bool {
        // No lock is held while plugins run.
        let chain = self.kind.command_hooks.read().unwrap().clone();
        let preset_status = cmd.status;
        let preset_reply = cmd.reply;
        cmd.opcode = opcode;
        cmd.unit = self.unit;
        cmd.handled = false;

        for (plugin, handler) in chain.iter() {
            if !plugin.alive() {
                continue;
            }
            cmd.out.clear();
            cmd.status = preset_status;
            cmd.reply = preset_reply;
            if handler(cmd) == HookFlow::Stop {
                cmd.handled = true;
                break;
            }
        }

        if cmd.handled {
            cmd.out.truncate(cmd.out_cap);
            let replies = self.kind.reply_hooks.read().unwrap().clone();
            if !replies.is_empty() {
                for (plugin, handler) in replies.iter() {
                    if !plugin.alive() {
                        continue;
                    }
                    if handler(cmd) == HookFlow::Stop {
                        break;
                    }
                }
                cmd.out.truncate(cmd.out_cap);
            }
        } else {
            cmd.out.clear();
        }

        if self.kind.command_event.has_subscribers() {
            let req_len = cmd.data.len().min(u16::MAX as usize);
            let mut payload = Vec::with_capacity(15 + req_len + cmd.out.len());
            payload.extend_from_slice(&cmd.opcode.to_le_bytes());
            payload.extend_from_slice(&cmd.unit.to_le_bytes());
            payload.extend_from_slice(&cmd.status.to_le_bytes());
            payload.push(cmd.handled as u8);
            payload.extend_from_slice(&(req_len as u16).to_le_bytes());
            payload.extend_from_slice(&cmd.data[..req_len]);
            payload.extend_from_slice(&cmd.out);
            self.kind.command_event.publish(&payload);
        }

        if log_commands() {
            let (name, unit, data) = (self.kind.command_name(opcode), cmd.unit, cmd.data);
            if cmd.handled {
                dprintf!("{name}[{unit}] {data:02x?} -> status={} {:02x?}\n", cmd.status, cmd.out);
            } else {
                dprintf!("{name}[{unit}] {data:02x?} -> nobody handles it\n");
            }
        }
        cmd.handled
    }
}

impl Endpoint for Device {
    fn dispatch(&self, opcode: u32, cmd: &mut Command) -> bool {
        Device::dispatch(self, opcode, cmd)
    }

    fn raw(&self) -> Option<Arc<dyn RawDevice>> {
        Device::raw(self)
    }
}
