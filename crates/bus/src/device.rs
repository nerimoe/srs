use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock, Weak};
use std::time::Duration;

use windows_sys::core::HRESULT;
use windows_sys::Win32::Foundation::{S_FALSE, S_OK};

use crate::interface::{ChangeWatch, State, StateMirror};
use crate::mirror::{
    MirrorEvent, MirrorKind, MirrorQuery, MirrorSpec, ShmMirrorSpec, MAX_MIRROR_SLOTS,
};
use crate::plugin::{Entered, Plugin};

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

/// The plugin behind a device, which does not stop while this exists.
pub struct Claimed {
    raw: Arc<dyn RawDevice>,
    _entered: Entered,
}

impl Claimed {
    /// Tells one claim from another.
    pub fn same_as(&self, other: &Arc<dyn RawDevice>) -> bool {
        Arc::ptr_eq(&self.raw, other)
    }

    pub fn handler(&self) -> Arc<dyn RawDevice> {
        self.raw.clone()
    }
}

impl std::ops::Deref for Claimed {
    type Target = dyn RawDevice;
    fn deref(&self) -> &Self::Target {
        &*self.raw
    }
}

/// Raw OS transport that exposes a device to the game process.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Transport {
    /// Bus-only device (no Win32 hook in the game process).
    Virtual,
    /// Virtual COM port (`COM<port>`).
    Serial { port: u32, baud_rate: u32, throttle_async_read: bool },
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

/// A pure raw OS channel on the bus.
///
/// Only claimed channels are announced to the hook DLL; unclaimed channels pass straight through
/// to real Windows hardware. What the bytes mean is up to plugins.
pub struct Device {
    /// Logical ID, e.g. `nfc`, `io4`, `led15070.0`, `com7`.
    pub id: String,
    /// How the game reaches it, which may change until a game is told.
    transport: RwLock<Transport>,
    claims: RwLock<Vec<(Arc<Plugin>, Arc<dyn RawDevice>)>>,
    // Lock order invariant: always lock `mirrors` BEFORE `claims` and BEFORE any `MirrorSink`.
    mirrors: RwLock<MirrorState>,
    overflow_total: AtomicU64,
    /// Told when who has claimed it changes, see [`crate::Bus::claims`].
    claimed: Arc<ChangeWatch>,
}

impl Device {
    pub(crate) fn new(id: String, transport: Transport, claimed: Arc<ChangeWatch>) -> Self {
        Self {
            id,
            claimed,
            transport: RwLock::new(transport),
            claims: RwLock::default(),
            mirrors: RwLock::default(),
            overflow_total: AtomicU64::new(0),
        }
    }

    pub fn transport(&self) -> Transport {
        self.transport.read().unwrap().clone()
    }

    pub(crate) fn set_transport(&self, transport: Transport) {
        *self.transport.write().unwrap() = transport;
    }

    pub(crate) fn claim(self: &Arc<Self>, plugin: &Arc<Plugin>, raw: Arc<dyn RawDevice>) {
        let mut claims = self.claims.write().unwrap();
        claims.push((plugin.clone(), raw));
        claims.sort_by_key(|(plugin, _)| plugin.priority_key());
        drop(claims);
        // Clear any prior claimant's mirrors immediately on claim/handover (`0 ms`).
        self.sync_mirrors();
        self.claimed.notify();
        let (device, owner) = (self.clone(), plugin.clone());
        plugin.own(move || device.unclaim(&owner));
    }

    pub(crate) fn unclaim(&self, plugin: &Arc<Plugin>) {
        self.claims.write().unwrap().retain(|(p, _)| !Arc::ptr_eq(p, plugin));
        self.remove_mirrors_of(plugin);
        self.claimed.notify();
    }

    fn winner_plugin(&self) -> Option<Arc<Plugin>> {
        let claims = self.claims.read().unwrap();
        claims.iter().rev().find(|(p, _)| p.alive()).map(|(p, _)| p.clone())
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
        let Some((plugin, raw)) = self.winner_claim() else {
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
            for ev in &events {
                let slot_name = names.get(ev.slot_idx).map_or("", String::as_str);
                raw.on_mirror_event(&MirrorEvent {
                    slot_idx: ev.slot_idx,
                    slot_name,
                    kind: ev.kind,
                    code: ev.code,
                    write_behind: ev.write_behind,
                    req: &ev.req,
                    reply: &ev.reply,
                });
            }
            if dropped > 0 {
                raw.on_mirror_overflow(dropped, total);
            }
        });
    }

    /// The highest-priority live plugin claiming this channel, and its `RawDevice`.
    fn winner_claim(&self) -> Option<(Arc<Plugin>, Arc<dyn RawDevice>)> {
        let claims = self.claims.read().unwrap();
        claims.iter().rev().find(|(p, _)| p.alive()).map(|(p, raw)| (p.clone(), raw.clone()))
    }

    /// True when at least one live plugin has claimed this raw transport.
    pub fn is_active(&self) -> bool {
        self.claims.read().unwrap().iter().any(|(p, _)| p.alive())
    }

    /// The highest-priority live `RawDevice` claiming this channel.
    pub fn raw(&self) -> Option<Claimed> {
        let claims = self.claims.read().unwrap();
        claims
            .iter()
            .rev()
            .find_map(|(p, raw)| Some(Claimed { _entered: p.enter()?, raw: raw.clone() }))
    }

    /// Live plugins claiming this channel, effective one first.
    pub fn claimants(&self) -> Vec<Arc<Plugin>> {
        let claims = self.claims.read().unwrap();
        claims.iter().rev().map(|(p, _)| p.clone()).filter(|p| p.alive()).collect()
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
        let device = bus.add_device("dev");
        let plugin = bus.add_plugin("frame", "frame").unwrap();
        let svc = bus.provide_service(&plugin, "frame").unwrap();
        svc.add("answer", Member::State(Arc::new(State::new(MergeMode::Highest))));
        let (answer, conn) = bus.connect_state(&plugin, &svc, "answer", "").unwrap();
        answer.set_with(&conn, b"old");
        let claimed = bus.device(&plugin, "dev").unwrap();
        assert!(claimed.claim(&plugin, Arc::new(Quiet)));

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
