use std::sync::{Arc, RwLock};

use winhook::dprintf;
use winhook::log::log_commands;

use crate::interface::{without, Event, HookFlow};
use crate::plugin::Plugin;

pub type CommandFn = Arc<dyn Fn(&mut Command) -> HookFlow + Send + Sync>;
pub type CommandNames = &'static [(u32, &'static str)];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeviceHook {
    Command,
    Reply,
}

pub(crate) type Chain = Arc<[(Arc<Plugin>, CommandFn)]>;

pub struct Command<'a> {
    pub opcode: u32,
    pub unit: u32,
    pub data: &'a [u8],
    pub out: Vec<u8>,
    pub out_cap: usize,
    pub status: u32,
    pub reply: bool,
    pub(crate) handled: bool,
}

impl<'a> Command<'a> {
    pub fn new(data: &'a [u8], out_cap: usize) -> Self {
        Self::with_buffer(data, out_cap, Vec::new())
    }

    pub fn with_buffer(data: &'a [u8], out_cap: usize, mut buffer: Vec<u8>) -> Self {
        buffer.clear();
        Self {
            opcode: 0,
            unit: 0,
            data,
            out: buffer,
            out_cap,
            status: 0,
            reply: true,
            handled: false,
        }
    }

    pub fn into_out(self) -> Vec<u8> {
        self.out
    }

    pub fn handled(&self) -> bool {
        self.handled
    }

    pub fn set_handled(&mut self, handled: bool) {
        self.handled = handled;
    }
}

pub struct CommandChannel {
    pub name: String,
    names: RwLock<Vec<(u32, String)>>,
    command_hooks: RwLock<Chain>,
    reply_hooks: RwLock<Chain>,
    command_event: Arc<Event>,
}

impl CommandChannel {
    pub fn new(name: &str) -> Self {
        Self {
            name: name.to_string(),
            names: RwLock::default(),
            command_hooks: RwLock::new(Arc::from(Vec::new())),
            reply_hooks: RwLock::new(Arc::from(Vec::new())),
            command_event: Arc::new(Event::default()),
        }
    }

    pub fn set_command_name(&self, opcode: u32, name: &str) {
        let mut names = self.names.write().unwrap();
        if let Some(entry) = names.iter_mut().find(|(op, _)| *op == opcode) {
            entry.1 = name.to_string();
        } else {
            names.push((opcode, name.to_string()));
        }
    }

    pub fn set_command_names(&self, list: CommandNames) {
        let mut names = self.names.write().unwrap();
        names.clear();
        names.extend(list.iter().map(|&(op, n)| (op, n.to_string())));
    }

    pub fn command_name(&self, opcode: u32) -> String {
        match self.names.read().unwrap().iter().find(|(op, _)| *op == opcode) {
            Some((_, name)) => format!("cmd.{}.{name}", self.name),
            None => format!("cmd.{}.0x{opcode:02x}", self.name),
        }
    }

    pub fn attach_hook(self: &Arc<Self>, which: DeviceHook, plugin: &Arc<Plugin>, handler: CommandFn) {
        let slot = match which {
            DeviceHook::Command => &self.command_hooks,
            DeviceHook::Reply => &self.reply_hooks,
        };
        let mut handlers = slot.write().unwrap();
        let mut list = handlers.to_vec();
        list.push((plugin.clone(), handler));
        list.sort_by_key(|(p, _)| std::cmp::Reverse(p.priority_key()));
        *handlers = list.into();
        drop(handlers);
        let (channel, owner) = (self.clone(), plugin.clone());
        plugin.own(move || channel.detach_hooks(&owner));
    }

    fn detach_hooks(&self, plugin: &Arc<Plugin>) {
        for slot in [&self.command_hooks, &self.reply_hooks] {
            let mut handlers = slot.write().unwrap();
            *handlers = without(&handlers, plugin, |(p, _)| p);
        }
    }

    pub(crate) fn owners(&self) -> Vec<Arc<Plugin>> {
        let mut owners = self.command_event.owners();
        for slot in [&self.command_hooks, &self.reply_hooks] {
            owners.extend(slot.read().unwrap().iter().map(|(p, _)| p.clone()));
        }
        owners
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

    pub fn dispatch(&self, unit: u32, opcode: u32, cmd: &mut Command) -> bool {
        let chain = self.command_hooks.read().unwrap().clone();
        let preset_status = cmd.status;
        let preset_reply = cmd.reply;
        cmd.opcode = opcode;
        cmd.unit = unit;
        cmd.handled = false;

        for (plugin, handler) in chain.iter() {
            let Some(_entered) = plugin.enter() else {
                continue;
            };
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
            let replies = self.reply_hooks.read().unwrap().clone();
            if !replies.is_empty() {
                for (plugin, handler) in replies.iter() {
                    let Some(_entered) = plugin.enter() else {
                        continue;
                    };
                    if handler(cmd) == HookFlow::Stop {
                        break;
                    }
                }
                cmd.out.truncate(cmd.out_cap);
            }
        } else {
            cmd.out.clear();
        }

        if self.command_event.has_subscribers() {
            let req_len = cmd.data.len().min(u16::MAX as usize);
            let mut payload = Vec::with_capacity(15 + req_len + cmd.out.len());
            payload.extend_from_slice(&cmd.opcode.to_le_bytes());
            payload.extend_from_slice(&cmd.unit.to_le_bytes());
            payload.extend_from_slice(&cmd.status.to_le_bytes());
            payload.push(cmd.handled as u8);
            payload.extend_from_slice(&(req_len as u16).to_le_bytes());
            payload.extend_from_slice(&cmd.data[..req_len]);
            payload.extend_from_slice(&cmd.out);
            self.command_event.publish(&payload);
        }

        if log_commands() {
            let (name, unit, data) = (self.command_name(opcode), cmd.unit, cmd.data);
            if cmd.handled {
                dprintf!("{name}[{unit}] {data:02x?} -> status={} {:02x?}\n", cmd.status, cmd.out);
            } else {
                dprintf!("{name}[{unit}] {data:02x?} -> nobody handles it\n");
            }
        }
        cmd.handled
    }
}
