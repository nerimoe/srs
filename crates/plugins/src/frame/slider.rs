//! The ground slider of CHUNITHM (837-15330). Once the game starts the scan, the slider keeps
//! sending how hard each cell is pressed; here a report is made whenever the game reads.

use std::collections::VecDeque;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use windows_sys::core::HRESULT;
use windows_sys::Win32::Foundation::S_OK;

use srs_plugin::builtin;
use srs_plugin::command::Dispatcher;
use srs_plugin::device::RawDevice;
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

pub struct Slider {
    commands: Dispatcher,
    link: Mutex<Link>,
}

impl Slider {
    pub fn new(commands: Dispatcher) -> Self {
        let link = Link { received: Vec::new(), readable: VecDeque::new(), scanning: None };
        Self { commands, link: Mutex::new(link) }
    }

    fn run(&self, opcode: u8, payload: &[u8], link: &mut Link) {
        match opcode {
            OP_SCAN_START => link.scanning = Some(Instant::now() - REPORT_EVERY),
            OP_SCAN_STOP | OP_RESET => link.scanning = None,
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
}

impl RawDevice for Slider {
    fn on_open(&self) -> HRESULT {
        let mut link = self.link.lock().unwrap();
        link.received.clear();
        link.readable.clear();
        link.scanning = None;
        self.commands.opened(0, true);
        S_OK
    }

    fn on_close(&self) {
        self.link.lock().unwrap().scanning = None;
        self.commands.opened(0, false);
    }

    fn on_write(&self, data: &[u8]) -> HRESULT {
        self.take_in(data, &mut self.link.lock().unwrap());
        S_OK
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
