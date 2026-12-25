use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock, Weak};
use std::time::Duration;

use windows_sys::core::HRESULT;
use windows_sys::Win32::Foundation::{E_FAIL, S_FALSE, S_OK};

use crate::interface::{Hook, HookBuf, HookCall, HookFlow, HookFn, Interface, State, StateMirror};
use crate::mirror::{
    MirrorEvent, MirrorKind, MirrorQuery, MirrorSpec, ShmMirrorSpec, MAX_MIRROR_SLOTS,
};
use crate::plugin::Plugin;

/// What the hook of a device is run with, and what its handler answers: the messages of the game
/// side, as they come over the pipe. The first byte says what it is.
///
/// | request | answer |
/// |---|---|
/// | [`OPEN`] | `HRESULT` (4 bytes LE) |
/// | [`CLOSE`] | one byte, 0 |
/// | [`WRITE`], [`WRITE_BEHIND`], then the bytes | `HRESULT` |
/// | [`READ`], then how many bytes at most (`u32` LE) | `HRESULT`, then the bytes |
/// | [`IOCTL`], then code and room for the answer (`u32` LE each), then the input | `HRESULT`, then the output; `S_FALSE` for the usual handling |
/// | [`MIRROR_EVENT`], see [`mirror_event`] | none |
/// | [`MIRROR_OVERFLOW`], then how many more were dropped and how many in all (`u64` LE each) | none |
///
/// A handler that does not answer counts as one that has nothing to say: the game gets `S_OK`
/// and no bytes, and the usual handling for an IOCTL.
pub mod wire {
    pub const OPEN: u8 = 11;
    pub const CLOSE: u8 = 12;
    pub const WRITE: u8 = 13;
    pub const READ: u8 = 14;
    pub const IOCTL: u8 = 15;
    pub const WRITE_BEHIND: u8 = 16;
    /// What the game side answered from a mirror by itself, told afterwards on the thread of the
    /// plugin: the kind of the mirror, whether it was a write behind (1) and the slot (a byte
    /// each), the code (`u32` LE), the name of the mirror, the request and its answer (each after
    /// its length, a byte for the name and `u16` LE for the others).
    pub const MIRROR_EVENT: u8 = 17;
    pub const MIRROR_OVERFLOW: u8 = 18;

    use super::{MirrorEvent, MirrorKind};

    pub fn mirror_event(event: &MirrorEvent<'_>) -> Vec<u8> {
        let name = &event.slot_name.as_bytes()[..event.slot_name.len().min(255)];
        let req = &event.req[..event.req.len().min(u16::MAX as usize)];
        let reply = &event.reply[..event.reply.len().min(u16::MAX as usize)];
        let mut out = vec![MIRROR_EVENT, event.kind as u8, event.write_behind as u8];
        out.push(event.slot_idx as u8);
        out.extend_from_slice(&event.code.to_le_bytes());
        out.push(name.len() as u8);
        out.extend_from_slice(name);
        for part in [req, reply] {
            out.extend_from_slice(&(part.len() as u16).to_le_bytes());
            out.extend_from_slice(part);
        }
        out
    }

    /// The event in a [`MIRROR_EVENT`] message.
    pub fn parse_mirror_event(message: &[u8]) -> Option<MirrorEvent<'_>> {
        let (head, rest) = message.split_at_checked(9)?;
        let (name, rest) = rest.split_at_checked(head[8] as usize)?;
        fn part(rest: &[u8]) -> Option<(&[u8], &[u8])> {
            let (len, rest) = rest.split_at_checked(2)?;
            rest.split_at_checked(u16::from_le_bytes([len[0], len[1]]) as usize)
        }
        let (req, rest) = part(rest)?;
        let (reply, _) = part(rest)?;
        Some(MirrorEvent {
            kind: MirrorKind::from_u8(head[1]).unwrap_or(MirrorKind::None),
            write_behind: head[2] != 0,
            slot_idx: head[3] as usize,
            code: u32::from_le_bytes([head[4], head[5], head[6], head[7]]),
            slot_name: std::str::from_utf8(name).ok()?,
            req,
            reply,
        })
    }
}

/// Raw Win32 I/O handler for a claimed OS transport.
pub trait RawDevice: Send + Sync {
    fn on_open(&self) -> HRESULT {
        S_OK
    }
    fn on_close(&self) {}
    fn on_write(&self, _data: &[u8]) -> HRESULT {
        S_OK
    }
    /// Handles an asynchronous write-behind packet sent over IPC in FIFO order.
    fn on_write_behind(&self, data: &[u8]) -> HRESULT {
        self.on_write(data)
    }
    /// Must not block: return 0 when there is nothing to read.
    fn on_read(&self, _out: &mut [u8]) -> Result<usize, HRESULT> {
        Ok(0)
    }
    /// `Err(S_FALSE)` falls back to the usual handling.
    fn on_ioctl(&self, _code: u32, _data: &[u8], _out: &mut [u8]) -> Result<usize, HRESULT> {
        Err(S_FALSE)
    }
    /// Fast-path lookup against core-mirrored response states in shared memory.
    /// Returns `Some(n)` when a fresh, consistent answer with `write_gen >= min_write_gen`
    /// and age `<= max_age` was formatted into `out`; `None` falls back to IPC.
    fn read_mirror(
        &self,
        _query: MirrorQuery<'_>,
        _out: &mut [u8],
        _min_write_gen: u64,
        _max_age: Duration,
    ) -> Option<usize> {
        None
    }
    /// Returns the active [`MirrorKind::SerialStream`] period in microseconds, if any.
    fn serial_stream_period_us(&self, _max_age: Duration) -> Option<u32> {
        None
    }
    /// Checks if `data` matches an active [`MirrorKind::WriteBehind`] slot, records the event +
    /// formats any fixed acknowledgement into `out`, and enqueues the write asynchronously in order.
    fn write_behind(&self, _data: &[u8], _out: &mut [u8], _max_age: Duration) -> Option<usize> {
        None
    }
    /// Delivers a locally-answered mirror read or write-behind event drained from SHM, on the
    /// claiming plugin's own thread (see [`Plugin`]), as state updates are.
    fn on_mirror_event(&self, _event: &MirrorEvent<'_>) {}
    /// Reports ring-buffer overflow drops (`delta` new drops, `total` cumulative for this device),
    /// on the claiming plugin's own thread.
    fn on_mirror_overflow(&self, _delta: u64, _total: u64) {}
}

/// A handler for the hook of a device that hands its messages to `raw`, see [`wire`].
pub fn serve(raw: Arc<dyn RawDevice>) -> HookFn {
    let le = |bytes: &[u8], at: usize| -> Option<u32> {
        Some(u32::from_le_bytes(bytes.get(at..at + 4)?.try_into().ok()?))
    };
    Arc::new(move |buf: &mut HookBuf<'_>| {
        let message = buf.as_slice().to_vec();
        let Some((&what, data)) = message.split_first() else {
            return HookFlow::Stop;
        };
        let answered = |result: Result<usize, HRESULT>, out: &mut Vec<u8>| match result {
            Ok(n) => {
                out.truncate(4 + n.min(out.len() - 4));
                out[..4].copy_from_slice(&S_OK.to_le_bytes());
            }
            Err(hr) => *out = hr.to_le_bytes().to_vec(),
        };
        match what {
            wire::OPEN => buf.set(&raw.on_open().to_le_bytes()),
            wire::CLOSE => {
                raw.on_close();
                buf.set(&[0]);
            }
            wire::WRITE => buf.set(&raw.on_write(data).to_le_bytes()),
            wire::WRITE_BEHIND => buf.set(&raw.on_write_behind(data).to_le_bytes()),
            wire::READ => {
                let Some(max) = le(data, 0) else {
                    return HookFlow::Stop;
                };
                let mut out = vec![0u8; 4 + max as usize];
                let result = raw.on_read(&mut out[4..]);
                answered(result, &mut out);
                buf.set(&out);
            }
            wire::IOCTL => {
                let (Some(code), Some(cap)) = (le(data, 0), le(data, 4)) else {
                    return HookFlow::Stop;
                };
                let mut out = vec![0u8; 4 + cap as usize];
                let result = raw.on_ioctl(code, &data[8..], &mut out[4..]);
                answered(result, &mut out);
                buf.set(&out);
            }
            wire::MIRROR_EVENT => {
                if let Some(event) = wire::parse_mirror_event(&message) {
                    raw.on_mirror_event(&event);
                }
            }
            wire::MIRROR_OVERFLOW => {
                let count = |at: usize| -> Option<u64> {
                    Some(u64::from_le_bytes(data.get(at..at + 8)?.try_into().ok()?))
                };
                if let (Some(delta), Some(total)) = (count(0), count(8)) {
                    raw.on_mirror_overflow(delta, total);
                }
            }
            _ => buf.set(&E_FAIL.to_le_bytes()),
        }
        HookFlow::Stop
    })
}

/// Speaks with whoever has a device as the game does, without a game: for tests. See [`wire`].
pub struct Game(HookCall);

impl Game {
    fn ask(&self, message: &[u8]) -> Option<Vec<u8>> {
        let mut answer = message.to_vec();
        let mut buf = HookBuf::dynamic(&mut answer);
        self.0.run(&mut buf);
        buf.is_modified().then_some(answer)
    }

    fn result(answer: Option<&[u8]>, otherwise: HRESULT) -> HRESULT {
        let head = answer.and_then(|answer| answer.get(..4));
        head.map_or(otherwise, |head| HRESULT::from_le_bytes(head.try_into().unwrap()))
    }

    /// What the answer to a read or an IOCTL puts into `out`.
    fn taken(
        answer: Option<Vec<u8>>,
        otherwise: HRESULT,
        out: &mut [u8],
    ) -> Result<usize, HRESULT> {
        match Self::result(answer.as_deref(), otherwise) {
            S_OK => {
                let data = answer.as_deref().map_or(&[][..], |answer| &answer[4..]);
                let n = data.len().min(out.len());
                out[..n].copy_from_slice(&data[..n]);
                Ok(n)
            }
            hr => Err(hr),
        }
    }

    pub fn on_open(&self) -> HRESULT {
        Self::result(self.ask(&[wire::OPEN]).as_deref(), S_OK)
    }

    pub fn on_close(&self) {
        self.ask(&[wire::CLOSE]);
    }

    pub fn on_write(&self, data: &[u8]) -> HRESULT {
        Self::result(self.ask(&[&[wire::WRITE][..], data].concat()).as_deref(), S_OK)
    }

    pub fn on_write_behind(&self, data: &[u8]) -> HRESULT {
        Self::result(self.ask(&[&[wire::WRITE_BEHIND][..], data].concat()).as_deref(), S_OK)
    }

    pub fn on_read(&self, out: &mut [u8]) -> Result<usize, HRESULT> {
        let message = [&[wire::READ][..], &(out.len() as u32).to_le_bytes()].concat();
        Self::taken(self.ask(&message), S_OK, out)
    }

    pub fn on_ioctl(&self, code: u32, data: &[u8], out: &mut [u8]) -> Result<usize, HRESULT> {
        let room = (out.len() as u32).to_le_bytes();
        let message = [&[wire::IOCTL][..], &code.to_le_bytes(), &room, data].concat();
        Self::taken(self.ask(&message), S_FALSE, out)
    }
}

/// Raw OS transport that exposes a device to the game process.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Transport {
    /// Bus-only device (no Win32 hook in the game process).
    Virtual,
    /// Virtual COM port (`COM<port>`).
    Serial { port: u32, baud_rate: u32 },
    /// Virtual HID device registered via SetupAPI under `HID_GUID`.
    Hid { path: String, report_len: u32, period_us: u32 },
    /// Virtual Win32 IOCTL driver path (e.g. `\??\FddDriver`, `\\.\sghwmonitor`).
    Ioctl { path: String },
}

/// Receives live keyed-mirror slot updates and claim state for a bus [`Device`].
pub trait MirrorSink: Send + Sync {
    /// Updates whether the device currently has a live claiming plugin.
    fn set_active(&self, active: bool);
    /// Writes a consistent mirrored slot `(spec, data)`, or clears/deactivates the slot when `None`.
    fn set_slot(&self, slot: usize, spec: Option<&ShmMirrorSpec>, data: Option<&[u8]>);
    /// Whether the answer in `slot` is being rebuilt, see [`State::is_pending`]. Readers of a
    /// pending slot may wait a moment for the new answer. Clearing a slot ends this, too.
    fn set_pending(&self, _slot: usize, _pending: bool) {}
}

/// A mirror read or write-behind that a game process answered by itself, see [`MirrorEvent`].
pub(crate) struct RecordedEvent {
    pub slot_idx: usize,
    pub kind: MirrorKind,
    pub code: u32,
    pub write_behind: bool,
    pub req: Vec<u8>,
    pub reply: Vec<u8>,
}

struct SlotBinding {
    device: Weak<Device>,
    entry_id: u64,
}

impl StateMirror for SlotBinding {
    fn on_value(&self, rev: u64, value: Option<&[u8]>, changed: bool) {
        if let Some(device) = self.device.upgrade() {
            device.on_mirror_value(self.entry_id, rev, value, changed);
        }
    }

    fn on_pending(&self) {
        if let Some(device) = self.device.upgrade() {
            device.on_mirror_pending(self.entry_id);
        }
    }
}

struct MirrorEntry {
    id: u64,
    owner: Arc<Plugin>,
    name: String,
    slot_idx: usize,
    spec: ShmMirrorSpec,
    _state: Arc<State>,
    last_state_rev: u64,
    valid: bool,
    latest: Vec<u8>,
    _binding: Arc<SlotBinding>,
}

impl MirrorEntry {
    /// Publishes the answer to `sink` with whether it is being rebuilt right now, which is how a
    /// slot is published every time: a slot (re)published while a rebuild is under way would
    /// otherwise not be marked until the next change, and one that a game's write had cleared would
    /// lose its mark. The caller holds the `mirrors` lock, under which pending changes are told, too.
    fn publish(&self, sink: &dyn MirrorSink) {
        sink.set_slot(self.slot_idx, Some(&self.spec), Some(&self.latest));
        sink.set_pending(self.slot_idx, self._state.is_pending());
    }
}

#[derive(Default)]
struct MirrorState {
    next_id: u64,
    rev: u64,
    last_winner: Option<usize>,
    entries: Vec<MirrorEntry>,
    sinks: Vec<Weak<dyn MirrorSink>>,
}

impl MirrorState {
    /// Brings `sink` up to date, the one way every sink is: all slots cleared, whether the device
    /// is claimed, and the answers of `winner` (`Plugin` address), see [`MirrorEntry::publish`].
    fn sync_sink(&self, sink: &dyn MirrorSink, active: bool, winner: Option<usize>) {
        for slot in 0..MAX_MIRROR_SLOTS {
            sink.set_slot(slot, None, None);
        }
        sink.set_active(active);
        let Some(winner) = winner.filter(|_| active) else {
            return;
        };
        for e in &self.entries {
            if Arc::as_ptr(&e.owner) as usize == winner && e.valid {
                e.publish(sink);
            }
        }
    }

    fn sync_all_sinks(&mut self, active: bool, winner: Option<&Arc<Plugin>>) {
        let winner_ptr = winner.map(|p| Arc::as_ptr(p) as usize);
        self.last_winner = winner_ptr;
        let mut sinks = std::mem::take(&mut self.sinks);
        sinks.retain(|weak| {
            let Some(sink) = weak.upgrade() else {
                return false;
            };
            self.sync_sink(&*sink, active, winner_ptr);
            true
        });
        self.sinks = sinks;
    }

    fn notify_pending(&mut self, slot_idx: usize, pending: bool) {
        self.sinks.retain(|weak| {
            let Some(sink) = weak.upgrade() else {
                return false;
            };
            sink.set_pending(slot_idx, pending);
            true
        });
    }

    /// Publishes `entry` to every sink, see [`MirrorEntry::publish`].
    fn notify_entry(&mut self, active: bool, pos: usize) {
        let entry = &self.entries[pos];
        self.sinks.retain(|weak| {
            let Some(sink) = weak.upgrade() else {
                return false;
            };
            sink.set_active(active);
            entry.publish(&*sink);
            true
        });
    }

    fn notify_slot(
        &mut self,
        active: bool,
        slot_idx: usize,
        spec: Option<&ShmMirrorSpec>,
        data: Option<&[u8]>,
    ) {
        self.sinks.retain(|weak| {
            let Some(sink) = weak.upgrade() else {
                return false;
            };
            sink.set_active(active);
            sink.set_slot(slot_idx, spec, data);
            true
        });
    }
}

/// A raw OS channel on the bus: a hook that only one plugin can have, see [`wire`], and how the
/// game reaches what is behind it.
///
/// Only claimed channels are announced to the hook DLL; unclaimed channels pass straight through
/// to real Windows hardware. What the bytes mean is up to plugins.
pub struct Device {
    /// Logical ID, e.g. `nfc`, `io4`, `led_1p`: the name of its hook in its service.
    pub id: String,
    /// How the game reaches it, which may change until a game is told.
    transport: RwLock<Transport>,
    /// Who answers for it: the plugin that the hook goes to.
    hook: Arc<Hook>,
    /// The service that it is a member of.
    home: Weak<Interface>,
    // Lock order invariant: always lock `mirrors` BEFORE the handlers of `hook` and BEFORE any
    // `MirrorSink`.
    mirrors: RwLock<MirrorState>,
    overflow_total: AtomicU64,
}

impl Device {
    pub(crate) fn new(
        id: String,
        transport: Transport,
        hook: Arc<Hook>,
        home: &Arc<Interface>,
    ) -> Arc<Self> {
        let device = Arc::new(Self {
            id,
            hook: hook.clone(),
            home: Arc::downgrade(home),
            transport: RwLock::new(transport),
            mirrors: RwLock::default(),
            overflow_total: AtomicU64::new(0),
        });
        // The answers of whoever had it before are no longer for the game.
        let ours = Arc::downgrade(&device);
        hook.on_changed(move || {
            if let Some(device) = ours.upgrade() {
                device.sync_mirrors();
            }
        });
        device
    }

    pub fn transport(&self) -> Transport {
        self.transport.read().unwrap().clone()
    }

    pub(crate) fn set_transport(&self, transport: Transport) {
        *self.transport.write().unwrap() = transport;
    }

    /// Whoever attaches to it has claimed the device.
    pub fn hook(&self) -> &Arc<Hook> {
        &self.hook
    }

    pub(crate) fn is_in(&self, service: &Arc<Interface>) -> bool {
        std::ptr::eq(self.home.as_ptr(), Arc::as_ptr(service))
    }

    /// Claims the device for `raw`, see [`serve`]. The highest-priority claimant wins.
    pub fn claim(&self, plugin: &Arc<Plugin>, raw: Arc<dyn RawDevice>) {
        self.hook.attach(plugin, serve(raw));
    }

    /// Gives the device back to whoever else wants it.
    pub fn release(&self, plugin: &Arc<Plugin>) {
        self.hook.detach(plugin);
    }

    fn winner_plugin(&self) -> Option<Arc<Plugin>> {
        self.hook.winner().map(|(plugin, _)| plugin)
    }

    fn is_winner(&self, plugin: &Arc<Plugin>) -> bool {
        self.winner_plugin().is_some_and(|w| Arc::ptr_eq(&w, plugin))
    }

    fn sync_mirrors(&self) {
        let mut state = self.mirrors.write().unwrap();
        let winner = self.winner_plugin();
        let active = winner.is_some();
        state.rev = state.rev.wrapping_add(1);
        state.sync_all_sinks(active, winner.as_ref());
    }

    fn remove_mirrors_of(&self, plugin: &Arc<Plugin>) {
        let mut state = self.mirrors.write().unwrap();
        let had = state.entries.iter().any(|e| Arc::ptr_eq(&e.owner, plugin));
        if had {
            state.entries.retain(|e| !Arc::ptr_eq(&e.owner, plugin));
        }
        let winner = self.winner_plugin();
        let winner_ptr = winner.as_ref().map(|p| Arc::as_ptr(p) as usize);
        let was_winner = state.last_winner == Some(Arc::as_ptr(plugin) as usize);
        if had || was_winner || winner_ptr != state.last_winner {
            state.rev = state.rev.wrapping_add(1);
            state.sync_all_sinks(winner.is_some(), winner.as_ref());
        }
    }

    /// Binds or clears a keyed mirror slot on this device backed by `state`.
    /// Only the active winning claimant's mirrors are published to sinks.
    pub fn set_mirror(
        self: &Arc<Self>,
        plugin: &Arc<Plugin>,
        name: &str,
        spec: &MirrorSpec,
        state_opt: Option<&Arc<State>>,
    ) -> Result<(), String> {
        let Some(target_state) = state_opt else {
            let mut m = self.mirrors.write().unwrap();
            let Some(pos) =
                m.entries.iter().position(|e| Arc::ptr_eq(&e.owner, plugin) && e.name == name)
            else {
                return Ok(());
            };
            let removed = m.entries.remove(pos);
            m.rev = m.rev.wrapping_add(1);
            if self.is_winner(plugin) {
                m.notify_slot(true, removed.slot_idx, None, None);
            }
            return Ok(());
        };

        if target_state.transform().is_some_and(|t| *t != crate::interface::RefTransform::Identity)
        {
            return Err("cannot mirror a state with a non-identity ref transform".into());
        }
        let shm_spec = ShmMirrorSpec::compile(spec)?;
        let root_state = target_state.root();

        // The entry is there before the state is attached: a change in between finds it, and the
        // value read when attaching counts only if nothing newer has arrived since.
        let (entry_id, binding, first_for_plugin, added) = {
            let mut m = self.mirrors.write().unwrap();
            m.next_id = m.next_id.wrapping_add(1).max(1);
            let entry_id = m.next_id;
            let binding = Arc::new(SlotBinding { device: Arc::downgrade(self), entry_id });
            let first_for_plugin = !m.entries.iter().any(|e| Arc::ptr_eq(&e.owner, plugin));
            let existing =
                m.entries.iter_mut().find(|e| Arc::ptr_eq(&e.owner, plugin) && e.name == name);
            let added = match existing {
                Some(entry) => {
                    if !Arc::ptr_eq(&entry._state, &root_state) {
                        // Revisions of another state say nothing about this one.
                        entry.last_state_rev = 0;
                        entry.latest.clear();
                        entry.valid = false;
                    }
                    entry.id = entry_id;
                    entry.spec = shm_spec;
                    entry._state = root_state.clone();
                    entry._binding = binding.clone();
                    false
                }
                None => {
                    let mut used = [false; MAX_MIRROR_SLOTS];
                    for e in &m.entries {
                        if Arc::ptr_eq(&e.owner, plugin) && e.slot_idx < MAX_MIRROR_SLOTS {
                            used[e.slot_idx] = true;
                        }
                    }
                    let Some(slot_idx) = used.iter().position(|&u| !u) else {
                        return Err(format!(
                            "exceeded {MAX_MIRROR_SLOTS} mirror slots on '{}'",
                            self.id
                        ));
                    };
                    m.entries.push(MirrorEntry {
                        id: entry_id,
                        owner: plugin.clone(),
                        name: name.to_string(),
                        slot_idx,
                        spec: shm_spec,
                        _state: root_state.clone(),
                        last_state_rev: 0,
                        valid: false,
                        latest: Vec::new(),
                        _binding: binding.clone(),
                    });
                    true
                }
            };
            m.rev = m.rev.wrapping_add(1);
            (entry_id, binding, first_for_plugin, added)
        };
        if first_for_plugin {
            let (dev, owner) = (self.clone(), plugin.clone());
            plugin.own(move || dev.remove_mirrors_of(&owner));
        }
        let attached = root_state.attach_mirror(Arc::downgrade(&binding) as Weak<dyn StateMirror>);
        #[cfg(test)]
        tests::after_attach();

        let mut m = self.mirrors.write().unwrap();
        // Not there any more if the mirror was released or bound again meanwhile.
        let Some(pos) = m.entries.iter().position(|e| e.id == entry_id) else {
            return Ok(());
        };
        let Some((init_rev, init_val)) = attached else {
            if added {
                m.entries.remove(pos);
            }
            return Err("cannot attach mirror to target state".into());
        };
        let entry = &mut m.entries[pos];
        if init_rev >= entry.last_state_rev {
            entry.last_state_rev = init_rev;
            entry.latest.clear();
            entry.valid = init_val.is_some();
            if let Some(bytes) = init_val.as_deref() {
                entry.latest.extend_from_slice(bytes);
            }
        }
        let (slot_idx, valid) = (entry.slot_idx, entry.valid);
        m.rev = m.rev.wrapping_add(1);
        let winner = self.winner_plugin();
        let active = winner.is_some();
        if winner.is_some_and(|w| Arc::ptr_eq(&w, plugin)) {
            match valid {
                true => m.notify_entry(active, pos),
                false => m.notify_slot(active, slot_idx, None, None),
            }
        }
        drop(m);
        Ok(())
    }

    fn on_mirror_value(&self, entry_id: u64, rev: u64, value: Option<&[u8]>, changed: bool) {
        let mut m = self.mirrors.write().unwrap();
        let Some(pos) = m.entries.iter().position(|e| e.id == entry_id) else {
            return;
        };
        let entry = &mut m.entries[pos];
        if rev <= entry.last_state_rev {
            return;
        }
        entry.last_state_rev = rev;
        let was_valid = entry.valid;
        let bytes_changed = match value {
            Some(bytes) => {
                let diff = !was_valid || entry.latest.as_slice() != bytes;
                if diff {
                    entry.latest.clear();
                    entry.latest.extend_from_slice(bytes);
                    entry.valid = true;
                }
                diff
            }
            None => {
                entry.latest.clear();
                entry.valid = false;
                was_valid
            }
        };
        let owner_ptr = Arc::as_ptr(&entry.owner) as usize;
        let slot_idx = entry.slot_idx;
        let spec = entry.spec;
        let valid = entry.valid;
        m.rev = m.rev.wrapping_add(1);

        if !changed && !bytes_changed {
            return;
        }
        let winner = self.winner_plugin();
        let active = winner.is_some();
        if winner.is_some_and(|w| Arc::as_ptr(&w) as usize == owner_ptr) {
            if valid {
                let ptr_len = m.entries[pos].latest.len();
                let mut tmp = [0u8; crate::mirror::MIRROR_MAX_LEN];
                let n = ptr_len.min(tmp.len());
                tmp[..n].copy_from_slice(&m.entries[pos].latest[..n]);
                m.notify_slot(active, slot_idx, Some(&spec), Some(&tmp[..n]));
            } else {
                m.notify_slot(active, slot_idx, None, None);
            }
        }
    }

    /// Tells the sinks whether the answer of `entry_id` is pending. The state is read under the
    /// lock, so that whoever tells them last tells them how it is now.
    fn on_mirror_pending(&self, entry_id: u64) {
        let mut m = self.mirrors.write().unwrap();
        let Some(entry) = m.entries.iter().find(|e| e.id == entry_id) else {
            return;
        };
        let (owner, slot_idx) = (Arc::as_ptr(&entry.owner) as usize, entry.slot_idx);
        let pending = entry.valid && entry._state.is_pending();
        if self.winner_plugin().is_some_and(|w| Arc::as_ptr(&w) as usize == owner) {
            m.notify_pending(slot_idx, pending);
        }
    }

    /// Registers a mirror sink and synchronizes it with the current claim/mirror state.
    pub fn attach_mirror_sink(&self, sink: Weak<dyn MirrorSink>) {
        let mut m = self.mirrors.write().unwrap();
        if let Some(live) = sink.upgrade() {
            let winner = self.winner_plugin();
            let winner_ptr = winner.as_ref().map(|w| Arc::as_ptr(w) as usize);
            m.sync_sink(&*live, winner.is_some(), winner_ptr);
        }
        m.sinks.retain(|s| s.strong_count() > 0);
        m.sinks.push(sink);
    }

    /// Brings `sink` up to date as [`Self::attach_mirror_sink`] does, after `prepare` has run under
    /// the same lock, for the sink to change what it takes (a device opened, a write finished).
    pub(crate) fn sync_sink(&self, sink: &dyn MirrorSink, prepare: impl FnOnce()) {
        let m = self.mirrors.read().unwrap();
        prepare();
        let winner = self.winner_plugin();
        let winner_ptr = winner.as_ref().map(|w| Arc::as_ptr(w) as usize);
        m.sync_sink(sink, winner.is_some(), winner_ptr);
    }

    #[cfg(test)]
    pub(crate) fn mirror_value(&self, name: &str) -> Option<Vec<u8>> {
        let m = self.mirrors.read().unwrap();
        let winner = self.winner_plugin()?;
        m.entries
            .iter()
            .find(|e| Arc::ptr_eq(&e.owner, &winner) && e.name == name && e.valid)
            .map(|e| e.latest.clone())
    }

    /// Hands what a game process answered from the mirrors by itself (`events`, drained from its
    /// ring) and how many such records the ring had to drop (`dropped`) to the claiming plugin, on
    /// that plugin's own thread, as state updates are: the caller is a thread of the core that
    /// keeps the mirrors of every device alive, and a plugin that blocks must not hold it up.
    pub(crate) fn post_mirror_events(&self, events: Vec<RecordedEvent>, dropped: u64) {
        if events.is_empty() && dropped == 0 {
            return;
        }
        let total =
            self.overflow_total.fetch_add(dropped, Ordering::Relaxed).saturating_add(dropped);
        let m = self.mirrors.read().unwrap();
        let Some((plugin, handler)) = self.hook.winner() else {
            return;
        };
        let mut names: [String; MAX_MIRROR_SLOTS] = Default::default();
        for e in m.entries.iter().filter(|e| Arc::ptr_eq(&e.owner, &plugin)) {
            if events.iter().any(|ev| ev.slot_idx == e.slot_idx) {
                names[e.slot_idx].clone_from(&e.name);
            }
        }
        drop(m);
        plugin.post(move || {
            let tell = |mut message: Vec<u8>| _ = handler(&mut HookBuf::dynamic(&mut message));
            for ev in &events {
                let slot_name = names.get(ev.slot_idx).map_or("", String::as_str);
                tell(wire::mirror_event(&MirrorEvent {
                    slot_idx: ev.slot_idx,
                    slot_name,
                    kind: ev.kind,
                    code: ev.code,
                    write_behind: ev.write_behind,
                    req: &ev.req,
                    reply: &ev.reply,
                }));
            }
            if dropped > 0 {
                let mut message = vec![wire::MIRROR_OVERFLOW];
                message.extend_from_slice(&dropped.to_le_bytes());
                message.extend_from_slice(&total.to_le_bytes());
                tell(message);
            }
        });
    }

    /// Whoever has the device now, to speak with as the game does: for tests.
    pub fn raw(&self) -> Option<Game> {
        self.hook.first().map(Game)
    }

    /// True when at least one live plugin has claimed this raw transport.
    pub fn is_active(&self) -> bool {
        self.winner_plugin().is_some()
    }

    /// Live plugins claiming this channel, effective one first.
    pub fn claimants(&self) -> Vec<Arc<Plugin>> {
        self.hook.owners().into_iter().filter(|p| p.alive()).collect()
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use super::*;
    use crate::{Bus, Member, MergeMode};

    thread_local! {
        static BETWEEN: RefCell<Option<Box<dyn FnOnce()>>> = RefCell::new(None);
    }

    /// Runs what a test put there, in [`Device::set_mirror`] between attaching the mirror to its
    /// state and taking the value read then.
    pub(super) fn after_attach() {
        if let Some(f) = BETWEEN.with(|b| b.borrow_mut().take()) {
            f();
        }
    }

    struct Quiet;
    impl RawDevice for Quiet {}

    #[test]
    fn a_change_while_a_mirror_is_bound_is_not_lost() {
        let bus = Bus::default();
        let device = bus.test_device("dev");
        let plugin = bus.add_plugin("frame", "frame").unwrap();
        let svc = bus.provide_service(&plugin, "frame").unwrap();
        svc.add("answer", Member::State(Arc::new(State::new(MergeMode::Highest))));
        let (answer, conn) = bus.connect_state(&plugin, &svc, "answer", "").unwrap();
        answer.set_with(&conn, b"old");
        let claimed = device.clone();
        claimed.claim(&plugin, Arc::new(Quiet));

        // Changed right after the mirror was attached, before the value read then is taken: that
        // value is older than the change and must not replace it.
        let (state, writer) = (answer.clone(), conn.clone());
        BETWEEN.with(|b| {
            *b.borrow_mut() = Some(Box::new(move || _ = state.set_with(&writer, b"new")));
        });
        let spec = MirrorSpec::hid_read();
        claimed.set_mirror(&plugin, "a", &spec, Some(&answer)).unwrap();
        assert_eq!(device.mirror_value("a").as_deref(), Some(&b"new"[..]));

        // The same when it is bound again, to another state.
        svc.add("other", Member::State(Arc::new(State::new(MergeMode::Highest))));
        let (other, other_conn) = bus.connect_state(&plugin, &svc, "other", "").unwrap();
        other.set_with(&other_conn, b"other");
        let (state, writer) = (other.clone(), other_conn.clone());
        BETWEEN.with(|b| {
            *b.borrow_mut() = Some(Box::new(move || _ = state.set_with(&writer, b"newer")));
        });
        claimed.set_mirror(&plugin, "a", &spec, Some(&other)).unwrap();
        assert_eq!(device.mirror_value("a").as_deref(), Some(&b"newer"[..]));
        bus.remove_plugin(&plugin);
    }
}
