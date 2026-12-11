use srs_plugin::builtin::VfdState;
use srs_plugin::{CommandChannel, Event, Export, Flow, Host, Request, Result};

use super::{handle_state, wire, Emulator};

const ENC_SHIFT_JIS: u8 = 2;
const OP_OPEN: u32 = 0x100;

struct Display {
    vfd: VfdState,
    state_changed: Event,
    text_written: Event,
    image_drawn: Event,
}

fn initial() -> VfdState {
    VfdState {
        encoding: ENC_SHIFT_JIS,
        ..VfdState::default()
    }
}

impl Display {
    fn change(&mut self, f: impl FnOnce(&mut VfdState)) {
        f(&mut self.vfd);
        self.state_changed.publish(self.vfd.as_bytes());
    }

    fn write_text(&mut self, cmd: &mut Request) {
        if self.text_written.has_subscribers() {
            self.text_written.publish(&[self.vfd.as_bytes(), cmd.data].concat());
        }
    }

    fn handle(&mut self, cmd: &mut Request) -> Flow {
        match cmd.opcode {
            // Lets subscribers draw the initial state.
            OP_OPEN => self.change(|_| {}),
            0x0B => self.change(|vfd| *vfd = initial()),
            0x0C => self.change(|vfd| vfd.clear_seq = vfd.clear_seq.wrapping_add(1)),
            0x20 => {
                if let [value] = *cmd.data {
                    self.change(|vfd| vfd.brightness = value);
                }
            }
            0x21 => {
                if let [value] = *cmd.data {
                    self.change(|vfd| vfd.screen_on = value);
                }
            }
            0x22 => {
                if let [x1, x0] = *cmd.data {
                    self.change(|vfd| vfd.h_scroll = u16::from_be_bytes([x1, x0]));
                }
            }
            // Request: x (be16), first line, width (be16), last line, pixels.
            0x2E => self.image_drawn.publish(cmd.data),
            0x30 => {
                if let [x1, x0, y] = *cmd.data {
                    self.change(|vfd| {
                        vfd.cursor_x = u16::from_be_bytes([x1, x0]);
                        vfd.cursor_y = y;
                    });
                }
            }
            0x32 => {
                if let [value] = *cmd.data {
                    self.change(|vfd| vfd.encoding = value);
                }
            }
            // Request: x (be16), y, width (be16), height.
            0x40 => {
                if let [x1, x0, y, w1, w0, h] = *cmd.data {
                    self.change(|vfd| {
                        vfd.wnd_x0 = u16::from_be_bytes([x1, x0]);
                        vfd.wnd_y0 = y;
                        vfd.wnd_x1 = vfd.wnd_x0.wrapping_add(u16::from_be_bytes([w1, w0]));
                        vfd.wnd_y1 = y.wrapping_add(h);
                    });
                }
            }
            0x41 => {
                if let [value] = *cmd.data {
                    self.change(|vfd| vfd.text_speed = value);
                }
            }
            0x00 | 0x50 => self.write_text(cmd),
            0x51 => self.change(|vfd| vfd.scroll_enabled = 1),
            0x52 => self.change(|vfd| vfd.scroll_enabled = 0),
            0x5B => cmd.reply(b"01.20\x01"),
            0x5D => {
                if let [value] = *cmd.data {
                    self.change(|vfd| vfd.rotate = value);
                }
            }
            0xA3 | 0xA4 => {}
            _ => return Flow::Continue,
        }
        Flow::Stop
    }
}

pub struct Vfd;

impl Emulator for Vfd {
    const NAME: &'static str = "vfd";
    const PLUGIN: &'static str = "emulate.vfd";
    const COMMANDS: &'static [(u32, &'static str)] = wire::vfd::COMMANDS;
    type Config = ();
    type Raw = wire::vfd::Display;

    fn raw(commands: CommandChannel, _unit: u32) -> wire::vfd::Display {
        wire::vfd::Display::new(commands)
    }

    fn init(host: Host, commands: CommandChannel, svc: Export, config: ()) -> Result<()> {
        init(host, commands, svc, config)
    }
}

fn init(
    _host: Host,
    device: CommandChannel,
    iface: Export,
    (): (),
) -> Result<()> {
    handle_state(
        device,
        Display {
            vfd: initial(),
            state_changed: iface.event("vfd.state.changed")?,
            text_written: iface.event("vfd.text.written")?,
            image_drawn: iface.event("vfd.image.drawn")?,
        },
        Display::handle,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::emulate::test::Rig;

    #[test]
    fn text_event_carries_the_state() {
        let rig = Rig::new("vfd", "", "SDEZ", |ch| {
            crate::emulate::wire::vfd::Display::new(ch)
        });
        let log = rig.record("vfd", &["vfd.text.written"]);
        let reply = rig.device.process(&mut b"\x1B\x41\x09\x1B\x50\x02hi\x1B\x5B\x01".to_vec());
        assert_eq!(reply, b"01.20\x01");
        let events = rig.recorded(&log);
        let (state, text) = VfdState::split_from(&events[0].1).unwrap();
        assert_eq!((state.text_speed, text), (9, &b"hi"[..]));
    }
}
