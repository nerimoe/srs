use std::sync::{Arc, RwLock, Weak};
use std::time::Duration;

use windows_sys::core::HRESULT;
use windows_sys::Win32::Foundation::{S_FALSE, S_OK};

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
    /// Must not block: return 0 when there is nothing to read.
    fn on_read(&self, _out: &mut [u8]) -> Result<usize, HRESULT> {
        Ok(0)
    }
    /// `Err(S_FALSE)` falls back to the usual handling.
    fn on_ioctl(&self, _code: u32, _data: &[u8], _out: &mut [u8]) -> Result<usize, HRESULT> {
        Err(S_FALSE)
    }
    /// Fast-path snapshot read (e.g. lock-free shared memory for HID reports).
    /// Returns `Some(n)` when a fresh, consistent snapshot with `write_gen >= min_write_gen`
    /// and age `<= max_age` was copied into `out`; `None` falls back to `on_read`.
    fn read_snapshot(
        &self,
        _out: &mut [u8],
        _min_write_gen: u64,
        _max_age: Duration,
    ) -> Option<usize> {
        None
    }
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
    Hid { path: String },
    /// Virtual Win32 IOCTL driver path (e.g. `\??\FddDriver`, `\\.\sghwmonitor`).
    Ioctl { path: String },
    /// Network control plane (DNS resolver hook + optional netenv override).
    Net,
}

/// Receives live byte-snapshot updates and claim state for a bus [`Device`].
pub trait SnapshotSink: Send + Sync {
    /// Updates whether the device currently has a live claiming plugin.
    fn set_active(&self, active: bool);
    /// Writes a consistent snapshot payload, or `None` to invalidate/clear it.
    fn set_snapshot(&self, data: Option<&[u8]>);
}

#[derive(Default)]
struct SnapshotState {
    valid: bool,
    rev: u64,
    latest: Vec<u8>,
    sinks: Vec<Weak<dyn SnapshotSink>>,
}

impl SnapshotState {
    fn notify_sinks(&mut self, active: bool, clear: bool) {
        let payload = if clear || !self.valid { None } else { Some(self.latest.as_slice()) };
        self.sinks.retain(|weak| {
            let Some(sink) = weak.upgrade() else {
                return false;
            };
            // Always clear/invalidate payload before updating active flag on handover or close.
            if clear {
                sink.set_snapshot(None);
                sink.set_active(active);
            } else {
                sink.set_active(active);
                sink.set_snapshot(payload);
            }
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
    // Lock order invariant: always lock `snapshot` BEFORE `claims` and BEFORE any `SnapshotSink`.
    snapshot: RwLock<SnapshotState>,
}

impl Device {
    pub(crate) fn new(id: String, transport: Transport) -> Self {
        Self {
            id,
            transport: RwLock::new(transport),
            claims: RwLock::default(),
            snapshot: RwLock::default(),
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
        // Clear any prior claimant's snapshot immediately on claim/handover (`0 ms`).
        self.clear_snapshot();
        let (device, owner) = (self.clone(), plugin.clone());
        plugin.own(move || device.unclaim(&owner));
    }

    pub(crate) fn unclaim(&self, plugin: &Arc<Plugin>) {
        self.claims.write().unwrap().retain(|(p, _)| !Arc::ptr_eq(p, plugin));
        self.clear_snapshot();
    }

    fn is_winner(&self, plugin: &Arc<Plugin>) -> bool {
        let claims = self.claims.read().unwrap();
        claims
            .iter()
            .rev()
            .find(|(p, _)| p.alive())
            .is_some_and(|(p, _)| Arc::ptr_eq(p, plugin))
    }

    /// Publishes or clears a snapshot for `plugin` if it is currently the winning claimant.
    pub fn set_snapshot(&self, plugin: &Arc<Plugin>, data: Option<&[u8]>) {
        let mut snap = self.snapshot.write().unwrap();
        if !self.is_winner(plugin) {
            return;
        }
        snap.rev = snap.rev.wrapping_add(1);
        match data {
            Some(bytes) => {
                snap.latest.clear();
                snap.latest.extend_from_slice(bytes);
                snap.valid = true;
                snap.notify_sinks(true, false);
            }
            None => {
                snap.valid = false;
                snap.latest.clear();
                snap.notify_sinks(true, true);
            }
        }
    }

    /// Immediately invalidates the cached snapshot and refreshes live sinks' `active` state.
    pub fn clear_snapshot(&self) {
        let mut snap = self.snapshot.write().unwrap();
        let active = self.is_active();
        snap.valid = false;
        snap.rev = snap.rev.wrapping_add(1);
        snap.latest.clear();
        snap.notify_sinks(active, true);
    }

    /// Registers a snapshot sink and synchronizes it with the current claim/snapshot state.
    pub fn attach_snapshot_sink(&self, sink: Weak<dyn SnapshotSink>) {
        let mut snap = self.snapshot.write().unwrap();
        let active = self.is_active();
        if let Some(live) = sink.upgrade() {
            live.set_active(active);
            let payload = (active && snap.valid).then_some(snap.latest.as_slice());
            live.set_snapshot(payload);
        }
        snap.sinks.retain(|s| s.strong_count() > 0);
        snap.sinks.push(sink);
    }

    /// Reads the current snapshot state under the `Device::snapshot` lock.
    pub fn with_snapshot<R>(
        &self,
        f: impl FnOnce(bool, u64, Option<&[u8]>) -> R,
    ) -> R {
        let snap = self.snapshot.read().unwrap();
        let active = self.is_active();
        let payload = (active && snap.valid).then_some(snap.latest.as_slice());
        f(active, snap.rev, payload)
    }

    #[cfg(test)]
    pub(crate) fn snapshot(&self) -> Option<Vec<u8>> {
        self.with_snapshot(|_, _, data| data.map(<[u8]>::to_vec))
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
