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
    board_number: [u8; 8],
    chip_number: [u8; 5],
    boot_chip_number: [u8; 5],
    fw_ver: u8,
    fw_sum: u16,
    updated: State,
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
                let chip = match self.board(cmd).bootloader {
                    true => self.boot_chip_number,
                    false => self.chip_number,
                };
                cmd.reply(&self.board_number);
                cmd.reply(&[0x0A]);
                cmd.reply(&chip);
                // Then how much it takes in at once, always 204.
                cmd.reply(&[0xFF, self.fw_ver, 204, 0]);
            }
            0xF1 => {
                // Board, UART and command errors, then the DIP switch, which is on.
                let status: &[u8] =
                    if self.board(cmd).bootloader { &[0; 3] } else { &[0, 0, 0, 1] };
                cmd.reply(status);
            }
            0xF2 => cmd.reply(&self.fw_sum.to_be_bytes()),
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
        en = "The light boards of model 15093 that the game talks to, such as the CHUNITHM billboard and air towers, emulated by srs. Light plugins get the light data from them.",
        zh = "游戏所连接的 15093 型号灯光板（例如中二节奏的看板和 AIR 塔），由 srs 模拟，并把灯光数据提供给灯光插件。",
        ja = "ゲームが接続する 15093 型のライトボード（CHUNITHM の看板やエアータワーなど）。srs がエミュレートし、ライトのデータをライトのプラグインに提供します。",
    )]
    pub struct Settings {
        #[name(en = "Board number", zh = "板号", ja = "ボード番号")]
        #[doc(
            en = "The board number reported to the game. It must match what the game expects.",
            zh = "向游戏报告的板号，须与游戏期望的一致。",
            ja = "ゲームに通知するボード番号。ゲームが期待する値と一致する必要があります。",
        )]
        #[advanced]
        board_number: String = "15093-06",
        #[name(en = "Chip number", zh = "芯片编号", ja = "チップ番号")]
        #[advanced]
        chip_number: String = "6710 ",
        #[name(en = "Chip number in boot mode", zh = "引导模式的芯片编号", ja = "ブートモードのチップ番号")]
        #[advanced]
        boot_chip_number: String = "6709 ",
        #[name(en = "Firmware version", zh = "固件版本", ja = "ファームウェアのバージョン")]
        #[advanced]
        fw_ver: u8 = 0x90,
        #[name(en = "Firmware checksum", zh = "固件校验和", ja = "ファームウェアのチェックサム")]
        #[advanced]
        fw_sum: u16 = 0xADF7,
    }
}

pub struct Led15093;

impl Emulator for Led15093 {
    const NAME: &'static str = "led15093";
    const CATEGORY: srs_plugin::Category = srs_sega::category::LIGHTS;
    const PLUGIN: &'static str = "emulate.led15093";
    type Device = builtin::Led15093;
    type Config = Settings;

    fn init(_ctx: Ctx, commands: Handlers, iface: Export, config: Settings) -> Result<()> {
        let snapshots = commands.snapshot_publisher();
        handle_state(
            commands,
            Boards {
                boards: BTreeMap::new(),
                board_number: padded(&config.board_number),
                chip_number: padded(&config.chip_number),
                boot_chip_number: padded(&config.boot_chip_number),
                fw_ver: config.fw_ver,
                fw_sum: config.fw_sum,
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
