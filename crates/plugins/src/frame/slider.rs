//! The ground slider of CHUNITHM (837-15330). Once the game starts the scan, the slider keeps
//! sending how hard each cell is pressed; here a report is made whenever the game reads.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bus::{ChecksumKind, EscapeMode, FramingMode, WireFraming};
use windows_sys::core::HRESULT;
use windows_sys::Win32::Foundation::S_OK;

use srs_plugin::command::Dispatcher;
use srs_plugin::device::{Device, MirrorEvent, MirrorSpec, RawDevice};
use srs_plugin::Result as PluginResult;
use srs_sega as builtin;
use winhook::dprintf;

use super::mirror::{follow, Mirrored, Mirrors};

const FRAME_SYNC: u8 = 0xFF;

const FRAMING: WireFraming = WireFraming {
    mode: FramingMode::Delimited,
    sync: FRAME_SYNC,
    escape: EscapeMode::Sub,
    esc: 0xFD,
    esc_arg: 1,
    include_sync: true,
    len_offset: 2,
    len_bias: 3,
    min_body_len: 3,
    checksum: ChecksumKind::NegSum,
    checksum_start: 0,
};
const MAX_REPLY: usize = 255;

/// See [`builtin::Slider::REPORT`].
const OP_REPORT: u8 = builtin::Slider::REPORT as u8;
const OP_SET_LED: u8 = 0x02;
const OP_SCAN_START: u8 = 0x03;
const OP_SCAN_STOP: u8 = 0x04;
const OP_RESET: u8 = 0x10;

pub const COMMANDS: &[(u32, &str)] = &[
    (0x01, "report"),
    (0x02, "set_led"),
    (0x03, "scan_start"),
    (0x04, "scan_stop"),
    (0x09, "unknown_09"),
    (0x0A, "unknown_0a"),
    (0x10, "reset"),
    (0xF0, "get_board_info"),
];

/// How often the real slider reports.
const REPORT_EVERY: Duration = Duration::from_millis(1);

/// Takes the next complete frame off `src`, unescaped: sync, command, length, payload. `None` if
/// there is none yet, and nothing for frames that are broken.
fn decode_frame(src: &mut Vec<u8>) -> Option<Vec<u8>> {
    loop {
        match FRAMING.take_frame(src) {
            Ok(frame) => return frame,
            Err(()) => dprintf!("Slider: dropped a broken frame\n"),
        }
    }
}

/// Command and payload of a frame, as `decode_frame` returns it.
fn split(frame: &[u8]) -> Option<(u8, &[u8])> {
    let [_, cmd, _, payload @ ..] = frame else {
        return None;
    };
    Some((*cmd, payload))
}

/// The body of a frame, in `buf`.
fn frame_body<'a>(buf: &'a mut [u8; 259], cmd: u8, payload: &[u8]) -> &'a [u8] {
    let n = 3 + payload.len();
    buf[0] = FRAME_SYNC;
    buf[1] = cmd;
    buf[2] = payload.len() as u8;
    buf[3..n].copy_from_slice(payload);
    &buf[..n]
}

fn encode_frame(dest: &mut Vec<u8>, cmd: u8, payload: &[u8]) {
    let _ = FRAMING.encode_vec(frame_body(&mut [0u8; 259], cmd, payload), dest);
}

/// What the slider does when nobody says otherwise: these are not answered.
fn answers(opcode: u8) -> bool {
    !matches!(opcode, OP_SET_LED | OP_SCAN_START | 0x09 | 0x0A)
}

struct Link {
    received: Vec<u8>,
    readable: VecDeque<u8>,
    /// When the last report was made, while the scan runs.
    scanning: Option<Instant>,
}

pub struct Slider {
    commands: Dispatcher,
    mirrors: Mirrors,
    scan_active: AtomicBool,
    link: Mutex<Link>,
}

impl Slider {
    #[cfg(test)]
    pub fn new(commands: Dispatcher) -> Self {
        let link = Link { received: Vec::new(), readable: VecDeque::new(), scanning: None };
        let mirrors = Mirrors::detached(&commands);
        Self { commands, mirrors, scan_active: AtomicBool::new(false), link: Mutex::new(link) }
    }

    pub fn attach(commands: Dispatcher, device: Device) -> PluginResult<Arc<Self>> {
        let mirrors = Mirrors::new(&commands, "", &["scan", "set_led"])?;
        let framing = super::sdk_framing(FRAMING);
        mirrors.bind(
            &device,
            &[
                ("scan", MirrorSpec::serial_stream(framing, REPORT_EVERY.as_micros() as u32)),
                (
                    "set_led",
                    MirrorSpec::write_behind(framing, &[FRAME_SYNC, OP_SET_LED], &[0xFF, 0xFF]),
                ),
            ],
        )?;
        let link = Link { received: Vec::new(), readable: VecDeque::new(), scanning: None };
        let slider = Arc::new(Self {
            commands: commands.clone(),
            mirrors,
            scan_active: AtomicBool::new(false),
            link: Mutex::new(link),
        });
        follow(&commands, &slider)?;
        Ok(slider)
    }

    fn run(&self, opcode: u8, payload: &[u8], link: &mut Link) {
        let mut scan_changed = false;
        match opcode {
            OP_SCAN_START => {
                link.scanning = Some(Instant::now() - REPORT_EVERY);
                scan_changed = !self.scan_active.swap(true, Ordering::AcqRel);
            }
            OP_SCAN_STOP | OP_RESET => {
                link.scanning = None;
                scan_changed = self.scan_active.swap(false, Ordering::AcqRel);
            }
            _ => {}
        }
        let mut out = [0u8; MAX_REPLY];
        let answer =
            self.commands.dispatch(0, opcode as u32, payload, &mut out, 0, answers(opcode));
        if !answer.answered {
            dprintf!("Slider: Unhandled command {opcode:02x}\n");
        } else if answer.reply {
            let mut tx = Vec::new();
            encode_frame(&mut tx, opcode, &out[..answer.len]);
            link.readable.extend(tx);
        }
        if scan_changed {
            self.sync_mirrors();
        }
    }

    fn take_in(&self, data: &[u8], link: &mut Link) {
        link.received.extend_from_slice(data);
        while let Some(frame) = decode_frame(&mut link.received) {
            if let Some((opcode, payload)) = split(&frame) {
                self.run(opcode, payload, link);
            }
        }
    }

    /// Takes in what the game wrote, and returns what it can read now.
    #[cfg(test)]
    pub fn process(&self, data: &[u8]) -> Vec<u8> {
        let mut link = self.link.lock().unwrap();
        self.take_in(data, &mut link);
        link.readable.drain(..).collect()
    }

    /// A report, if one is due.
    fn report(&self, link: &mut Link) {
        if !link.scanning.is_some_and(|last| last.elapsed() >= REPORT_EVERY) {
            return;
        }
        link.scanning = Some(Instant::now());
        self.run(OP_REPORT, &[], link);
    }

    fn on_write_behind(&self, data: &[u8]) -> HRESULT {
        let mut link = self.link.lock().unwrap();
        link.received.extend_from_slice(data);
        while let Some(frame) = decode_frame(&mut link.received) {
            let Some((opcode, payload)) = split(&frame) else {
                continue;
            };
            let mut out = [0u8; MAX_REPLY];
            let _ = self.commands.dispatch_mirror_build(
                0,
                0,
                opcode as u32,
                payload,
                &mut out,
                0,
                answers(opcode),
            );
        }
        S_OK
    }
}

impl Mirrored for Slider {
    fn mirrors(&self) -> &Mirrors {
        &self.mirrors
    }

    fn publish(&self) {
        self.mirrors.set("set_led", &[]);
        if !self.scan_active.load(Ordering::Acquire) {
            self.mirrors.release("scan");
            return;
        }
        let mut out = [0u8; MAX_REPLY];
        let ans =
            self.commands.dispatch_mirror_build(0, 0, OP_REPORT as u32, &[], &mut out, 0, true);
        if ans.answered && ans.reply {
            let body = frame_body(&mut [0u8; 259], OP_REPORT, &out[..ans.len]).to_vec();
            self.mirrors.set("scan", &body);
        } else {
            self.mirrors.release("scan");
        }
    }

    fn recorded(&self, event: &MirrorEvent<'_>) {
        if event.write_behind {
            if let Some((opcode, payload)) = split(event.req) {
                self.mirrors.record(0, 0, opcode as u32, payload, &[], 0);
            }
        } else if event.slot_name == "scan" {
            let payload = event.reply.get(3..).unwrap_or(&[]);
            self.mirrors.record(0, 0, OP_REPORT as u32, &[], payload, 0);
        }
    }
}

impl RawDevice for Slider {
    fn on_open(&self) -> HRESULT {
        {
            let mut link = self.link.lock().unwrap();
            link.received.clear();
            link.readable.clear();
            link.scanning = None;
        }
        self.scan_active.store(false, Ordering::Release);
        self.commands.opened(0, true);
        self.sync_mirrors();
        S_OK
    }

    fn on_close(&self) {
        self.link.lock().unwrap().scanning = None;
        self.scan_active.store(false, Ordering::Release);
        self.sync_mirrors();
        self.commands.opened(0, false);
    }

    fn on_write(&self, data: &[u8]) -> HRESULT {
        self.take_in(data, &mut self.link.lock().unwrap());
        S_OK
    }

    fn on_write_behind(&self, data: &[u8]) -> HRESULT {
        Slider::on_write_behind(self, data)
    }

    fn on_read(&self, out: &mut [u8]) -> Result<usize, HRESULT> {
        let mut link = self.link.lock().unwrap();
        if link.readable.is_empty() {
            self.report(&mut link);
        }
        let n = link.readable.len().min(out.len());
        for slot in &mut out[..n] {
            *slot = link.readable.pop_front().unwrap();
        }
        Ok(n)
    }

    fn on_mirror_event(&self, event: &MirrorEvent<'_>) {
        self.recorded(event);
    }

    fn on_mirror_overflow(&self, delta: u64, total: u64) {
        self.overflowed(delta, total);
    }
}

/// A request as the game sends it, for tests.
#[cfg(test)]
pub fn request(cmd: u8, payload: &[u8]) -> Vec<u8> {
    let mut wire = Vec::new();
    encode_frame(&mut wire, cmd, payload);
    wire
}

/// The frames in `wire`, as command and payload, for tests.
#[cfg(test)]
pub fn frames(wire: &[u8]) -> Vec<(u8, Vec<u8>)> {
    let mut wire = wire.to_vec();
    std::iter::from_fn(|| decode_frame(&mut wire)).map(|f| (f[1], f[3..].to_vec())).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_survive_escapes_and_broken_ones_are_dropped() {
        let payload = [0xFF, 0xFD, 0x00, 0xFE];
        let mut wire = request(0x01, &payload);
        wire[3] ^= 0x10;
        wire.extend(request(0x01, &payload));
        assert_eq!(frames(&wire), [(0x01, payload.to_vec())]);
        // As the real slider sends it.
        assert_eq!(request(0x10, &[]), [0xFF, 0x10, 0x00, 0xF1]);
    }

    #[test]
    fn reports_only_while_scanning() {
        let t = crate::host::test::TestBus::new("", "");
        let (_, ctx) = t.plugin_with("frame", &["frame"], &[]);
        let slider = Slider::new(Dispatcher::provide(ctx, "frame", COMMANDS).unwrap());
        let (_, ctx) = t.plugin_with("handler", &[], &["frame"]);
        let commands = srs_plugin::command::Commands::new(ctx.service("frame").unwrap()).unwrap();
        commands
            .claim(|cmd| {
                if cmd.opcode == OP_REPORT as u32 {
                    cmd.reply(&[7; 32]);
                }
                srs_plugin::Flow::Stop
            })
            .unwrap();
        let mut out = [0u8; 256];
        assert_eq!(slider.on_read(&mut out), Ok(0));
        assert!(slider.process(&request(OP_SCAN_START, &[])).is_empty());
        let n = slider.on_read(&mut out).unwrap();
        assert_eq!(frames(&out[..n]), [(OP_REPORT, vec![7; 32])]);
        assert_eq!(slider.on_read(&mut out), Ok(0));
        std::thread::sleep(REPORT_EVERY);
        let n = slider.on_read(&mut out).unwrap();
        assert_eq!(frames(&out[..n]), [(OP_REPORT, vec![7; 32])]);
        let stopped = slider.process(&request(OP_SCAN_STOP, &[]));
        assert_eq!(frames(&stopped), [(OP_SCAN_STOP, vec![])]);
        std::thread::sleep(REPORT_EVERY);
        assert_eq!(slider.on_read(&mut out), Ok(0));
    }
}
