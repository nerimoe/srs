//! Advanced raw OS byte-level device layer (`devices` service, [`Transport`], [`RawDevice`]).
//!
//! Prefer asynchronous `State` services (such as `srs-sega`'s wrappers)
//! for ordinary plugins: they run on your own thread and cannot stall the game or other plugins. Use
//! this module only when claiming raw OS transports (to speak raw protocol bytes or bridge real
//! hardware) or declaring cabinet devices.

use std::ffi::{c_void, CStr};

use crate::abi::{
    self, CMirrorEvent, CMirrorPatch, CMirrorSpec, CRawDevice, CWireFraming, HResult,
};
use crate::{
    c_str, err, guard, leak, slice, Flow, HookCtx, Import, Interface, Result, State, Subscription,
    H,
};

/// One locally-answered mirror read or write-behind event drained from game shared memory.
#[derive(Clone, Copy, Debug)]
pub struct MirrorEvent<'a> {
    pub kind: MirrorKind,
    pub code: u32,
    pub write_behind: bool,
    pub slot_name: &'a str,
    pub req: &'a [u8],
    pub reply: &'a [u8],
}

/// Replaces a device, including its command parser.
pub trait RawDevice: Send + Sync + 'static {
    fn on_open(&self) -> HResult {
        abi::S_OK
    }
    fn on_close(&self) {}
    /// Bytes the game wrote (io4: one OUT report).
    fn on_write(&self, data: &[u8]) -> HResult;
    /// Asynchronous ordered write-behind packet (defaults to [`Self::on_write`]).
    fn on_write_behind(&self, data: &[u8]) -> HResult {
        self.on_write(data)
    }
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
    /// Called after the hook has answered a request from a mirror or sent a write behind, on the
    /// plugin's own thread, as state updates are.
    fn on_mirror_event(&self, _event: &MirrorEvent<'_>) {}
    /// Called when the hook's shared-memory mirror event ring has overflowed, on the plugin's own
    /// thread.
    fn on_mirror_overflow(&self, _delta: u64, _total: u64) {}
}

/// A device that several parts share, such as a plugin and the handles it hands out.
impl<T: RawDevice + ?Sized> RawDevice for std::sync::Arc<T> {
    fn on_open(&self) -> HResult {
        (**self).on_open()
    }
    fn on_close(&self) {
        (**self).on_close()
    }
    fn on_write(&self, data: &[u8]) -> HResult {
        (**self).on_write(data)
    }
    fn on_write_behind(&self, data: &[u8]) -> HResult {
        (**self).on_write_behind(data)
    }
    fn on_read(&self, out: &mut [u8]) -> std::result::Result<usize, HResult> {
        (**self).on_read(out)
    }
    fn on_ioctl(
        &self,
        code: u32,
        data: &[u8],
        out: &mut [u8],
    ) -> Option<std::result::Result<usize, HResult>> {
        (**self).on_ioctl(code, data, out)
    }
    fn on_mirror_event(&self, event: &MirrorEvent<'_>) {
        (**self).on_mirror_event(event)
    }
    fn on_mirror_overflow(&self, delta: u64, total: u64) {
        (**self).on_mirror_overflow(delta, total)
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

/// The hook of `devices` that gets a name resolved before it is looked up.
const RESOLVE: &str = "resolve";

impl Devices {
    /// Looks up a cabinet device (e.g. `"nfc"`, `"io4"`, `"nusec"`, or an unused `"com7"`).
    /// This runs `devices`'s `Hook("resolve")` first, so plugins can alias names or create ports on demand.
    pub fn get(&self, name: &str) -> Result<Device> {
        let (c_resolver, c_name) = (c_str(RESOLVE), c_str(name));
        let handle = unsafe {
            (self.iface.0.api().get_device)(self.iface.0 .0, c_resolver.as_ptr(), c_name.as_ptr())
        };
        H::check(handle, format!("device '{name}'")).map(Device)
    }

    /// Attaches a custom device-name resolver ahead of built-in `devices`.
    pub fn on_resolve<F>(&self, f: F) -> Result<()>
    where
        F: Fn(&mut HookCtx<'_>) -> Flow + Send + Sync + 'static,
    {
        self.iface.hook(RESOLVE)?.attach(f)
    }

    /// Raw [`Interface`] handle for the `devices` service.
    pub fn interface(&self) -> &Interface {
        &self.iface
    }

    /// Says which devices the cabinet has and how the game reaches them. Each plugin says it in
    /// its own name, and of what several say about one device, that of the plugin loaded last
    /// counts; when it stops, the others count again. The game learns them when it starts.
    ///
    /// Of several devices of a kind, see [`Declared::kind`], the first here is number 0 to those
    /// that speak with them, the next number 1, and so on.
    pub fn declare(&self, devices: &[Declared]) -> Result<State> {
        let mut numbered: Vec<Declared> = Vec::new();
        for device in devices {
            let mut device = device.clone();
            if let Some((kind, unit)) = &mut device.kind {
                let before = numbered.iter().filter_map(|d| d.kind.as_ref());
                *unit = before.filter(|(k, _)| k == kind).count() as u32;
            }
            numbered.push(device);
        }
        let lines: Vec<String> = numbered.iter().map(Declared::line).collect();
        let state = self.iface.state("declare")?;
        state.set(lines.join("\n").as_bytes());
        Ok(state)
    }

    /// The devices that the cabinet has now, as plugins have declared them.
    pub fn declared(&self) -> Vec<Declared> {
        let Ok(state) = self.iface.state("declare") else { return Vec::new() };
        state.value(|data| {
            let text = String::from_utf8_lossy(data.unwrap_or_default());
            text.lines().filter_map(Declared::parse).collect()
        })
    }
}

/// What a plugin says about a device, see [`Devices::declare`]: one line for each,
/// `<id> serial <port> <baud>`, `<id> hid <path> <report_len> <period_us>`, `<id> ioctl <path>`, or
/// `<id> off`. A cabinet may have several of a kind, such as two light boards: each has a name of
/// its own that the user knows it by, and `<kind>.<number>` after the name says what it is,
/// `led_1p led15070.0 serial 21 115200`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Declared {
    pub id: String,
    /// What it is and which of them, where its name does not say it: `("led15070", 0)`.
    pub kind: Option<(String, u32)>,
    /// How the game reaches it, `None` for one that the cabinet does not have.
    pub transport: Option<Transport>,
}

impl Declared {
    pub fn new(id: &str, transport: Option<Transport>) -> Self {
        Self { id: id.to_string(), kind: None, transport }
    }

    /// One of several of `kind`, such as `led15070`: whoever speaks with devices of that kind
    /// takes it, under the number that [`Devices::declare`] gives it.
    pub fn kind(mut self, kind: &str) -> Self {
        self.kind = Some((kind.to_string(), 0));
        self
    }

    /// What it is and which of them: as declared, or else the first of what its name says, as
    /// `nfc` is the card reader.
    pub fn of(&self) -> (&str, u32) {
        match &self.kind {
            Some((kind, unit)) => (kind, *unit),
            None => (&self.id, 0),
        }
    }

    pub fn line(&self) -> String {
        let how = match &self.transport {
            None | Some(Transport::Virtual) => "off".to_string(),
            Some(Transport::Serial { port, baud_rate }) => format!("serial {port} {baud_rate}"),
            Some(Transport::Hid { path, report_len, period_us }) => {
                format!("hid {path} {report_len} {period_us}")
            }
            Some(Transport::Ioctl { path }) => format!("ioctl {path}"),
        };
        match &self.kind {
            Some((kind, unit)) => format!("{} {kind}.{unit} {how}", self.id),
            None => format!("{} {how}", self.id),
        }
    }

    /// Nothing for what is no such line.
    pub fn parse(line: &str) -> Option<Self> {
        const HOW: [&str; 4] = ["off", "serial", "hid", "ioctl"];
        let (id, mut rest) = line.trim().split_once(' ')?;
        let mut kind = None;
        let first = rest.split_whitespace().next()?;
        if !HOW.contains(&first) {
            let (name, unit) = first.rsplit_once('.')?;
            kind = Some((name.to_string(), unit.parse().ok()?));
            rest = rest.trim_start().strip_prefix(first)?;
        }
        let (how, args) = rest.trim().split_once(' ').unwrap_or((rest.trim(), ""));
        let args = args.trim();
        let transport = match how {
            "off" => None,
            "serial" => {
                let mut words = args.split_whitespace();
                let port = words.next()?.parse().ok()?;
                let baud_rate = words.next().map_or(Some(115200), |b| b.parse().ok())?;
                Some(Transport::Serial { port, baud_rate })
            }
            "hid" if !args.is_empty() => {
                let mut words = args.split_whitespace();
                let path = words.next()?.to_string();
                let report_len = words.next()?.parse().ok()?;
                let period_us = words.next()?.parse().ok()?;
                Some(Transport::Hid { path, report_len, period_us })
            }
            "ioctl" if !args.is_empty() => Some(Transport::Ioctl { path: args.to_string() }),
            _ => return None,
        };
        Some(Self { id: id.to_string(), kind, transport })
    }
}

/// Handle to the `real` service: the devices of the cabinet of which a real one is plugged into
/// this PC, as the user says in `[real]`, by the name of each device.
///
/// A plugin that speaks with real devices of a kind says so ([`Self::speaks`]), and gets those of
/// that kind that the user has ([`Self::attached`]). It has no setting of its own for which of
/// them, and where.
#[derive(Clone, Copy)]
pub struct Real {
    iface: Interface,
}

impl Import for Real {
    const INTERFACE: &'static str = "real";

    fn new(iface: Interface) -> Result<Self> {
        Ok(Self { iface })
    }
}

impl Real {
    /// Says which kinds of devices the plugin speaks with when they are real, such as
    /// `led15070`: the user can then say of each such device of the cabinet where its real one
    /// is.
    pub fn speaks(&self, kinds: &[&str]) -> Result<State> {
        let state = self.iface.state("kinds")?;
        state.set(kinds.join("\n").as_bytes());
        Ok(state)
    }

    /// The devices of `kind` of which the user has a real one, each with its number among those
    /// of its kind, and with where the real one is in place of where the game looks for it.
    pub fn attached(&self, kind: &str) -> Vec<(u32, Declared)> {
        let Ok(state) = self.iface.state("attached") else { return Vec::new() };
        let all: Vec<Declared> = state.value(|data| {
            let text = String::from_utf8_lossy(data.unwrap_or_default());
            text.lines().filter_map(Declared::parse).collect()
        });
        let ours = |device: Declared| match device.of() {
            (of, unit) if of == kind => Some((unit, device)),
            _ => None,
        };
        all.into_iter().filter_map(ours).collect()
    }

    /// Runs `f` whenever [`Self::attached`] may give something else.
    pub fn on_attached(&self, f: impl Fn() + Send + Sync + 'static) -> Result<Subscription> {
        self.iface.state("attached")?.subscribe(false, move |_| f())
    }
}

/// Raw OS transport description passed to [`Ctx::register_transport`](crate::Ctx::register_transport).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Transport {
    Virtual,
    Serial { port: u32, baud_rate: u32 },
    Hid { path: String, report_len: u32, period_us: u32 },
    Ioctl { path: String },
}

/// Request/response transport mode for a mirrored state.
#[repr(u32)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum MirrorKind {
    #[default]
    None = abi::MIRROR_NONE,
    HidRead = abi::MIRROR_HID_READ,
    Ioctl = abi::MIRROR_IOCTL,
    SerialReqReply = abi::MIRROR_SERIAL_REQ_REPLY,
    SerialStream = abi::MIRROR_SERIAL_STREAM,
    WriteBehind = abi::MIRROR_WRITE_BEHIND,
}

/// Framing mode for [`WireFraming`].
#[repr(u8)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum FramingMode {
    #[default]
    Raw = abi::FRAMING_RAW,
    Delimited = abi::FRAMING_DELIMITED,
}

/// Byte-stuffing escape transform for [`WireFraming`].
#[repr(u8)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum EscapeMode {
    #[default]
    None = abi::ESCAPE_NONE,
    Add = abi::ESCAPE_ADD,
    Sub = abi::ESCAPE_SUB,
    Xor = abi::ESCAPE_XOR,
}

/// Single-byte checksum algorithm for [`WireFraming`].
#[repr(u8)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ChecksumKind {
    #[default]
    None = abi::CHECKSUM_NONE,
    Sum = abi::CHECKSUM_SUM,
    NegSum = abi::CHECKSUM_NEG_SUM,
    Xor = abi::CHECKSUM_XOR,
}

/// Generic declarative wire framing parameters passed to shared-memory mirror slots.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WireFraming {
    pub mode: FramingMode,
    pub sync: u8,
    pub escape: EscapeMode,
    pub esc: u8,
    pub esc_arg: u8,
    pub include_sync: bool,
    pub len_offset: u8,
    pub len_bias: u8,
    pub min_body_len: u8,
    pub checksum: ChecksumKind,
    pub checksum_start: u8,
}

/// Copies `len` bytes from the unframed request at `src_offset` to the unframed reply at `dst_offset`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MirrorPatch {
    pub src_offset: u8,
    pub dst_offset: u8,
    pub len: u8,
}

/// Declarative description of which requests match a mirrored [`State`] and how to format replies.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MirrorSpec {
    pub kind: MirrorKind,
    pub framing: WireFraming,
    /// IOCTL code for [`MirrorKind::Ioctl`], or period in microseconds for [`MirrorKind::SerialStream`].
    pub code: u32,
    /// Required unframed request length, or `0` to match any length `>= key_bytes.len()`.
    pub exact_len: u8,
    pub key_bytes: Vec<u8>,
    pub key_mask: Vec<u8>,
    pub patches: Vec<MirrorPatch>,
}

impl MirrorSpec {
    pub fn hid_read() -> Self {
        Self { kind: MirrorKind::HidRead, ..Self::default() }
    }

    pub fn ioctl(code: u32) -> Self {
        Self { kind: MirrorKind::Ioctl, code, ..Self::default() }
    }

    pub fn serial_req(framing: WireFraming, key_bytes: &[u8], key_mask: &[u8]) -> Self {
        Self {
            kind: MirrorKind::SerialReqReply,
            framing,
            key_bytes: key_bytes.to_vec(),
            key_mask: key_mask.to_vec(),
            ..Self::default()
        }
    }

    pub fn serial_stream(framing: WireFraming, period_us: u32) -> Self {
        Self { kind: MirrorKind::SerialStream, framing, code: period_us, ..Self::default() }
    }

    pub fn write_behind(framing: WireFraming, key_bytes: &[u8], key_mask: &[u8]) -> Self {
        Self {
            kind: MirrorKind::WriteBehind,
            framing,
            key_bytes: key_bytes.to_vec(),
            key_mask: key_mask.to_vec(),
            ..Self::default()
        }
    }

    pub fn with_exact_len(mut self, exact_len: u8) -> Self {
        self.exact_len = exact_len;
        self
    }

    pub fn with_patch(mut self, src_offset: u8, dst_offset: u8, len: u8) -> Self {
        self.patches.push(MirrorPatch { src_offset, dst_offset, len });
        self
    }
}

/// Handle to a raw OS transport device (`Serial`, `Hid`, `Ioctl`).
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
        unsafe extern "C" fn write_behind<R: RawDevice>(
            user_data: *mut c_void,
            data: *const u8,
            len: usize,
        ) -> HResult {
            guard(user_data, abi::E_FAIL, |raw: &R| raw.on_write_behind(slice(data, len)))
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
        unsafe extern "C" fn mirror_event<R: RawDevice>(
            user_data: *mut c_void,
            ev: *const CMirrorEvent,
        ) {
            if ev.is_null() {
                return;
            }
            let ev = &*ev;
            let kind = match ev.kind {
                abi::MIRROR_HID_READ => MirrorKind::HidRead,
                abi::MIRROR_IOCTL => MirrorKind::Ioctl,
                abi::MIRROR_SERIAL_REQ_REPLY => MirrorKind::SerialReqReply,
                abi::MIRROR_SERIAL_STREAM => MirrorKind::SerialStream,
                abi::MIRROR_WRITE_BEHIND => MirrorKind::WriteBehind,
                _ => MirrorKind::None,
            };
            let slot_name = if ev.slot_name.is_null() {
                ""
            } else {
                CStr::from_ptr(ev.slot_name).to_str().unwrap_or("")
            };
            let event = MirrorEvent {
                kind,
                code: ev.code,
                write_behind: (ev.flags & abi::MIRROR_EVENT_FLAG_WRITE_BEHIND) != 0,
                slot_name,
                req: slice(ev.req, ev.req_len),
                reply: slice(ev.reply, ev.reply_len),
            };
            guard(user_data, (), |raw: &R| raw.on_mirror_event(&event));
        }
        unsafe extern "C" fn mirror_overflow<R: RawDevice>(
            user_data: *mut c_void,
            delta: u64,
            total: u64,
        ) {
            guard(user_data, (), |raw: &R| raw.on_mirror_overflow(delta, total));
        }
        let raw = CRawDevice {
            struct_size: std::mem::size_of::<CRawDevice>() as u32,
            user_data: leak(self.0, raw),
            on_open: Some(open::<R>),
            on_close: Some(close::<R>),
            on_write: Some(write::<R>),
            on_read: Some(read::<R>),
            on_ioctl: Some(ioctl::<R>),
            on_mirror_event: Some(mirror_event::<R>),
            on_mirror_overflow: Some(mirror_overflow::<R>),
            on_write_behind: Some(write_behind::<R>),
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

    /// Binds a keyed response [`State`] to be mirrored to the game process for matching requests.
    pub fn mirror(&self, name: &str, spec: &MirrorSpec, state: &State) -> Result<()> {
        let c_name = c_str(name);
        let patches: Vec<CMirrorPatch> = spec
            .patches
            .iter()
            .map(|p| CMirrorPatch {
                src_offset: p.src_offset,
                dst_offset: p.dst_offset,
                len: p.len,
                _pad: 0,
            })
            .collect();
        let c_spec = CMirrorSpec {
            struct_size: std::mem::size_of::<CMirrorSpec>() as u32,
            kind: spec.kind as u32,
            code: spec.code,
            exact_len: spec.exact_len as u32,
            framing: CWireFraming {
                struct_size: std::mem::size_of::<CWireFraming>() as u32,
                mode: spec.framing.mode as u8,
                sync: spec.framing.sync,
                escape: spec.framing.escape as u8,
                esc: spec.framing.esc,
                esc_arg: spec.framing.esc_arg,
                include_sync: u8::from(spec.framing.include_sync),
                len_offset: spec.framing.len_offset,
                len_bias: spec.framing.len_bias,
                min_body_len: spec.framing.min_body_len,
                checksum: spec.framing.checksum as u8,
                checksum_start: spec.framing.checksum_start,
                _pad: 0,
            },
            key_bytes: if spec.key_bytes.is_empty() {
                std::ptr::null()
            } else {
                spec.key_bytes.as_ptr()
            },
            key_mask: if spec.key_mask.is_empty() {
                std::ptr::null()
            } else {
                spec.key_mask.as_ptr()
            },
            key_len: spec.key_bytes.len(),
            patches: if patches.is_empty() { std::ptr::null() } else { patches.as_ptr() },
            patch_count: patches.len(),
        };
        let hr = unsafe {
            (self.0.api().device_mirror)(self.0 .0, c_name.as_ptr(), &c_spec, state.raw_handle().0)
        };
        if hr < 0 {
            err(format!("cannot mirror '{name}' on device"))
        } else {
            Ok(())
        }
    }

    /// Clears a previously declared mirror slot on this device.
    pub fn clear_mirror(&self, name: &str) -> Result<()> {
        let c_name = c_str(name);
        let hr = unsafe {
            (self.0.api().device_mirror)(
                self.0 .0,
                c_name.as_ptr(),
                std::ptr::null(),
                std::ptr::null_mut(),
            )
        };
        if hr < 0 {
            err(format!("cannot clear mirror '{name}' on device"))
        } else {
            Ok(())
        }
    }
}
