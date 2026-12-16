//! Advanced raw OS byte-level device layer (`devices` service, [`Transport`], [`RawDevice`]).
//!
//! Prefer the asynchronous [`crate::builtin`] and [`crate::games`] services (`State` and `Event`)
//! for ordinary plugins: they run on your own thread and cannot stall the game or other plugins. Use
//! this module only when claiming raw OS transports (to speak raw protocol bytes or bridge real
//! hardware) or declaring cabinet devices.

use std::ffi::c_void;

use crate::abi::{self, CRawDevice, HResult};
use crate::{c_str, err, guard, leak, slice, Flow, HookCtx, Import, Interface, Result, State, H};

/// Replaces a device, including its command parser.
pub trait RawDevice: Send + Sync + 'static {
    fn on_open(&self) -> HResult {
        abi::S_OK
    }
    fn on_close(&self) {}
    /// Bytes the game wrote (io4: one OUT report).
    fn on_write(&self, data: &[u8]) -> HResult;
    /// Bytes for the game (io4: one IN report). Must not block: return 0 if there are none yet.
    fn on_read(&self, out: &mut [u8]) -> std::result::Result<usize, HResult>;
    /// `None` for the usual behavior.
    fn on_ioctl(
        &self,
        _code: u32,
        _data: &[u8],
        _out: &mut [u8],
    ) -> Option<std::result::Result<usize, HResult>> {
        None
    }
}

/// Handle to the `devices` service (cabinet device registry & alias resolver).
///
/// Plugins that need raw OS devices (for `claim` or direct-command IOCTLs) declare
/// `type Uses = Devices;` (or via `Ctx::when`) and look up devices through [`Devices::get`].
#[derive(Clone, Copy)]
pub struct Devices {
    iface: Interface,
}

impl Import for Devices {
    const INTERFACE: &'static str = "devices";

    fn new(iface: Interface) -> Result<Self> {
        Ok(Self { iface })
    }
}

impl Devices {
    /// Looks up a cabinet device (e.g. `"nfc"`, `"io4"`, `"nusec"`, or an unused `"com7"`).
    /// This runs `devices`'s `Hook("resolve")` first, so plugins can alias names or create ports on demand.
    pub fn get(&self, name: &str) -> Result<Device> {
        let c_name = c_str(name);
        let handle = unsafe { (self.iface.0.api().get_device)(self.iface.0 .0, c_name.as_ptr()) };
        H::check(handle, format!("device '{name}'")).map(Device)
    }

    /// Attaches a custom device-name resolver ahead of built-in `devices`.
    pub fn on_resolve<F>(&self, f: F) -> Result<()>
    where
        F: Fn(&mut HookCtx<'_>) -> Flow + Send + Sync + 'static,
    {
        self.iface.hook("resolve")?.attach(f)
    }

    /// Raw [`Interface`] handle for the `devices` service.
    pub fn interface(&self) -> &Interface {
        &self.iface
    }

    /// Says which devices the cabinet has and how the game reaches them: `None` for one it does not
    /// have. Each plugin says it in its own name, and of what several say about one device, that of
    /// the plugin loaded last counts; when it stops, the others count again. The game learns them
    /// when it starts.
    pub fn declare(&self, devices: &[(&str, Option<Transport>)]) -> Result<State> {
        let lines: Vec<String> =
            devices.iter().map(|(id, t)| Declared::line(id, t.as_ref())).collect();
        let state = self.iface.state("declare")?;
        state.set(lines.join("\n").as_bytes());
        Ok(state)
    }
}

/// What plugins say about devices, see [`Devices::declare`]: one line for each,
/// `<id> serial <port> <baud> [throttled]`, `<id> hid <path>`, `<id> ioctl <path>`, `<id> net`, or
/// `<id> off`.
pub struct Declared;

impl Declared {
    pub fn line(id: &str, transport: Option<&Transport>) -> String {
        match transport {
            None | Some(Transport::Virtual) => format!("{id} off"),
            Some(Transport::Serial { port, baud_rate, throttle_async_read }) => {
                let throttled = if *throttle_async_read { " throttled" } else { "" };
                format!("{id} serial {port} {baud_rate}{throttled}")
            }
            Some(Transport::Hid { path }) => format!("{id} hid {path}"),
            Some(Transport::Ioctl { path }) => format!("{id} ioctl {path}"),
            Some(Transport::Net) => format!("{id} net"),
        }
    }

    /// The device and how it is reached, `None` for one that is off. Nothing for what is no such line.
    pub fn parse(line: &str) -> Option<(&str, Option<Transport>)> {
        let (id, rest) = line.trim().split_once(' ')?;
        let (kind, args) = rest.trim().split_once(' ').unwrap_or((rest.trim(), ""));
        let args = args.trim();
        let transport = match kind {
            "off" => None,
            "serial" => {
                let mut words = args.split_whitespace();
                let port = words.next()?.parse().ok()?;
                let baud_rate = words.next().map_or(Some(115200), |b| b.parse().ok())?;
                let throttle_async_read = words.next() == Some("throttled");
                Some(Transport::Serial { port, baud_rate, throttle_async_read })
            }
            "hid" if !args.is_empty() => Some(Transport::Hid { path: args.to_string() }),
            "ioctl" if !args.is_empty() => Some(Transport::Ioctl { path: args.to_string() }),
            "net" => Some(Transport::Net),
            _ => return None,
        };
        Some((id, transport))
    }
}

/// Raw OS transport description passed to [`Ctx::register_transport`](crate::Ctx::register_transport).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Transport {
    Virtual,
    Serial { port: u32, baud_rate: u32, throttle_async_read: bool },
    Hid { path: String },
    Ioctl { path: String },
    Net,
}

/// Handle to a raw OS transport device (`Serial`, `Hid`, `Ioctl`, `Net`).
#[derive(Clone, Copy)]
pub struct Device(pub(crate) H);

impl Device {
    /// Takes over the whole device. Of several plugins, the one loaded last gets it, and the others stop.
    /// Games don't forgive a device that does not answer within 2 seconds, so do this once you can.
    pub fn claim<R: RawDevice>(&self, raw: R) -> Result<()> {
        unsafe extern "C" fn open<R: RawDevice>(user_data: *mut c_void) -> HResult {
            guard(user_data, abi::E_FAIL, |raw: &R| raw.on_open())
        }
        unsafe extern "C" fn close<R: RawDevice>(user_data: *mut c_void) {
            guard(user_data, (), |raw: &R| raw.on_close())
        }
        unsafe extern "C" fn write<R: RawDevice>(
            user_data: *mut c_void,
            data: *const u8,
            len: usize,
        ) -> HResult {
            guard(user_data, abi::E_FAIL, |raw: &R| raw.on_write(slice(data, len)))
        }
        unsafe fn finish(
            result: std::result::Result<usize, HResult>,
            out_len: *mut usize,
        ) -> HResult {
            match result {
                Ok(n) => {
                    *out_len = n;
                    abi::S_OK
                }
                Err(hr) if hr < 0 => hr,
                Err(_) => abi::E_FAIL,
            }
        }
        unsafe fn out_slice<'a>(out: *mut u8, cap: usize) -> &'a mut [u8] {
            match cap {
                0 => &mut [],
                _ => std::slice::from_raw_parts_mut(out, cap),
            }
        }
        unsafe extern "C" fn read<R: RawDevice>(
            user_data: *mut c_void,
            out: *mut u8,
            cap: usize,
            out_len: *mut usize,
        ) -> HResult {
            finish(
                guard(user_data, Err(abi::E_FAIL), |raw: &R| raw.on_read(out_slice(out, cap))),
                out_len,
            )
        }
        unsafe extern "C" fn ioctl<R: RawDevice>(
            user_data: *mut c_void,
            code: u32,
            data: *const u8,
            len: usize,
            out: *mut u8,
            cap: usize,
            out_len: *mut usize,
        ) -> HResult {
            match guard(user_data, Some(Err(abi::E_FAIL)), |raw: &R| {
                raw.on_ioctl(code, slice(data, len), out_slice(out, cap))
            }) {
                Some(result) => finish(result, out_len),
                None => abi::S_FALSE,
            }
        }
        let raw = CRawDevice {
            struct_size: std::mem::size_of::<CRawDevice>() as u32,
            user_data: leak(self.0, raw),
            on_open: Some(open::<R>),
            on_close: Some(close::<R>),
            on_write: Some(write::<R>),
            on_read: Some(read::<R>),
            on_ioctl: Some(ioctl::<R>),
        };
        match unsafe { (self.0.api().claim_device)(self.0 .0, &raw) } {
            hr if hr < 0 => err("this device cannot be claimed"),
            _ => Ok(()),
        }
    }

    /// Ends [`Self::claim`], so that whoever else wants it can go on, such as the built-in emulation. For
    /// hardware that has been unplugged.
    pub fn release(&self) {
        unsafe { (self.0.api().release_device)(self.0 .0) }
    }

    /// Publishes (`Some`) or clears (`None`) the fast byte snapshot for this claimed device.
    pub fn set_snapshot(&self, data: Option<&[u8]>) {
        let (ptr, len) = match data {
            Some(bytes) => (bytes.as_ptr(), bytes.len()),
            None => (std::ptr::null(), 0),
        };
        unsafe { (self.0.api().device_set_snapshot)(self.0 .0, ptr, len) };
    }
}
