//! Advanced synchronous protocol command layer (`frame.<device>`, `mux.<device>`).
//!
//! Prefer asynchronous `State` services (such as `srs-sega`'s wrappers): they
//! run on your plugin's own thread and cannot stall the game or other plugins. Passive observers
//! should use [`Handlers::on_done`] (subscribes to a `State`), which cannot stall anyone.
//!
//! ```text
//! device ── frame.nfc ── mux.nfc ─┬─ emulate.nfc
//!  bytes     commands             └─ other plugins
//! ```
//!
//! - A *frame parser* turns the bytes of a device into commands, and answers into bytes. It offers the
//!   service `frame.<device>`. Its commands belong to one plugin alone, see [`Commands::claim`].
//! - Usually that is the *multiplexer*, which offers `mux.<device>`, where any number of plugins can
//!   answer commands, see [`Handlers`].
//!
//! Handlers attached to `mux.<device>` run synchronously on the multiplexer's worker thread: keep
//! them fast. Handlers slower than 50 ms are logged by plugin name, and any handler that stalls
//! past 1.5 s is detached and quarantined until the plugin restarts while the multiplexer spawns a
//! replacement worker so other plugins keep running.
//!
//! Whoever claims the device or its commands takes the place of everything behind it. It can offer the
//! service of what it replaces, with [`Dispatcher`] and [`serve_mux`], and then plugins that use this
//! service go on as before.
//!
//! Both sides run in srs.exe, so a command travels as the address of a [`CCommand`] in the payload of a
//! hook: the exclusive hook `commands` of a frame parser, and the hooks `command` and `reply` of a
//! multiplexer.

use std::marker::PhantomData;
use std::ops::Deref;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use crate::abi::{self, CCommand, NOBODY};
use crate::mux::TIMEOUT;
pub use crate::mux::{serve_mux, serve_mux_waiting};
use crate::{
    err, guard, leak, slice, Callback, Ctx, Export, Flow, Hook, HookRef, Import, Interface,
    MergeMode, Result, State, Subscription, H,
};

/// The game has opened the device. Like [`OP_CLOSE`], the same for all devices, and there is nothing to
/// answer.
pub const OP_OPEN: u32 = 0xFFFF_FF01;
pub const OP_CLOSE: u32 = 0xFFFF_FF02;

/// A device with commands. Its name is that of the service of its built-in emulation.
pub trait HasCommands: 'static {
    const FRAME: &'static str;
    const MUX: &'static str;
}

/// Implements [`HasCommands`], for `Frame<MyDevice>` and `Mux<MyDevice>`.
#[macro_export]
macro_rules! commands {
    ($($name:ident = $device:literal),+ $(,)?) => {$(
        impl $crate::command::HasCommands for $name {
            const FRAME: &'static str = concat!("frame.", $device);
            const MUX: &'static str = concat!("mux.", $device);
        }
    )+};
}

/// The commands of a device as its frame parser offers them: `Frame<Nfc>`
#[derive(Clone, Copy)]
pub struct Frame<D>(Commands, PhantomData<fn() -> D>);

/// The commands of a device as the multiplexer offers them: `Mux<Nfc>`
#[derive(Clone)]
pub struct Mux<D>(Handlers, PhantomData<fn() -> D>);

macro_rules! typed {
    ($name:ident, $inner:ident, $service:ident) => {
        impl<D> Deref for $name<D> {
            type Target = $inner;
            fn deref(&self) -> &$inner {
                &self.0
            }
        }
        impl<D: HasCommands> Import for $name<D> {
            const INTERFACE: &'static str = D::$service;
            fn new(interface: Interface) -> Result<Self> {
                Ok(Self($inner::new(interface)?, PhantomData))
            }
        }
    };
}
typed!(Frame, Commands, FRAME);
typed!(Mux, Handlers, MUX);

/// See [`Frame`].
#[derive(Clone, Copy)]
pub struct Commands {
    iface: Interface,
    hook: HookRef,
}

impl Commands {
    pub fn new(frame: Interface) -> Result<Self> {
        Ok(Self { iface: frame, hook: frame.hook("commands")? })
    }

    pub(crate) fn iface(&self) -> Interface {
        self.iface
    }

    /// Answers all commands. The multiplexer stops along with all plugins that depend on it, unless you
    /// [offer one yourself](serve_mux). What you don't answer is an error for the game.
    pub fn claim<F>(&self, f: F) -> Result<()>
    where
        F: Fn(&mut Request<'_>) -> Flow + Send + Sync + 'static,
    {
        attach(&self.hook, f)
    }

    /// Notifies the frame parser whether upstream handlers allow fast device snapshots (`true`)
    /// or require live per-command dispatch (`false`).
    pub fn notify_snapshot(&self, enabled: bool) {
        if let Some(state) = self.snapshot_state() {
            state.set(&[u8::from(enabled)]);
        }
    }

    /// Where the frame parser learns about snapshots, if it mirrors any.
    pub(crate) fn snapshot_state(&self) -> Option<State> {
        self.iface.has("snapshot").then(|| self.iface.state("snapshot").ok()).flatten()
    }

    /// Where the frame parser is asked to make its answers again, if it mirrors any.
    pub(crate) fn snapshot_refresh_state(&self) -> Option<State> {
        let has = self.iface.has(SNAPSHOT_REFRESH);
        has.then(|| self.iface.state(SNAPSHOT_REFRESH).ok()).flatten()
    }
}

/// The state of a frame parser that asks it to make its mirrored answers again.
const SNAPSHOT_REFRESH: &str = "snapshot.refresh";

/// See [`Mux`]. For every command, plugins are asked one after the other, external ones before built-in
/// ones:
///
/// - `Flow::Stop`: that is the answer.
/// - `Flow::Continue` after something like [`Request::reply`] or [`Request::answer`]: that is the answer
///   unless somebody behind you has another one. For what others should know about, too.
/// - `Flow::Continue` otherwise: not yours.
///
/// Commands that belong together should not be answered by different plugins. [`Request::hold`] makes
/// sure that you are asked first from then on.
#[derive(Clone)]
pub struct Handlers {
    iface: Interface,
    command: HookRef,
    reply: HookRef,
    log: State,
}

/// Handle returned by [`Handlers::snapshot_publisher`] for driving fast device snapshots.
#[derive(Clone)]
pub struct SnapshotPublisher {
    iface: Interface,
    snapshot: std::sync::Arc<OnceLock<Option<State>>>,
}

impl SnapshotPublisher {
    fn state(&self) -> Option<&State> {
        self.snapshot
            .get_or_init(|| {
                self.iface.has("snapshot").then(|| self.iface.state("snapshot").ok()).flatten()
            })
            .as_ref()
    }

    /// Requests a snapshot refresh when the mux permits snapshot caching.
    pub fn publish(&self) {
        if let Some(state) = self.state() {
            state.set(&[1]);
        }
    }

    /// Clears/disables device snapshot caching (for example while an extension hook requires live
    /// per-read polling).
    pub fn clear(&self) {
        if let Some(state) = self.state() {
            state.set(&[0]);
        }
    }
}

/// Keeps shared-memory mirroring disabled for one device while held (or until plugin stop).
pub struct PerReadOptOut(State);

impl PerReadOptOut {
    /// Updates the human-readable reason shown on the bus (`mux.<dev>.mirror.per_read`).
    pub fn set_reason(&self, reason: &str) {
        let name = unsafe {
            let h = self.0.raw_handle();
            let ptr = (h.api().plugin_name)(h.0);
            std::ffi::CStr::from_ptr(ptr).to_string_lossy().into_owned()
        };
        let reason = reason.trim();
        let line = if reason.is_empty() {
            format!("{name} per-read handler\n")
        } else {
            format!("{name} {reason}\n")
        };
        self.0.set(line.as_bytes());
    }
}

impl Drop for PerReadOptOut {
    fn drop(&mut self) {
        self.0.release();
    }
}

impl Handlers {
    pub fn new(mux: Interface) -> Result<Self> {
        Ok(Self {
            iface: mux,
            command: mux.hook("command")?,
            reply: mux.hook("reply")?,
            log: mux.state("commands")?,
        })
    }

    /// Explicitly opts this device out of shared-memory mirroring while the returned guard lives
    /// (use only when consecutive identical reads must execute synchronously on every game read).
    pub fn require_per_read(&self, reason: &str) -> Result<PerReadOptOut> {
        let opt_out = PerReadOptOut(self.iface.state("mirror.per_read")?);
        opt_out.set_reason(reason);
        Ok(opt_out)
    }

    /// Asks the mux/frame pipeline to rebuild mirrored answers through the current handler chain.
    pub fn refresh(&self) -> Result<()> {
        if self.iface.has("refresh") {
            self.iface.state("refresh")?.set(&[]);
        }
        Ok(())
    }

    /// Rebuilds the mirrored answers whenever `state` changes: for states that the answers are
    /// made from. srs itself asks for the rebuild, at once, and the game waits a moment for the
    /// new answers instead of reading the old ones.
    pub fn refresh_on(&self, state: &State) -> Result<()> {
        if self.iface.has("refresh") {
            state.forward_to(&self.iface.state("refresh")?, &[])?;
        }
        Ok(())
    }

    /// Declares that the callback of `subscription` may call [`Self::refresh`]: for answers made
    /// from what the callback works out, such as a count. The game then waits a moment for the
    /// new answers from the moment the subscription gets an update until the callback is done.
    pub fn refresh_after(&self, subscription: &Subscription) -> Result<()> {
        if self.iface.has("refresh") {
            subscription.feeds(&self.iface.state("refresh")?)?;
        }
        Ok(())
    }

    pub fn on_command<F>(&self, f: F) -> Result<()>
    where
        F: Fn(&mut Request<'_>) -> Flow + Send + Sync + 'static,
    {
        attach(&self.command, f)
    }

    /// Changes replies once they are complete. `Flow::Continue` keeps the changes and lets the next
    /// plugin see them, `Flow::Stop` keeps them and skips the rest.
    pub fn on_reply<F>(&self, f: F) -> Result<()>
    where
        F: Fn(&mut Request<'_>) -> Flow + Send + Sync + 'static,
    {
        self.reply.attach(move |h| {
            let Some(raw) = command_in(h.data()) else { return Flow::Continue };
            f(&mut Request::new(raw, NOBODY))
        })
    }

    /// Every command along with its reply, afterwards
    pub fn on_done(
        &self,
        f: impl Fn(CommandRecord<'_>) + Send + Sync + 'static,
    ) -> Result<Subscription> {
        self.log.subscribe(false, move |u| {
            let Some(data) = u.data else { return };
            if let Some(record) = CommandRecord::from_bytes(data) {
                f(record);
            }
        })
    }

    /// Returns a handle to notify the mux/frame chain when device snapshot data changes.
    pub fn snapshot_publisher(&self) -> SnapshotPublisher {
        SnapshotPublisher { iface: self.iface, snapshot: std::sync::Arc::default() }
    }
}

fn command_in<'a>(payload: &[u8]) -> Option<&'a mut CCommand> {
    let address = usize::from_ne_bytes(payload.try_into().ok()?);
    unsafe { (address as *mut CCommand).as_mut() }
}

/// Lets `f` answer the commands that arrive at `hook`.
fn attach<F>(hook: &HookRef, f: F) -> Result<()>
where
    F: Fn(&mut Request<'_>) -> Flow + Send + Sync + 'static,
{
    unsafe extern "C" fn call<F: Fn(&mut Request<'_>) -> Flow>(
        user_data: *mut std::ffi::c_void,
        input: *const u8,
        input_len: usize,
        _: abi::WriteBytesFn,
        _: *mut std::ffi::c_void,
    ) -> i32 {
        let Some(raw) = command_in(slice(input, input_len)) else { return abi::HOOK_CONTINUE };
        let owner: H = (*(user_data as *const Callback<F>)).owner;
        let me = (owner.api().plugin_id)(owner.0);
        // Somebody before us may have an answer, which stays unless we have one.
        let before = (raw.status, raw.reply, raw.out_len, raw.handled, raw.keep);
        (raw.status, raw.reply) = (raw.default_status, raw.default_reply);
        (raw.out_len, raw.handled, raw.keep) = (0, 0, 0);
        let flow = guard(user_data, None, |f: &F| Some(f(&mut Request::new(raw, me))));
        match flow {
            Some(Flow::Stop) => raw.handled = 1,
            Some(Flow::Continue) if raw.handled != 0 => {}
            // It may have written over parts of an earlier answer.
            None if raw.out_len > 0 => (raw.out_len, raw.handled, raw.keep) = (0, 0, 0),
            Some(Flow::Continue) | None => {
                (raw.status, raw.reply, raw.out_len, raw.handled, raw.keep) = before
            }
        }
        flow.unwrap_or(Flow::Continue) as i32
    }
    let attach = hook.0.api().hook_attach;
    match unsafe { attach(hook.0 .0, Some(call::<F>), leak(hook.0, f)) } {
        hr if hr < 0 => err("failed to attach a command handler"),
        _ => Ok(()),
    }
}

pub(crate) fn run(hook: &Hook, first: u32, raw: &mut CCommand) {
    unsafe extern "C" fn ignore(_: *mut std::ffi::c_void, _: *const u8, _: usize) {}
    let address = (raw as *mut CCommand as usize).to_ne_bytes();
    let nothing: *mut std::ffi::c_void = std::ptr::null_mut();
    let h = hook.as_hook_ref().0;
    let run = h.api().hook_run;
    unsafe { run(h.0, first, address.as_ptr(), address.len(), nothing.cast(), ignore, nothing) };
}

/// A command from the game. Framing, escaping and checksums are already handled.
pub struct Request<'a> {
    pub opcode: u32,
    /// LED board index; 0 for everything else.
    pub unit: u32,
    /// Where on the line the board is that it is for, as the protocol says: 0x08 for the LED board
    /// of the card reader, 0 for most.
    pub addr: u32,
    pub data: &'a [u8],
    pub(crate) raw: &'a mut CCommand,
    me: u32,
}

impl<'a> Request<'a> {
    fn new(raw: &'a mut CCommand, me: u32) -> Self {
        let data = unsafe { slice(raw.data, raw.len) };
        Self { opcode: raw.opcode, unit: raw.unit, addr: raw.addr, data, raw, me }
    }

    /// Answers the command, if there is nothing else to say.
    pub fn answer(&mut self) {
        self.raw.handled = 1;
    }

    /// Answers the command, and appends to the reply. What does not fit is cut off.
    pub fn reply(&mut self, data: &[u8]) {
        self.answer();
        let n = data.len().min(self.capacity());
        if n > 0 {
            unsafe {
                let end = self.raw.out.add(self.raw.out_len);
                std::ptr::copy_nonoverlapping(data.as_ptr(), end, n);
            }
        }
        self.raw.out_len += n;
    }

    /// Bytes written to the reply so far.
    pub fn out(&self) -> &[u8] {
        unsafe { slice(self.raw.out, self.raw.out_len) }
    }

    /// Mutable view of the bytes written to the reply so far.
    pub fn out_mut(&mut self) -> &mut [u8] {
        match self.raw.out.is_null() || self.raw.out_len == 0 {
            true => &mut [],
            false => unsafe { std::slice::from_raw_parts_mut(self.raw.out, self.raw.out_len) },
        }
    }

    /// Clears any reply bytes written so far.
    pub fn clear_reply(&mut self) {
        self.raw.out_len = 0;
    }

    /// How much more fits into the reply.
    pub fn capacity(&self) -> usize {
        self.raw.out_cap - self.raw.out_len
    }

    /// Protocol status byte (serial devices) or Win32 error code (IOCTL devices).
    pub fn status(&self) -> u32 {
        self.raw.status
    }

    /// Answers the command with a protocol status byte (nfc, led15070) or Win32 error code (nusec,
    /// hwmon).
    pub fn set_status(&mut self, status: impl Into<u32>) {
        self.answer();
        self.raw.status = status.into();
    }

    /// Whether to reply at all. Preset to what the hardware does.
    pub fn set_reply(&mut self, reply: bool) {
        self.answer();
        self.raw.reply = reply as u32;
    }

    /// Whether anything has answered the command, for those that look at it afterwards.
    pub fn answered(&self) -> bool {
        self.raw.handled != 0
    }

    /// Returns `true` when this invocation is a speculative mirror prebuild rather than a live game
    /// request. Handlers with event-consuming side effects should stay read-only during prebuild.
    pub fn is_prebuild(&self) -> bool {
        self.raw.prebuild != 0
    }

    /// This answer is also what the game gets while nobody is there to give one, e.g. because you have
    /// stopped, until you give another one to the same command. Meant for what a device says that has
    /// nothing to do: games don't forgive it if a device is gone for a while.
    pub fn keep(&mut self) {
        self.raw.keep = 1;
    }

    /// From now on you are asked first, for this unit: when a command starts something that only you can
    /// go on with. Ends with [`Self::release`], when somebody else does the same, and when the device is
    /// opened or closed.
    pub fn hold(&mut self) {
        self.raw.holder = self.me;
    }

    /// Ends [`Self::hold`], if it is yours.
    pub fn release(&mut self) {
        if self.held() {
            self.raw.holder = NOBODY;
        }
    }

    /// Whether you are the one who holds it.
    pub fn held(&self) -> bool {
        self.raw.holder == self.me
    }
}

/// A command and what became of it
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CommandRecord<'a> {
    pub opcode: u32,
    pub unit: u32,
    pub addr: u32,
    pub status: u32,
    pub answered: bool,
    pub mirrored: bool,
    pub request: &'a [u8],
    pub reply: &'a [u8],
}

impl<'a> CommandRecord<'a> {
    pub fn from_bytes(data: &'a [u8]) -> Option<Self> {
        let word = |at: usize| Some(u32::from_le_bytes(data.get(at..at + 4)?.try_into().ok()?));
        let request_len = u16::from_le_bytes(data.get(17..19)?.try_into().ok()?) as usize;
        let (request, reply) = data[19..].split_at_checked(request_len)?;
        let flags = data[16];
        Some(Self {
            opcode: word(0)?,
            unit: word(4)?,
            addr: word(8)?,
            status: word(12)?,
            answered: (flags & 1) != 0,
            mirrored: (flags & 2) != 0,
            request,
            reply,
        })
    }

    pub fn encode_into_slice(&self, out: &mut [u8]) -> Option<usize> {
        let request = &self.request[..self.request.len().min(u16::MAX as usize)];
        let need = 19 + request.len() + self.reply.len();
        if out.len() < need {
            return None;
        }
        for (i, word) in [self.opcode, self.unit, self.addr, self.status].into_iter().enumerate() {
            out[i * 4..(i + 1) * 4].copy_from_slice(&word.to_le_bytes());
        }
        out[16] = (self.answered as u8) | ((self.mirrored as u8) << 1);
        out[17..19].copy_from_slice(&(request.len() as u16).to_le_bytes());
        out[19..19 + request.len()].copy_from_slice(request);
        out[19 + request.len()..need].copy_from_slice(self.reply);
        Some(need)
    }

    pub fn encode_into(&self, out: &mut Vec<u8>) {
        let base = out.len();
        let need = 19 + self.request.len().min(u16::MAX as usize) + self.reply.len();
        out.resize(base + need, 0);
        self.encode_into_slice(&mut out[base..]);
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::new();
        self.encode_into(&mut out);
        out
    }
}

/// What became of a command
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Answer {
    /// Otherwise say so to the game in the way the device would.
    pub answered: bool,
    pub status: u32,
    pub reply: bool,
    pub len: usize,
}

/// How long a command may take before it is worth a line in the log.
const SLOW: Duration = Duration::from_millis(100);

/// The side of the frame parser
#[derive(Clone)]
pub struct Dispatcher {
    ctx: Ctx,
    export: Export,
    commands: Hook,
    mirrored: State,
    mirror_dropped: State,
    names: &'static [(u32, &'static str)],
    wait: Option<Wait>,
}

/// A command with which the game waits for something to happen, such as for a card. While the
/// answer says that nothing has, the mux may ask everybody again, see [`serve_mux_waiting`].
#[derive(Clone, Copy, Debug)]
pub struct Wait {
    pub addr: u32,
    pub opcode: u32,
    /// The reply that says that nothing has happened yet, with status 0.
    pub nothing: &'static [u8],
    /// Until how long after the game asked. Well before it gives up.
    pub within: Duration,
}

impl Wait {
    /// Whether `raw` is this command, answered with nothing yet.
    pub(crate) fn nothing_in(&self, raw: &CCommand) -> bool {
        raw.handled != 0
            && (raw.addr, raw.opcode, raw.status) == (self.addr, self.opcode, 0)
            && unsafe { slice(raw.out, raw.out_len) } == self.nothing
    }
}

impl Dispatcher {
    /// Offers the commands of a device as `service`. `names` are for the log.
    pub fn provide(ctx: Ctx, service: &str, names: &'static [(u32, &'static str)]) -> Result<Self> {
        let export = ctx.provide(service)?;
        let commands = export.exclusive_hook("commands")?;
        let mirrored = export.state("mirror.commands", MergeMode::Latest)?;
        let mirror_dropped = export.state("mirror.dropped", MergeMode::Latest)?;
        Ok(Self { ctx, export, commands, mirrored, mirror_dropped, names, wait: None })
    }

    /// Creates a response state `answer.<name>` on this `frame.<dev>` service.
    pub fn answer_state(&self, name: &str) -> Result<State> {
        self.export.state(&format!("answer.{name}"), MergeMode::Highest)
    }

    /// Registers a handler invoked when upstream mux availability for fast device snapshots
    /// changes (state `snapshot`) or a refresh is requested (state `snapshot.refresh`), with
    /// whether the game side may use the answers. It [feeds](Subscription::feeds) the answer
    /// states of `answers`: the handler is what rebuilds them.
    ///
    /// The two are states of their own, as only one of them says whether: a request to make the
    /// answers again that is late does not say that the game side may use them.
    pub fn on_snapshot(
        &self,
        answers: &[&State],
        f: impl Fn(bool) + Send + Sync + 'static,
    ) -> Result<()> {
        let f = std::sync::Arc::new(f);
        let may = self.snapshot()?;
        let changed = f.clone();
        let subscription = may.subscribe(false, move |u| {
            if let Some(data) = u.data {
                changed(data.first().copied().unwrap_or(0) != 0);
            }
        })?;
        let iface = self.export.as_interface();
        let again = self
            .export
            .state(SNAPSHOT_REFRESH, MergeMode::Latest)
            .or_else(|_| iface.state(SNAPSHOT_REFRESH))?;
        let refresh = again.subscribe(false, move |_| {
            f(may.value(|v| v.is_some_and(|v| v.first().is_some_and(|b| *b != 0))));
        })?;
        for answer in answers {
            subscription.feeds(answer)?;
            refresh.feeds(answer)?;
        }
        Ok(())
    }

    /// What the mux says of fast device snapshots: `[1]` while the game side may use answers made
    /// ahead, `[0]` while it may not. It says so before it hands back an answer that is not to be
    /// used again, so whoever keeps answers asks this, and does not wait for [`Self::on_snapshot`].
    pub fn snapshot(&self) -> Result<State> {
        let iface = self.export.as_interface();
        self.export.state("snapshot", MergeMode::Latest).or_else(|_| iface.state("snapshot"))
    }

    /// Returns `true` when `SRS_LOG_COMMANDS` logging is active.
    pub fn logs_commands(&self) -> bool {
        log_commands()
    }

    /// The game waits for something with this command, so it may take that long, see [`Wait`].
    pub fn waits(self, wait: Wait) -> Self {
        Self { wait: Some(wait), ..self }
    }

    /// Gets a command answered. `status` and `reply` are what applies unless somebody says otherwise.
    pub fn dispatch(
        &self,
        unit: u32,
        opcode: u32,
        data: &[u8],
        out: &mut [u8],
        status: u32,
        reply: bool,
    ) -> Answer {
        self.dispatch_at(unit, 0, opcode, data, out, status, reply)
    }

    fn command_label(&self, addr: u32, opcode: u32) -> String {
        let name = match self.names.iter().find(|(op, _)| *op == opcode) {
            Some((_, name)) => name.to_string(),
            None => format!("0x{opcode:02x}"),
        };
        match addr {
            0 => name,
            addr => format!("{name}@{addr:02x}"),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn log_command(
        &self,
        unit: u32,
        addr: u32,
        opcode: u32,
        data: &[u8],
        out: &[u8],
        status: u32,
        answered: bool,
        mirrored: bool,
    ) {
        let name = self.command_label(addr, opcode);
        match (answered, mirrored) {
            (true, false) => {
                self.ctx.log(format!("{name}[{unit}] {data:02x?} -> status={status} {out:02x?}"))
            }
            (true, true) => self
                .ctx
                .log(format!("{name}[{unit}] {data:02x?} -> [mirror] status={status} {out:02x?}")),
            (false, _) => self.ctx.log(format!("{name}[{unit}] {data:02x?} -> nobody answers")),
        }
    }

    /// Records a command answered locally by the game-side SHM mirror onto `mirror.commands`
    /// and `SRS_LOG_COMMANDS` asynchronously without blocking or sending fake commands down `Hook("commands")`.
    pub fn record_mirrored(
        &self,
        unit: u32,
        addr: u32,
        opcode: u32,
        data: &[u8],
        out: &[u8],
        status: u32,
    ) {
        let record = CommandRecord {
            opcode,
            unit,
            addr,
            status,
            answered: true,
            mirrored: true,
            request: data,
            reply: out,
        };
        let mut buf = [0u8; 544];
        if let Some(need) = record.encode_into_slice(&mut buf) {
            self.mirrored.set(&buf[..need]);
        } else {
            self.mirrored.set(&record.to_bytes());
        }
        if log_commands() {
            self.log_command(unit, addr, opcode, data, out, status, true, true);
        }
    }

    /// Reports overflow drops from the SHM mirror event ring via dedicated telemetry `State`.
    pub fn record_mirror_overflow(&self, delta: u64, total: u64) {
        if delta > 0 && overflow_log_allowed() {
            self.ctx.log(format!("mirror ring overflowed: dropped {delta} events (total {total})"));
        }
        self.mirror_dropped.set(&total.to_le_bytes());
    }

    /// Dispatches through the full mux chain (handlers, holders, reply, emulate/frame) to
    /// prebuild a mirrored response without recording a live command in logs.
    #[allow(clippy::too_many_arguments)]
    pub fn dispatch_mirror_build(
        &self,
        unit: u32,
        addr: u32,
        opcode: u32,
        data: &[u8],
        out: &mut [u8],
        status: u32,
        reply: bool,
    ) -> Answer {
        let mut raw = raw_command(unit, addr, opcode, data, out, status, reply);
        raw.prebuild = 1;
        run(&self.commands, NOBODY, &mut raw);
        let mut answer = Answer {
            answered: raw.handled != 0,
            status: raw.status,
            reply: raw.reply != 0,
            len: raw.out_len.min(out.len()),
        };
        if !answer.answered && self.ctx.wait_for_changes(TIMEOUT) {
            raw = raw_command(unit, addr, opcode, data, out, status, reply);
            raw.prebuild = 1;
            run(&self.commands, NOBODY, &mut raw);
            answer = Answer {
                answered: raw.handled != 0,
                status: raw.status,
                reply: raw.reply != 0,
                len: raw.out_len.min(out.len()),
            };
        }
        answer
    }

    /// The same, for the board at `addr` on the line, as the protocol says.
    #[allow(clippy::too_many_arguments)]
    pub fn dispatch_at(
        &self,
        unit: u32,
        addr: u32,
        opcode: u32,
        data: &[u8],
        out: &mut [u8],
        status: u32,
        reply: bool,
    ) -> Answer {
        let start = Instant::now();
        let mut answer = self.ask(unit, addr, opcode, data, out, status, reply);
        // Whoever is going to answer it may just be starting.
        if !answer.answered && self.ctx.wait_for_changes(TIMEOUT.saturating_sub(start.elapsed())) {
            answer = self.ask(unit, addr, opcode, data, out, status, reply);
        }
        // Games give up on devices that keep them waiting.
        let took = start.elapsed();
        let waits = self.wait.filter(|w| (w.addr, w.opcode) == (addr, opcode));
        if took > SLOW + waits.map_or(Duration::ZERO, |w| w.within) {
            let name = self.command_label(addr, opcode);
            self.ctx.log(format!("{name}[{unit}] took {} ms", took.as_millis()));
        }
        if log_commands() {
            self.log_command(
                unit,
                addr,
                opcode,
                data,
                &out[..answer.len],
                answer.status,
                answer.answered,
                false,
            );
        }
        answer
    }

    /// The game has opened or closed the device.
    pub fn opened(&self, unit: u32, open: bool) {
        let opcode = if open { OP_OPEN } else { OP_CLOSE };
        self.ask(unit, 0, opcode, &[], &mut [], 0, false);
    }

    #[allow(clippy::too_many_arguments)]
    fn ask(
        &self,
        unit: u32,
        addr: u32,
        opcode: u32,
        data: &[u8],
        out: &mut [u8],
        status: u32,
        reply: bool,
    ) -> Answer {
        let mut raw = raw_command(unit, addr, opcode, data, out, status, reply);
        run(&self.commands, NOBODY, &mut raw);
        Answer {
            answered: raw.handled != 0,
            status: raw.status,
            reply: raw.reply != 0,
            len: raw.out_len.min(out.len()),
        }
    }
}

pub(crate) fn raw_command(
    unit: u32,
    addr: u32,
    opcode: u32,
    data: &[u8],
    out: &mut [u8],
    status: u32,
    reply: bool,
) -> CCommand {
    CCommand {
        struct_size: size_of::<CCommand>() as u32,
        opcode,
        unit,
        addr,
        status,
        reply: reply as u32,
        handled: 0,
        holder: NOBODY,
        default_status: status,
        default_reply: reply as u32,
        keep: 0,
        prebuild: 0,
        data: data.as_ptr(),
        len: data.len(),
        out: out.as_mut_ptr(),
        out_cap: out.len(),
        out_len: 0,
    }
}

pub(crate) fn log_commands() -> bool {
    static LOG: OnceLock<bool> = OnceLock::new();
    *LOG.get_or_init(|| std::env::var("SRS_LOG_COMMANDS").is_ok_and(|v| v != "0"))
}

fn overflow_log_allowed() -> bool {
    use std::sync::atomic::{AtomicU64, Ordering};
    static EPOCH: OnceLock<Instant> = OnceLock::new();
    static LAST_MS: AtomicU64 = AtomicU64::new(0);
    let now = EPOCH.get_or_init(Instant::now).elapsed().as_millis() as u64 + 1;
    let prev = LAST_MS.load(Ordering::Relaxed);
    if prev != 0 && now.saturating_sub(prev) < 5_000 {
        return false;
    }
    LAST_MS.compare_exchange(prev, now, Ordering::Relaxed, Ordering::Relaxed).is_ok()
}
