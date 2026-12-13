use std::sync::{Arc, RwLock};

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
}

impl Device {
    pub(crate) fn new(id: String, transport: Transport) -> Self {
        Self { id, transport: RwLock::new(transport), claims: RwLock::default() }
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
        let (device, owner) = (self.clone(), plugin.clone());
        plugin.own(move || device.unclaim(&owner));
    }

    pub(crate) fn unclaim(&self, plugin: &Arc<Plugin>) {
        self.claims.write().unwrap().retain(|(p, _)| !Arc::ptr_eq(p, plugin));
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
