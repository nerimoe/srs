use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock, Weak};
use std::time::Duration;

use windows_sys::core::HRESULT;
use windows_sys::Win32::Foundation::{S_FALSE, S_OK};

use crate::interface::{State, StateMirror};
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
    /// Delivers a locally-answered mirror read or write-behind event drained from SHM.
    fn on_mirror_event(&self, _event: &MirrorEvent<'_>) {}
    /// Reports ring-buffer overflow drops (`delta` new drops, `total` cumulative for this device).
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
    /// Network control plane (DNS resolver hook + optional netenv override).
    Net,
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
    /// Publishes the answer to `sink`, pending if it is being rebuilt right now: a slot that is
    /// (re)published while a rebuild is under way would otherwise not be marked until the next
    /// change. The caller holds the `mirrors` lock, under which pending changes are told, too.
    fn publish(&self, sink: &dyn MirrorSink) {
        sink.set_slot(self.slot_idx, Some(&self.spec), Some(&self.latest));
        if self._state.is_pending() {
            sink.set_pending(self.slot_idx, true);
        }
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
    fn sync_all_sinks(&mut self, active: bool, winner: Option<&Arc<Plugin>>) {
        let winner_ptr = winner.map(|p| Arc::as_ptr(p) as usize);
        self.last_winner = winner_ptr;
        self.sinks.retain(|weak| {
            let Some(sink) = weak.upgrade() else {
                return false;
            };
            // Always clear all slots before updating active/repopulating on handover or close.
            for slot in 0..MAX_MIRROR_SLOTS {
                sink.set_slot(slot, None, None);
            }
            sink.set_active(active);
            if active {
                if let Some(w_ptr) = winner_ptr {
                    for e in &self.entries {
                        if Arc::as_ptr(&e.owner) as usize == w_ptr && e.valid {
                            e.publish(&*sink);
                        }
                    }
                }
            }
            true
        });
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
}

impl Device {
    pub(crate) fn new(id: String, transport: Transport) -> Self {
        Self {
            id,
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
        let (device, owner) = (self.clone(), plugin.clone());
        plugin.own(move || device.unclaim(&owner));
    }

    pub(crate) fn unclaim(&self, plugin: &Arc<Plugin>) {
        self.claims.write().unwrap().retain(|(p, _)| !Arc::ptr_eq(p, plugin));
        self.remove_mirrors_of(plugin);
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

        let entry_id = {
            let mut m = self.mirrors.write().unwrap();
            m.next_id = m.next_id.wrapping_add(1).max(1);
            m.next_id
        };
        let binding = Arc::new(SlotBinding { device: Arc::downgrade(self), entry_id });
        let (init_rev, init_val) = root_state
            .attach_mirror(Arc::downgrade(&binding) as Weak<dyn StateMirror>)
            .ok_or_else(|| "cannot attach mirror to target state".to_string())?;

        let mut m = self.mirrors.write().unwrap();
        let first_for_plugin = !m.entries.iter().any(|e| Arc::ptr_eq(&e.owner, plugin));
        let winner = self.winner_plugin();
        let is_win = winner.as_ref().is_some_and(|w| Arc::ptr_eq(w, plugin));
        let active = winner.is_some();

        let (pos, slot_idx, valid) = if let Some(pos) =
            m.entries.iter().position(|e| Arc::ptr_eq(&e.owner, plugin) && e.name == name)
        {
            let entry = &mut m.entries[pos];
            entry.id = entry_id;
            entry.spec = shm_spec;
            entry._state = root_state;
            entry._binding = binding;
            if init_rev >= entry.last_state_rev {
                entry.last_state_rev = init_rev;
                match init_val.as_deref() {
                    Some(bytes) => {
                        entry.latest.clear();
                        entry.latest.extend_from_slice(bytes);
                        entry.valid = true;
                    }
                    None => {
                        entry.latest.clear();
                        entry.valid = false;
                    }
                }
            }
            let (idx, valid) = (entry.slot_idx, entry.valid);
            m.rev = m.rev.wrapping_add(1);
            (pos, idx, valid)
        } else {
            let mut used = [false; MAX_MIRROR_SLOTS];
            for e in &m.entries {
                if Arc::ptr_eq(&e.owner, plugin) && e.slot_idx < MAX_MIRROR_SLOTS {
                    used[e.slot_idx] = true;
                }
            }
            let Some(slot_idx) = used.iter().position(|&u| !u) else {
                return Err(format!("exceeded {MAX_MIRROR_SLOTS} mirror slots on '{}'", self.id));
            };
            let (valid, latest) = match init_val.as_deref() {
                Some(bytes) => (true, bytes.to_vec()),
                None => (false, Vec::new()),
            };
            m.entries.push(MirrorEntry {
                id: entry_id,
                owner: plugin.clone(),
                name: name.to_string(),
                slot_idx,
                spec: shm_spec,
                _state: root_state,
                last_state_rev: init_rev,
                valid,
                latest,
                _binding: binding,
            });
            m.rev = m.rev.wrapping_add(1);
            (m.entries.len() - 1, slot_idx, valid)
        };

        if is_win {
            match valid {
                true => m.notify_entry(active, pos),
                false => m.notify_slot(active, slot_idx, None, None),
            }
        }
        drop(m);

        if first_for_plugin {
            let (dev, owner) = (self.clone(), plugin.clone());
            plugin.own(move || dev.remove_mirrors_of(&owner));
        }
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
        let winner = self.winner_plugin();
        let active = winner.is_some();
        if let Some(live) = sink.upgrade() {
            for slot in 0..MAX_MIRROR_SLOTS {
                live.set_slot(slot, None, None);
            }
            live.set_active(active);
            if let Some(w) = &winner {
                let w_ptr = Arc::as_ptr(w) as usize;
                for e in &m.entries {
                    if Arc::as_ptr(&e.owner) as usize == w_ptr && e.valid {
                        e.publish(&*live);
                    }
                }
            }
        }
        m.sinks.retain(|s| s.strong_count() > 0);
        m.sinks.push(sink);
    }

    /// Reads all active winning mirrors under the `Device::mirrors` lock with zero allocations.
    pub fn with_mirrors<R>(
        &self,
        f: impl FnOnce(bool, u64, &[Option<(ShmMirrorSpec, &[u8])>; MAX_MIRROR_SLOTS]) -> R,
    ) -> R {
        let m = self.mirrors.read().unwrap();
        let winner = self.winner_plugin();
        let active = winner.is_some();
        let mut slots: [Option<(ShmMirrorSpec, &[u8])>; MAX_MIRROR_SLOTS] =
            [None; MAX_MIRROR_SLOTS];
        if let Some(w) = &winner {
            let w_ptr = Arc::as_ptr(w) as usize;
            for e in &m.entries {
                if Arc::as_ptr(&e.owner) as usize == w_ptr
                    && e.valid
                    && e.slot_idx < MAX_MIRROR_SLOTS
                {
                    slots[e.slot_idx] = Some((e.spec, e.latest.as_slice()));
                }
            }
        }
        f(active, m.rev, &slots)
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

    /// Dispatches one drained SHM ring event to the currently claiming `RawDevice`.
    pub(crate) fn dispatch_mirror_event(
        &self,
        slot_idx: usize,
        kind: MirrorKind,
        code: u32,
        write_behind: bool,
        req: &[u8],
        reply: &[u8],
    ) {
        let mut name_buf = [0u8; 64];
        let mut name_len = 0usize;
        {
            let m = self.mirrors.read().unwrap();
            if let Some(w) = self.winner_plugin() {
                let w_ptr = Arc::as_ptr(&w) as usize;
                if let Some(entry) = m
                    .entries
                    .iter()
                    .find(|e| Arc::as_ptr(&e.owner) as usize == w_ptr && e.slot_idx == slot_idx)
                {
                    let b = entry.name.as_bytes();
                    name_len = b.len().min(name_buf.len());
                    name_buf[..name_len].copy_from_slice(&b[..name_len]);
                }
            }
        }
        let Some(raw) = self.raw() else {
            return;
        };
        let slot_name = std::str::from_utf8(&name_buf[..name_len]).unwrap_or("");
        let event = MirrorEvent { slot_idx, slot_name, kind, code, write_behind, req, reply };
        raw.on_mirror_event(&event);
    }

    /// Accumulates and reports mirror ring overflow drops to the currently claiming `RawDevice`.
    pub(crate) fn dispatch_mirror_overflow(&self, delta: u64) {
        if delta == 0 {
            return;
        }
        let total = self.overflow_total.fetch_add(delta, Ordering::Relaxed).saturating_add(delta);
        let Some(raw) = self.raw() else {
            return;
        };
        raw.on_mirror_overflow(delta, total);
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
