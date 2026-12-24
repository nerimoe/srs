//! The 837-15093 LED boards of CHUNITHM: the lights of the billboard and the air towers.

use std::collections::BTreeMap;

use srs_plugin::command::{Handlers, Request};
use srs_plugin::{config, Ctx, Export, Flow, MergeMode, Result, State};
use srs_sega as builtin;

use super::{handle_state, Emulator};

/// The most LEDs a board drives.
const NLEDS: usize = 66;

struct Board {
    leds: [[u8; 3]; NLEDS],
    /// After `set_disable_response`.
    quiet: bool,
    bootloader: bool,
}

impl Default for Board {
    fn default() -> Self {
        Self { leds: [[0; 3]; NLEDS], quiet: false, bootloader: false }
    }
}

struct Boards {
    /// By unit.
    boards: BTreeMap<u32, Board>,
    /// What the plugin of the game says its board is, see [`Identity`].
    said: State,
    updated: State,
}

/// What a board says it is. Games do not take every board: ONGEKI calls the firmware of the
/// board of CHUNITHM out of date. The plugin of a game says which one its cabinet has, in the
/// state `board` of `led15093`: `<board>\t<chip>\t<chip in boot mode>\t<firmware version>\t
/// <firmware checksum>`, the last two in hex.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Identity {
    board_number: [u8; 8],
    chip_number: [u8; 5],
    boot_chip_number: [u8; 5],
    fw_ver: u8,
    fw_sum: u16,
}

impl Identity {
    /// The one of CHUNITHM, where no game says another.
    const USUAL: &'static str = "15093-06\t6710 \t6709 \t90\tADF7";

    fn parse(text: &str) -> Option<Self> {
        let mut fields = text.split('\t');
        Some(Self {
            board_number: padded(fields.next()?),
            chip_number: padded(fields.next()?),
            boot_chip_number: padded(fields.next()?),
            fw_ver: u8::from_str_radix(fields.next()?, 16).ok()?,
            fw_sum: u16::from_str_radix(fields.next()?, 16).ok()?,
        })
    }
}

/// `text` as `N` bytes, filled up with spaces.
fn padded<const N: usize>(text: &str) -> [u8; N] {
    let mut out = [b' '; N];
    for (dst, src) in out.iter_mut().zip(text.bytes()) {
        *dst = src;
    }
    out
}

impl Boards {
    fn identity(&self) -> Identity {
        let said =
            self.said.value(|text| text.and_then(|t| Identity::parse(&String::from_utf8_lossy(t))));
        said.or_else(|| Identity::parse(Identity::USUAL)).expect("the usual board is one")
    }

    fn board(&mut self, cmd: &Request) -> &mut Board {
        self.boards.entry(cmd.unit).or_default()
    }

    /// Takes the colors of as many LEDs as there are in the command.
    fn store(&mut self, cmd: &Request) {
        let board = self.board(cmd);
        for (led, rgb) in board.leds.iter_mut().zip(cmd.data.as_chunks::<3>().0) {
            *led = *rgb;
        }
    }

    fn show(&mut self, cmd: &Request, count: usize) {
        let leds = self.board(cmd).leds;
        let count = count.min(NLEDS);
        self.updated.set(&[&[cmd.unit as u8], leds[..count].as_flattened()].concat());
    }

    fn handle(&mut self, cmd: &mut Request) -> Flow {
        match cmd.opcode {
            0x10 => {
                let board = self.board(cmd);
                board.bootloader = false;
                board.quiet = false;
            }
            0x11 => {
                let count = match cmd.data {
                    [low, high, ..] => u16::from_le_bytes([*low, *high]),
                    _ => 0,
                };
                cmd.reply(&count.to_be_bytes());
            }
            0x14 => {
                let board = self.board(cmd);
                if let Some(&quiet) = cmd.data.first() {
                    board.quiet = quiet != 0;
                }
                let quiet = board.quiet as u8;
                cmd.reply(&[quiet]);
            }
            0x18 | 0x19 | 0x3F | 0x84 | 0x85 | 0xFE => {}
            0x80 => self.show(cmd, NLEDS),
            0x81 => self.store(cmd),
            // The fade ends at the new colors, so those are shown.
            0x82 | 0x83 => {
                self.store(cmd);
                self.show(cmd, cmd.data.len() / 3);
            }
            0x86 => {
                let count = cmd.data.first().copied().unwrap_or(0);
                cmd.reply(&[count, 0]);
            }
            0xF0 => {
                let is = self.identity();
                let chip = match self.board(cmd).bootloader {
                    true => is.boot_chip_number,
                    false => is.chip_number,
                };
                cmd.reply(&is.board_number);
                cmd.reply(&[0x0A]);
                cmd.reply(&chip);
                // Then how much it takes in at once, always 204.
                cmd.reply(&[0xFF, is.fw_ver, 204, 0]);
            }
            0xF1 => {
                // Board, UART and command errors, then the DIP switch, which is on.
                let status: &[u8] =
                    if self.board(cmd).bootloader { &[0; 3] } else { &[0, 0, 0, 1] };
                cmd.reply(status);
            }
            0xF2 => cmd.reply(&self.identity().fw_sum.to_be_bytes()),
            0xF3 => {
                let bootloader = self.board(cmd).bootloader;
                cmd.reply(if bootloader { &[0, 1, 1] } else { &[1, 1, 4] });
            }
            0xFD => {
                self.board(cmd).bootloader = true;
                cmd.reply(&[1]);
            }
            _ => return Flow::Continue,
        }
        cmd.keep();
        Flow::Stop
    }
}

config! {
    #[name(en = "Light boards 15093 (emulated)", zh = "灯光板 15093（模拟）", ja = "ライトボード 15093（エミュレート）")]
    #[doc(
        en = "The light boards of model 15093 that the game talks to, emulated by srs. Used by CHUNITHM, which has two (billboard and air towers), and ONGEKI, which has one. Light plugins get the light data from them.",
        zh = "游戏所连接的 15093 型号灯光板，由 srs 模拟，中二节奏（两块，看板和 AIR 塔）和音击（一块）使用，并把灯光数据提供给灯光插件。",
        ja = "ゲームが接続する 15093 型のライトボード。CHUNITHM（2 枚、看板とエアータワー）とオンゲキ（1 枚）が使います。srs がエミュレートし、ライトのデータをライトのプラグインに提供します。",
    )]
    pub struct Settings {}
}

pub struct Led15093;

impl Emulator for Led15093 {
    const NAME: &'static str = "led15093";
    const CATEGORY: srs_plugin::Category = srs_sega::category::LIGHTS;
    const PLUGIN: &'static str = "emulate.led15093";
    type Device = builtin::Led15093;
    type Config = Settings;

    fn init(_ctx: Ctx, commands: Handlers, iface: Export, _: Settings) -> Result<()> {
        let snapshots = commands.snapshot_publisher();
        handle_state(
            commands,
            Boards {
                boards: BTreeMap::new(),
                said: iface.state("board", MergeMode::Highest)?,
                updated: iface.state("led15093.updated", MergeMode::Latest)?,
            },
            Boards::handle,
        )?;
        snapshots.publish();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use crate::frame::led15093::{answer, request, Board};

    use super::*;
    use crate::emulate::test::Rig;

    #[test]
    fn tells_what_it_is_like_segatools_does() {
        let rig = Rig::new("led15093", "", "SDHD", |ch| Board::new(ch, 0));
        let reply = answer(&mut rig.device.process(&mut request(2, 0xF0, &[])));
        let info = &reply[7..];
        assert_eq!(info, b"15093-06\n6710 \xFF\x90\xCC\x00");
        let reply = answer(&mut rig.device.process(&mut request(2, 0xF2, &[])));
        assert_eq!(reply[7..9], [0xAD, 0xF7]);
        let reply = answer(&mut rig.device.process(&mut request(2, 0x11, &[0x34, 0x12])));
        assert_eq!(reply[7..9], [0x12, 0x34]);
    }

    #[test]
    fn the_board_is_the_one_that_the_game_says_its_cabinet_has() {
        let rig = Rig::new("led15093", "", "SDDT", |ch| Board::new(ch, 0));
        let said = rig.service("led15093").state("board").unwrap();
        said.set(b"15093-06\t6710A\t6709 \tA0\tAA53");
        let reply = answer(&mut rig.device.process(&mut request(2, 0xF0, &[])));
        assert_eq!(&reply[7..], b"15093-06\n6710A\xFF\xA0\xCC\x00");
        let reply = answer(&mut rig.device.process(&mut request(2, 0xF2, &[])));
        assert_eq!(reply[7..9], [0xAA, 0x53]);
        // What is no board is not taken for one.
        said.set(b"15093-06");
        let reply = answer(&mut rig.device.process(&mut request(2, 0xF2, &[])));
        assert_eq!(reply[7..9], [0xAD, 0xF7]);
    }

    #[test]
    fn lights_reach_plugins_with_the_board() {
        let rig = Rig::new("led15093", "", "SDHD", |ch| [0, 1].map(|i| Board::new(ch.clone(), i)));
        let log = rig.record("led15093", &["led15093.updated"]);
        rig.device[1].process(&mut request(2, 0x82, &[1, 2, 3, 4, 5, 6]));
        rig.device[0].process(&mut request(2, 0x81, &[9, 9, 9]));
        rig.device[0].process(&mut request(2, 0x80, &[]));
        let events = rig.recorded(&log);
        assert_eq!(events[0].1, [1, 1, 2, 3, 4, 5, 6]);
        assert_eq!(events[1].1[..4], [0, 9, 9, 9]);
        assert_eq!(events[1].1.len(), 1 + NLEDS * 3);
    }
}
