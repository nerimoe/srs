//! The ground slider of CHUNITHM (837-15330). Once the game starts the scan, the slider keeps
//! sending how hard each cell is pressed; here a report is made whenever the game reads.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use windows_sys::core::HRESULT;
use windows_sys::Win32::Foundation::S_OK;

use srs_plugin::builtin;
use srs_plugin::command::Dispatcher;
use srs_plugin::device::{Device, MirrorEvent, MirrorSpec, RawDevice, WireCodec};
use srs_plugin::{Result as PluginResult, State};
use winhook::dprintf;

const FRAME_SYNC: u8 = 0xFF;
const FRAME_ESC: u8 = 0xFD;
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
        let start = src.iter().position(|&b| b == FRAME_SYNC)?;
        src.drain(..start);
        let mut out = vec![FRAME_SYNC];
        let mut escape = false;
        let mut end = None;
        for (idx, &byte) in src.iter().enumerate().skip(1) {
            if byte == FRAME_SYNC {
                end = Some((idx, false));
                break;
            } else if byte == FRAME_ESC {
                escape = true;
                continue;
            }
            out.push(if escape { byte.wrapping_add(1) } else { byte });
            escape = false;
            if out.len() >= 3 && out.len() == out[2] as usize + 4 {
                end = Some((idx + 1, true));
                break;
            }
        }
        let (consumed, complete) = end?;
        src.drain(..consumed);
        if complete && out.iter().fold(0u8, |sum, &b| sum.wrapping_add(b)) == 0 {
            out.pop();
            return Some(out);
        }
        dprintf!("Slider: dropped a broken frame\n");
    }
}

fn encode_frame(dest: &mut Vec<u8>, cmd: u8, payload: &[u8]) {
    dest.push(FRAME_SYNC);
    let mut sum = FRAME_SYNC;
    for &byte in [cmd, payload.len() as u8].iter().chain(payload) {
        sum = sum.wrapping_add(byte);
        push_escaped(dest, byte);
    }
    push_escaped(dest, sum.wrapping_neg());
}

fn push_escaped(dest: &mut Vec<u8>, byte: u8) {
    if byte == FRAME_SYNC || byte == FRAME_ESC {
        dest.push(FRAME_ESC);
        dest.push(byte.wrapping_sub(1));
    } else {
        dest.push(byte);
    }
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

struct SliderMirrors {
    scan: State,
    set_led: State,
}

pub struct Slider {
    commands: Dispatcher,
    mirrors: Option<SliderMirrors>,
    snapshot_enabled: AtomicBool,
    scan_active: AtomicBool,
    link: Mutex<Link>,
}

/// Claimable slider raw device backed by a shared [`Slider`].
pub struct RawSlider(Arc<Slider>);

impl RawDevice for RawSlider {
    fn on_open(&self) -> HRESULT {
        self.0.on_open()
    }
    fn on_close(&self) {
        self.0.on_close()
    }
    fn on_write(&self, data: &[u8]) -> HRESULT {
        self.0.on_write(data)
    }
    fn on_write_behind(&self, data: &[u8]) -> HRESULT {
        self.0.on_write_behind(data)
    }
    fn on_read(&self, out: &mut [u8]) -> Result<usize, HRESULT> {
        self.0.on_read(out)
    }
    fn on_mirror_event(&self, event: &MirrorEvent<'_>) {
        self.0.on_mirror_event(event);
    }
    fn on_mirror_overflow(&self, delta: u64, total: u64) {
        self.0.on_mirror_overflow(delta, total);
    }
}

impl Slider {
    #[cfg(test)]
    pub fn new(commands: Dispatcher) -> Self {
        let link = Link { received: Vec::new(), readable: VecDeque::new(), scanning: None };
        Self {
            commands,
            mirrors: None,
            snapshot_enabled: AtomicBool::new(false),
            scan_active: AtomicBool::new(false),
            link: Mutex::new(link),
        }
    }

    pub fn attach(commands: Dispatcher, device: Device) -> PluginResult<RawSlider> {
        let scan = commands.answer_state("scan")?;
        let set_led = commands.answer_state("set_led")?;
        device.mirror(
            "scan",
            &MirrorSpec::serial_stream(WireCodec::Slider, REPORT_EVERY.as_micros() as u32),
            &scan,
        )?;
        device.mirror(
            "set_led",
            &MirrorSpec::write_behind(WireCodec::Slider, &[FRAME_SYNC, OP_SET_LED], &[0xFF, 0xFF]),
            &set_led,
        )?;
        let link = Link { received: Vec::new(), readable: VecDeque::new(), scanning: None };
        let slider = Arc::new(Self {
            commands,
            mirrors: Some(SliderMirrors { scan, set_led }),
            snapshot_enabled: AtomicBool::new(false),
            scan_active: AtomicBool::new(false),
            link: Mutex::new(link),
        });
        let watcher = Arc::downgrade(&slider);
        commands.on_snapshot(move |enabled| {
            if let Some(s) = watcher.upgrade() {
                s.on_snapshot(enabled);
            }
        })?;
        Ok(RawSlider(slider))
    }

    fn on_snapshot(&self, enabled: bool) {
        self.snapshot_enabled.store(enabled, Ordering::Release);
        self.sync_mirrors();
    }

    fn sync_mirrors(&self) {
        let Some(m) = &self.mirrors else {
            return;
        };
        if !self.snapshot_enabled.load(Ordering::Acquire) {
            m.scan.release();
            m.set_led.release();
            return;
        }
        m.set_led.set(&[]);
        if !self.scan_active.load(Ordering::Acquire) {
            m.scan.release();
            return;
        }
        let mut out = [0u8; MAX_REPLY];
        let ans =
            self.commands.dispatch_mirror_build(0, 0, OP_REPORT as u32, &[], &mut out, 0, true);
        if ans.answered && ans.reply {
            let mut body = Vec::with_capacity(3 + ans.len);
            body.extend_from_slice(&[FRAME_SYNC, OP_REPORT, ans.len as u8]);
            body.extend_from_slice(&out[..ans.len]);
            m.scan.set(&body);
        } else {
            m.scan.release();
        }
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
            self.run(frame[1], &frame[3..], link);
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
            let (opcode, payload) = (frame[1], &frame[3..]);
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

    fn on_mirror_event(&self, event: &MirrorEvent<'_>) {
        if event.write_behind {
            let opcode = event.req.get(1).copied().unwrap_or(OP_SET_LED) as u32;
            let payload = event.req.get(3..).unwrap_or(&[]);
            self.commands.record_mirrored(0, 0, opcode, payload, &[], 0);
        } else if event.slot_name == "scan" {
            let payload = event.reply.get(3..).unwrap_or(&[]);
            self.commands.record_mirrored(0, 0, OP_REPORT as u32, &[], payload, 0);
        }
    }

    fn on_mirror_overflow(&self, delta: u64, total: u64) {
        self.commands.record_mirror_overflow(delta, total);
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
        Slider::on_mirror_event(self, event);
    }

    fn on_mirror_overflow(&self, delta: u64, total: u64) {
        Slider::on_mirror_overflow(self, delta, total);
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
