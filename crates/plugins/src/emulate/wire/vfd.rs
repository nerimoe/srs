use std::collections::VecDeque;
use std::sync::Mutex;

use windows_sys::core::HRESULT;
use windows_sys::Win32::Foundation::S_OK;

use srs_plugin::{CommandChannel, RawDevice};
use winhook::dprintf;


const OP_WRITE_STATIC: u8 = 0x00;
const OP_CLEAR_SCREEN: u8 = 0x0C;
const OP_SET_BRIGHTNESS: u8 = 0x20;
const OP_DRAW_IMAGE: u8 = 0x2E;
const OP_WRITE_TEXT: u8 = 0x50;
const OP_GET_VERSION: u8 = 0x5B;

const MAX_BRIGHTNESS: u8 = 4;
/// Not sent by the game: it opened the port.
const OP_OPEN: u32 = 0x100;

pub const COMMANDS: &[(u32, &str)] = &[
    (OP_WRITE_STATIC as u32, "write_static"),
    (0x0B, "reset"),
    (OP_CLEAR_SCREEN as u32, "clear_screen"),
    (OP_SET_BRIGHTNESS as u32, "set_brightness"),
    (0x21, "set_screen_on"),
    (0x22, "set_h_scroll"),
    (OP_DRAW_IMAGE as u32, "draw_image"),
    (0x30, "set_cursor"),
    (0x32, "set_encoding"),
    (0x40, "set_text_wnd"),
    (0x41, "set_text_speed"),
    (OP_WRITE_TEXT as u32, "write_text"),
    (0x51, "enable_scroll"),
    (0x52, "disable_scroll"),
    (OP_GET_VERSION as u32, "get_version"),
    (0x5D, "rotate"),
    (0xA3, "create_char"),
    (0xA4, "create_char2"),
    (OP_OPEN, "open"),
];

fn is_sync(b: u8) -> bool {
    matches!(b, 0x1A | 0x1B)
}

/// Splits the next command off `data`, as opcode and arguments. There are no length fields, so
/// this has to know how many arguments each command takes.
fn next_command<'a>(data: &mut &'a [u8]) -> Option<(u8, &'a [u8])> {
    let mut opcode = OP_WRITE_STATIC; // Text without a command in front
    if is_sync(*data.first()?) {
        opcode = *data.get(1)?;
        *data = &data[2..];
    }
    let rest = *data;
    let until_sync = rest.iter().position(|b| is_sync(*b)).unwrap_or(rest.len());
    let (skip, len) = match opcode {
        0x0B | 0x51 | 0x52 => (0, 0),
        OP_CLEAR_SCREEN if until_sync == 1 && rest[0] <= MAX_BRIGHTNESS => {
            opcode = OP_SET_BRIGHTNESS;
            (0, 1)
        }
        OP_CLEAR_SCREEN => (0, 0),
        OP_GET_VERSION => (0, until_sync.min(1)),
        OP_SET_BRIGHTNESS | 0x21 | 0x32 | 0x41 | 0x5D => (0, 1),
        0x22 => (0, 2),
        0x30 => (0, 3),
        0x40 => (0, 6),
        OP_DRAW_IMAGE => match *rest {
            [_, _, y0, w1, w0, y1, ..] => {
                let lines = (y1 as usize + 1).saturating_sub(y0 as usize);
                (0, 6 + u16::from_be_bytes([w1, w0]) as usize * lines * 8)
            }
            _ => (0, rest.len()),
        },
        OP_WRITE_TEXT => (1, rest.first().map_or(0, |n| *n as usize)),
        0xA3 => (0, 33),
        0xA4 => (0, 18),
        _ => (0, until_sync),
    };
    let skip = skip.min(rest.len());
    let (args, rest) = rest[skip..].split_at(len.min(rest.len() - skip));
    *data = rest;
    Some((opcode, args))
}

pub struct Display {
    channel: CommandChannel,
    received: Mutex<Vec<u8>>,
    readable: Mutex<VecDeque<u8>>,
}

impl Display {
    pub fn new(channel: CommandChannel) -> Self {
        Self {
            channel,
            received: Mutex::new(Vec::new()),
            readable: Mutex::new(VecDeque::new()),
        }
    }

    pub fn opened(&self) {
        self.channel.dispatch_into(0, OP_OPEN, &[], &mut [], 0, true);
    }

    pub fn process(&self, received: &mut Vec<u8>) -> Vec<u8> {
        let received = std::mem::take(received);
        let (mut rest, mut tx) = (&received[..], Vec::new());
        let mut out = [0u8; 256];
        while let Some((opcode, args)) = next_command(&mut rest) {
            let res = self.channel.dispatch_into(0, opcode as u32, args, &mut out, 0, true);
            if !res.handled {
                dprintf!("VFD: Unknown command 0x{opcode:02x}\n");
            } else if res.reply {
                tx.extend_from_slice(&out[..res.out_len]);
            }
        }
        tx
    }
}

impl RawDevice for Display {
    fn on_open(&self) -> HRESULT {
        self.received.lock().unwrap().clear();
        self.readable.lock().unwrap().clear();
        self.opened();
        S_OK
    }

    fn on_write(&self, data: &[u8]) -> HRESULT {
        let tx = {
            let mut received = self.received.lock().unwrap();
            received.extend_from_slice(data);
            self.process(&mut received)
        };
        if !tx.is_empty() {
            self.readable.lock().unwrap().extend(tx);
        }
        S_OK
    }

    fn on_read(&self, out: &mut [u8]) -> Result<usize, HRESULT> {
        let mut readable = self.readable.lock().unwrap();
        let n = readable.len().min(out.len());
        for slot in &mut out[..n] {
            *slot = readable.pop_front().unwrap();
        }
        Ok(n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(mut data: &[u8]) -> Vec<(u8, &[u8])> {
        std::iter::from_fn(|| next_command(&mut data)).collect()
    }

    #[test]
    fn splits_commands_by_their_argument_length() {
        let stream = b"\x1B\x0B\x1B\x0C\x1B\x50\x03a\x1Bb\x1B\x0C\x02\x1B\x5B\x01hi\x1A\x30\x00\x10\x02";
        let expected: [(u8, &[u8]); 7] = [
            (0x0B, b""),
            (0x0C, b""),
            (0x50, b"a\x1Bb"),
            (0x20, b"\x02"),
            (0x5B, b"\x01"),
            (0x00, b"hi"),
            (0x30, b"\x00\x10\x02"),
        ];
        assert_eq!(parse(stream), expected);
    }

    #[test]
    fn images_are_skipped_and_truncated_input_is_harmless() {
        let image = [&[0x1B, 0x2E, 0, 0, 1, 0, 2, 1][..], &[0x1B; 16], &[0x1B, 0x51]].concat();
        let commands = parse(&image);
        assert_eq!((commands.len(), commands[0].1.len(), commands[1].0), (2, 22, 0x51));
        for opcode in 0..=255 {
            for len in 0..8 {
                parse(&[&[0x1B, opcode][..], &[7; 8][..len]].concat());
            }
        }
    }
}
