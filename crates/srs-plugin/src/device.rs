//! Advanced raw OS byte-level device layer (`devices` service, [`Transport`], [`RawDevice`]).
//!
//! Prefer asynchronous `State` services (such as `srs-sega`'s wrappers)
//! for ordinary plugins: they run on your own thread and cannot stall the game or other plugins. Use
//! this module only when claiming raw OS transports (to speak raw protocol bytes or bridge real
//! hardware) or declaring cabinet devices.
//!
//! A device is a hook of the service `raw.<kind>` of its kind, such as `nfc` of `raw.nfc`, that
//! only one plugin can have: whoever attaches to it has the device, and srs runs it with what the
//! game writes and reads, see [`Device`].

use crate::abi::{self, HResult};
use crate::{
    c_str, err, Ctx, Flow, HookCtx, HookRef, Import, Interface, Result, State, Subscription, When,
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

/// Handle to the `devices` service: what the cabinet has, as plugins declare it.
///
/// The devices themselves are in the services `raw.<kind>`, see [`Device::of`].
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

    /// Runs `f` with the device `id` of the cabinet, such as `nfc` or `led_1p`, whenever srs
    /// handles devices of its kind: the device is of the service `raw.<kind>`, and what `f`
    /// registers through its ctx is undone when that service goes. For a plugin that takes a
    /// device by its name; one that speaks with all devices of a kind uses the service itself.
    ///
    /// Nothing happens until somebody has declared the device. Keep what this returns.
    pub fn when_device<T: Send + 'static>(
        &self,
        ctx: Ctx,
        id: &str,
        f: impl Fn(Ctx, Device) -> Result<T> + Send + Sync + 'static,
    ) -> Result<Subscription> {
        let (id, f) = (id.to_string(), std::sync::Arc::new(f));
        // The scope of the kind that the device turned out to be of.
        let scope: std::sync::Mutex<Option<When<T>>> = std::sync::Mutex::default();
        self.iface.state("declare")?.subscribe(true, move |update| {
            let mut scope = scope.lock().unwrap();
            let text = String::from_utf8_lossy(update.value.unwrap_or_default());
            let declared = text.lines().filter_map(Declared::parse).find(|d| d.id == id);
            let (Some(declared), None) = (declared, scope.as_ref()) else {
                return;
            };
            let (id, f) = (id.clone(), f.clone());
            let service = format!("raw.{}", declared.of().0);
            *scope =
                ctx.when_service(&service, move |ctx, raw| f(ctx, Device::of(&raw, &id)?)).ok();
        })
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

/// How the game reaches a device, see [`Export::device`](crate::Export::device).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Transport {
    Virtual,
    Serial { port: u32, baud_rate: u32 },
    Hid { path: String, report_len: u32, period_us: u32 },
    Ioctl { path: String },
}

impl Transport {
    /// As srs takes it, see `abi::Api::add_device`.
    pub fn spec(&self) -> String {
        let path = |path: &str| crate::manifest::quote(path);
        match self {
            Self::Virtual => "kind = \"virtual\"\n".into(),
            Self::Serial { port, baud_rate } => {
                format!("kind = \"serial\"\nport = {port}\nbaud = {baud_rate}\n")
            }
            Self::Hid { path: at, report_len, period_us } => format!(
                "kind = \"hid\"\npath = {}\nreport_len = {report_len}\nperiod_us = {period_us}\n",
                path(at)
            ),
            Self::Ioctl { path: at } => format!("kind = \"ioctl\"\npath = {}\n", path(at)),
        }
    }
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

impl MirrorKind {
    fn word(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::HidRead => "hid_read",
            Self::Ioctl => "ioctl",
            Self::SerialReqReply => "serial_req_reply",
            Self::SerialStream => "serial_stream",
            Self::WriteBehind => "write_behind",
        }
    }
}

/// Framing mode for [`WireFraming`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum FramingMode {
    #[default]
    Raw,
    Delimited,
}

/// Byte-stuffing escape transform for [`WireFraming`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum EscapeMode {
    #[default]
    None,
    Add,
    Sub,
    Xor,
}

/// Single-byte checksum algorithm for [`WireFraming`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ChecksumKind {
    #[default]
    None,
    Sum,
    NegSum,
    Xor,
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

    /// As srs takes it, see `abi::Api::hook_mirror`.
    pub fn text(&self) -> String {
        use crate::manifest::numbers;
        let framing = &self.framing;
        let mode = match framing.mode {
            FramingMode::Raw => "raw",
            FramingMode::Delimited => "delimited",
        };
        let escape = match framing.escape {
            EscapeMode::None => "none",
            EscapeMode::Add => "add",
            EscapeMode::Sub => "sub",
            EscapeMode::Xor => "xor",
        };
        let checksum = match framing.checksum {
            ChecksumKind::None => "none",
            ChecksumKind::Sum => "sum",
            ChecksumKind::NegSum => "neg_sum",
            ChecksumKind::Xor => "xor",
        };
        let patches: Vec<u8> =
            self.patches.iter().flat_map(|p| [p.src_offset, p.dst_offset, p.len]).collect();
        [
            format!("kind = \"{}\"", self.kind.word()),
            format!("code = {}", self.code),
            format!("exact_len = {}", self.exact_len),
            format!("key = {}", numbers(&self.key_bytes)),
            format!("mask = {}", numbers(&self.key_mask)),
            format!("patches = {}", numbers(&patches)),
            "[framing]".into(),
            format!("mode = \"{mode}\""),
            format!("sync = {}", framing.sync),
            format!("escape = \"{escape}\""),
            format!("esc = {}", framing.esc),
            format!("esc_arg = {}", framing.esc_arg),
            format!("include_sync = {}", framing.include_sync),
            format!("len_offset = {}", framing.len_offset),
            format!("len_bias = {}", framing.len_bias),
            format!("min_body_len = {}", framing.min_body_len),
            format!("checksum = \"{checksum}\""),
            format!("checksum_start = {}", framing.checksum_start),
        ]
        .join("\n")
    }
}

/// A device of the cabinet: the hook of that name in the service `raw.<kind>` of its kind, which
/// only one plugin can have. srs runs it with each message of the game, and gives the game what
/// its handler answers; [`Self::claim`] is a handler that hands them to a [`RawDevice`].
#[derive(Clone, Copy)]
pub struct Device(pub(crate) HookRef);

/// Answers with the `HRESULT` and then the bytes that `f` puts into the `room` that it gets.
fn answer(
    hook: &mut HookCtx<'_>,
    room: usize,
    f: impl FnOnce(&mut [u8]) -> std::result::Result<usize, HResult>,
) {
    let (mut small, mut large) = ([0u8; 4 + 512], Vec::new());
    let out: &mut [u8] = match room <= 512 {
        true => &mut small[..4 + room],
        false => {
            large.resize(4 + room, 0);
            &mut large
        }
    };
    match f(&mut out[4..]) {
        Ok(n) => {
            out[..4].copy_from_slice(&abi::S_OK.to_le_bytes());
            hook.set(&out[..4 + n.min(room)]);
        }
        Err(hr) if hr < 0 || hr == abi::S_FALSE => hook.set(&hr.to_le_bytes()),
        Err(_) => hook.set(&abi::E_FAIL.to_le_bytes()),
    }
}

/// The event in a `DEVICE_MIRROR_EVENT` message, after its first byte.
fn mirror_event(data: &[u8]) -> Option<MirrorEvent<'_>> {
    fn part(rest: &[u8]) -> Option<(&[u8], &[u8])> {
        let (len, rest) = rest.split_at_checked(2)?;
        rest.split_at_checked(u16::from_le_bytes([len[0], len[1]]) as usize)
    }
    let (head, rest) = data.split_at_checked(8)?;
    let (name, rest) = rest.split_at_checked(head[7] as usize)?;
    let (req, rest) = part(rest)?;
    let (reply, _) = part(rest)?;
    let kind = match head[0] as u32 {
        abi::MIRROR_HID_READ => MirrorKind::HidRead,
        abi::MIRROR_IOCTL => MirrorKind::Ioctl,
        abi::MIRROR_SERIAL_REQ_REPLY => MirrorKind::SerialReqReply,
        abi::MIRROR_SERIAL_STREAM => MirrorKind::SerialStream,
        abi::MIRROR_WRITE_BEHIND => MirrorKind::WriteBehind,
        _ => MirrorKind::None,
    };
    Some(MirrorEvent {
        kind,
        write_behind: head[1] != 0,
        code: u32::from_le_bytes([head[3], head[4], head[5], head[6]]),
        slot_name: std::str::from_utf8(name).ok()?,
        req,
        reply,
    })
}

/// Hands a message of the game to `raw`, and answers it, see `abi::Api::add_device`.
fn serve<R: RawDevice>(raw: &R, hook: &mut HookCtx<'_>) {
    let Some((&what, data)) = hook.data().split_first() else {
        return;
    };
    let number = |at: usize| -> Option<u32> {
        Some(u32::from_le_bytes(data.get(at..at + 4)?.try_into().ok()?))
    };
    let count = |at: usize| -> Option<u64> {
        Some(u64::from_le_bytes(data.get(at..at + 8)?.try_into().ok()?))
    };
    match what {
        abi::DEVICE_OPEN => hook.set(&raw.on_open().to_le_bytes()),
        abi::DEVICE_CLOSE => {
            raw.on_close();
            hook.set(&[0]);
        }
        abi::DEVICE_WRITE => hook.set(&raw.on_write(data).to_le_bytes()),
        abi::DEVICE_WRITE_BEHIND => hook.set(&raw.on_write_behind(data).to_le_bytes()),
        abi::DEVICE_READ => {
            if let Some(max) = number(0) {
                answer(hook, max as usize, |out| raw.on_read(out));
            }
        }
        abi::DEVICE_IOCTL => {
            if let (Some(code), Some(room)) = (number(0), number(4)) {
                answer(hook, room as usize, |out| {
                    raw.on_ioctl(code, &data[8..], out).unwrap_or(Err(abi::S_FALSE))
                });
            }
        }
        abi::DEVICE_MIRROR_EVENT => {
            if let Some(event) = mirror_event(data) {
                raw.on_mirror_event(&event);
            }
        }
        abi::DEVICE_MIRROR_OVERFLOW => {
            if let (Some(delta), Some(total)) = (count(0), count(8)) {
                raw.on_mirror_overflow(delta, total);
            }
        }
        _ => hook.set(&abi::E_FAIL.to_le_bytes()),
    }
}

impl Device {
    /// # Safety
    /// `hook` must be the handle of the hook of a device, as a host hands it out.
    pub unsafe fn from_raw(hook: *mut abi::Handle) -> Self {
        Self(HookRef(crate::H(hook)))
    }

    /// The device `id` of the service `raw.<kind>` of its kind, such as `nfc` of `raw.nfc`. The
    /// state `devices` of that service lists those that it has, one per line as [`Declared`].
    pub fn of(service: &Interface, id: &str) -> Result<Self> {
        service.hook(id).map(Self)
    }

    /// Takes over the whole device. Of several plugins, the one loaded last gets it, and the others stop.
    /// Games don't forgive a device that does not answer within 2 seconds, so do this once you can.
    pub fn claim<R: RawDevice>(&self, raw: R) -> Result<()> {
        self.0.attach(move |hook| {
            serve(&raw, hook);
            Flow::Stop
        })
    }

    /// Ends [`Self::claim`], so that whoever else wants it can go on, such as the built-in emulation. For
    /// hardware that has been unplugged.
    pub fn release(&self) {
        self.0.detach()
    }

    /// Binds a keyed response [`State`] to be mirrored to the game process for matching requests.
    pub fn mirror(&self, name: &str, spec: &MirrorSpec, state: &State) -> Result<()> {
        let (c_name, spec) = (c_str(name), c_str(&spec.text()));
        let hook = self.0 .0;
        let hr = unsafe {
            (hook.api().hook_mirror)(hook.0, c_name.as_ptr(), spec.as_ptr(), state.raw_handle().0)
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
        let hook = self.0 .0;
        let hr = unsafe {
            (hook.api().hook_mirror)(
                hook.0,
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
