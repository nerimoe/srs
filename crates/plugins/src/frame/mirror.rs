//! What the `frame.*` plugins share about their mirrors, see [`Mirrored`]: whether the game side may
//! use the answers, the answers themselves (a `State` each), and what the ring says afterwards. A
//! plugin only says which requests it mirrors and how an answer is made.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use srs_plugin::command::Dispatcher;
use srs_plugin::device::{Device, MirrorEvent, MirrorSpec, RawDevice};
use srs_plugin::{Result, State};

/// The answers that a device has made ahead of time, by the name of their mirror.
pub(super) struct Mirrors {
    commands: Dispatcher,
    enabled: AtomicBool,
    answers: Vec<(String, State)>,
}

impl Mirrors {
    /// The states `<prefix><name>` of `frame.<device>::answer`.
    pub fn new(commands: &Dispatcher, prefix: &str, names: &[&str]) -> Result<Self> {
        let mut answers = Vec::with_capacity(names.len());
        for name in names {
            answers.push((name.to_string(), commands.answer_state(&format!("{prefix}{name}"))?));
        }
        Ok(Self { commands: commands.clone(), enabled: AtomicBool::new(false), answers })
    }

    /// For a device with nothing to mirror.
    pub fn detached(commands: &Dispatcher) -> Self {
        Self { commands: commands.clone(), enabled: AtomicBool::new(false), answers: Vec::new() }
    }

    /// Tells the device which request each answer is for. Again, if the request has changed.
    pub fn bind(&self, device: &Device, specs: &[(&str, MirrorSpec)]) -> Result<()> {
        for (name, spec) in specs {
            if let Some((_, state)) = self.answers.iter().find(|(n, _)| n == name) {
                device.mirror(name, spec, state)?;
            }
        }
        Ok(())
    }

    /// Whether the game side may use the answers, which is up to the mux.
    pub fn enabled(&self) -> bool {
        self.enabled.load(Ordering::Acquire)
    }

    pub fn set(&self, name: &str, answer: &[u8]) {
        if let Some((_, state)) = self.answers.iter().find(|(n, _)| n == name) {
            state.set(answer);
        }
    }

    pub fn set_all(&self, answer: &[u8]) {
        for (_, state) in &self.answers {
            state.set(answer);
        }
    }

    pub fn release(&self, name: &str) {
        if let Some((_, state)) = self.answers.iter().find(|(n, _)| n == name) {
            state.release();
        }
    }

    pub fn release_all(&self) {
        for (_, state) in &self.answers {
            state.release();
        }
    }

    /// Logs a command that the game side answered by itself.
    pub fn record(
        &self,
        unit: u32,
        addr: u32,
        opcode: u32,
        request: &[u8],
        reply: &[u8],
        status: u32,
    ) {
        self.commands.record_mirrored(unit, addr, opcode, request, reply, status);
    }
}

/// A device that answers from mirrors.
pub(super) trait Mirrored: RawDevice {
    fn mirrors(&self) -> &Mirrors;

    /// Makes the answers, as the game side may use them. What cannot be answered ahead is released.
    fn publish(&self);

    /// Logs what the game side answered.
    fn recorded(&self, event: &MirrorEvent<'_>);

    /// Brings the answers up to date after something that they depend on has changed.
    fn sync_mirrors(&self) {
        match self.mirrors().enabled() {
            true => self.publish(),
            false => self.mirrors().release_all(),
        }
    }

    fn overflowed(&self, delta: u64, total: u64) {
        self.mirrors().commands.record_mirror_overflow(delta, total);
    }
}

/// Makes `device` follow whether the game side may use its mirrors.
pub(super) fn follow<D: Mirrored>(commands: &Dispatcher, device: &Arc<D>) -> Result<()> {
    let answers: Vec<&State> = device.mirrors().answers.iter().map(|(_, state)| state).collect();
    let device = Arc::downgrade(device);
    commands.on_snapshot(&answers, move |enabled| {
        if let Some(device) = device.upgrade() {
            device.mirrors().enabled.store(enabled, Ordering::Release);
            device.sync_mirrors();
        }
    })?;
    Ok(())
}
