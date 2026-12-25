//! Built-in `real.io4`: an I/O board that is plugged into this PC, an IO4 or one that works like
//! it, as one more source of the board that the game sees (`io4`).
//!
//! The game keeps talking to `emulate.io4`, and never opens the real board. This plugin reads the
//! reports of the board and sets what they say on `io4`, each switch, ADC and spinner as the state
//! it is, next to the keyboard and other plugins: all of them work together, and what the board
//! says can be told apart from the rest (see `Ignore` of the bus). What the game sets on its
//! board, such as the lights, goes on to the real one.
//!
//! The board may come and go while srs runs. It is a source only while it is there, so what it
//! pressed is let go of when it goes.
//!
//! Not to be mixed up with `io4 = false` in `[devices]`, which has the game talk to the real
//! board itself, without srs in between.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use srs_plugin::device::Real;
use srs_plugin::{config, Ctx, Plugin, Registrar, Result, State};
use srs_sega::{Adc, Button, Io4};

use super::hid::{self, Hid};

pub fn register(reg: &mut Registrar<'_>) {
    srs_plugin::plugin::register::<RealIo4>(reg);
}

const VID: u16 = 0x0CA3;
const PID: u16 = 0x0021;
const REPORT_LEN: usize = 64;
const IN_REPORT_ID: u8 = 0x01;
const OUT_REPORT_ID: u8 = 0x10;
/// Under which the board is a source of each state.
const LABEL: &str = "board";
/// How often it is looked for while it is not there.
const LOOK: Duration = Duration::from_secs(1);
/// How long a read waits before it looks whether to stop.
const READ_MS: u32 = 100;

/// What the game sets on its board, by the state that `emulate.io4` tells it with, and the
/// command of the board that sets it.
const OUTPUTS: [(&str, u8); 3] =
    [("io4.gpio.changed", 0x04), ("io4.pwm.changed", 0x05), ("io4.unique.changed", 0x41)];

config! {
    #[name(en = "Input from a real IO4", zh = "实体 IO4 输入", ja = "実機 IO4 の入力")]
    #[doc(
        en = "Reads an IO4, or a compatible one, connected to this PC and passes its inputs to the emulated IO4, where they are merged with those of the keyboard and other plugins. The game's lights are output to the real board. Hot-plugging is supported.
              It is used unless [real] says otherwise. io4 must stay on in [devices].",
        zh = "读取连接本机的 IO4 或兼容板，把它的输入交给模拟的 IO4，与键盘等插件的输入合并后送给游戏；游戏的灯光同时输出到实体板。支持热插拔。
              默认使用，可在 [real] 中关闭。[devices] 中的 io4 须保持开启。",
        ja = "この PC に接続した IO4 または互換ボードを読み取り、その入力をエミュレートした IO4 に渡します。入力はキーボードなどのプラグインの入力と統合されてゲームに届き、ゲームのライトは実機ボードに出力されます。ホットプラグに対応しています。
              既定で使います。[real] でオフにできます。[devices] の io4 は有効のままにします。",
    )]
    pub struct Settings {}
}

/// What a report says, as far as it is passed on.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Report {
    adcs: [u16; 8],
    spinners: [u16; 4],
    /// How many coins each chute has counted.
    coins: [u8; 2],
    /// As the board has them: those of [`Inputs::active_low`] are 0 while pressed.
    switches: [u16; 2],
    unique: [u8; 29],
}

impl Report {
    fn parse(report: &[u8]) -> Option<Self> {
        let report: &[u8; REPORT_LEN] = report.try_into().ok()?;
        if report[0] != IN_REPORT_ID {
            return None;
        }
        let word = |at: usize| u16::from_le_bytes([report[at], report[at + 1]]);
        Some(Self {
            adcs: std::array::from_fn(|i| word(1 + i * 2)),
            spinners: std::array::from_fn(|i| word(17 + i * 2)),
            coins: [25, 27].map(|at| (word(at) >> 8) as u8),
            switches: [word(29), word(31)],
            unique: report[35..].try_into().unwrap(),
        })
    }
}

/// The states of `io4` that the board is a source of, for as long as it is there: with this, all
/// that it set is let go of.
struct Inputs {
    switches: [[Button; 16]; 2],
    adcs: [Adc; 8],
    spinners: [Adc; 4],
    unique: State,
    coin: State,
    /// Which switches the game says are 0 while pressed.
    active_low: State,
    /// What the board said last, and which switches were pressed then.
    last: Option<(Report, [u16; 2])>,
}

impl Inputs {
    fn new(io4: &Io4) -> Result<Self> {
        let open = |name: String| io4.interface.state_as(&name, LABEL);
        let switches = [0, 1].map(|group| {
            std::array::from_fn(|bit| open(format!("switch.{group}.{bit}")).map(Button))
        });
        let [a, b] = switches.map(|group: [Result<Button>; 16]| {
            group.into_iter().collect::<Result<Vec<_>>>().map(|g| g.try_into().ok().unwrap())
        });
        let channels = |name: &str, n: usize| {
            (0..n).map(|i| open(format!("{name}.{i}")).map(Adc)).collect::<Result<Vec<_>>>()
        };
        Ok(Self {
            switches: [a?, b?],
            adcs: channels("adc", 8)?.try_into().ok().unwrap(),
            spinners: channels("spinner", 4)?.try_into().ok().unwrap(),
            unique: open("unique".into())?,
            coin: open("coin.add".into())?,
            active_low: io4.interface.state("active_low")?,
            last: None,
        })
    }

    /// The switches of `report` that are pressed. `io4` takes them so, and turns those that are
    /// low while pressed back around for the game.
    fn pressed(&self, report: &Report) -> [u16; 2] {
        let low = self.active_low.value(|data| match data {
            Some(&[a, b, c, d]) => [u16::from_le_bytes([a, b]), u16::from_le_bytes([c, d])],
            _ => [0, 0],
        });
        [report.switches[0] ^ low[0], report.switches[1] ^ low[1]]
    }

    /// Passes on what changed since the last report.
    fn report(&mut self, now: Report) {
        let pressed = self.pressed(&now);
        let last = self.last.replace((now, pressed));
        let (was, was_pressed) = last.unzip();
        for (group, buttons) in self.switches.iter().enumerate() {
            let changed = was_pressed.map_or(u16::MAX, |was| was[group] ^ pressed[group]);
            for (bit, button) in buttons.iter().enumerate() {
                if changed & (1 << bit) != 0 {
                    button.set(pressed[group] & (1 << bit) != 0);
                }
            }
        }
        for (i, adc) in self.adcs.iter().enumerate() {
            if was.is_none_or(|was| was.adcs[i] != now.adcs[i]) {
                adc.set(now.adcs[i]);
            }
        }
        for (i, spinner) in self.spinners.iter().enumerate() {
            if was.is_none_or(|was| was.spinners[i] != now.spinners[i]) {
                spinner.set(now.spinners[i]);
            }
        }
        if was.is_none_or(|was| was.unique != now.unique) {
            self.unique.set(&now.unique);
        }
        // The coins it had counted before it was there are not new.
        if let Some(was) = was {
            for chute in 0..2u8 {
                let at = usize::from(chute);
                let added = now.coins[at].wrapping_sub(was.coins[at]);
                if added > 0 {
                    self.coin.set(&[chute, added, 0]);
                }
            }
        }
    }

    /// The game says anew which switches are low while pressed: what the board said last means
    /// something else now.
    fn turned(&mut self) {
        if let Some((report, _)) = self.last {
            self.report(report);
        }
    }
}

/// What the game sets on its board, for the real one.
#[derive(Default)]
struct Outputs {
    board: Mutex<Option<Arc<Hid>>>,
    /// What each of [`OUTPUTS`] was set to last, for a board that comes later.
    last: Mutex<[Option<Vec<u8>>; OUTPUTS.len()]>,
}

/// The report that has the board do `command` with `data`.
fn out_report(command: u8, data: &[u8]) -> [u8; REPORT_LEN] {
    let mut report = [0u8; REPORT_LEN];
    report[0] = OUT_REPORT_ID;
    report[1] = command;
    let n = data.len().min(REPORT_LEN - 2);
    report[2..2 + n].copy_from_slice(&data[..n]);
    report
}

impl Outputs {
    fn set(&self, which: usize, data: &[u8]) {
        self.last.lock().unwrap()[which] = Some(data.to_vec());
        let board = self.board.lock().unwrap().clone();
        if let Some(board) = board {
            // A board that is gone is found out by the read.
            let _ = board.write(&out_report(OUTPUTS[which].1, data));
        }
    }

    /// `board` is there: it gets what the game has set so far.
    fn came(&self, board: &Arc<Hid>) {
        *self.board.lock().unwrap() = Some(board.clone());
        let last = self.last.lock().unwrap().clone();
        for (which, data) in last.iter().enumerate() {
            if let Some(data) = data {
                let _ = board.write(&out_report(OUTPUTS[which].1, data));
            }
        }
    }

    fn gone(&self) {
        *self.board.lock().unwrap() = None;
    }
}

pub struct RealIo4;

impl Plugin for RealIo4 {
    const NAME: &'static str = "real.io4";
    const CATEGORY: srs_plugin::Category = srs_sega::category::INPUT;
    type Config = Settings;
    type Uses = (Io4, Real);

    fn start(ctx: Ctx, _: Settings, (io4, real): Self::Uses) -> Result<Self> {
        // Whether the user has the board of the cabinet as a real one, see `[real]`.
        let _ = real.speaks(&["io4"])?;
        let wanted = Arc::new(AtomicBool::new(false));
        let known = wanted.clone();
        let learn = move || known.store(!real.attached("io4").is_empty(), Ordering::Release);
        learn();
        real.on_attached(learn)?;

        let inputs: Arc<Mutex<Option<Inputs>>> = Arc::default();
        let turned = inputs.clone();
        io4.interface.state("active_low")?.subscribe(false, move |_| {
            if let Some(inputs) = turned.lock().unwrap().as_mut() {
                inputs.turned();
            }
        })?;

        let outputs = Arc::new(Outputs::default());
        for (which, (state, _)) in OUTPUTS.into_iter().enumerate() {
            let outputs = outputs.clone();
            io4.interface.state(state)?.subscribe(false, move |u| {
                if let Some(data) = u.data {
                    outputs.set(which, data);
                }
            })?;
        }

        ctx.spawn("board", move |stop| {
            // Said once, not each time it is looked for.
            let mut failed = String::new();
            while !stop.is_set() {
                let board = match hid::find(VID, PID, REPORT_LEN) {
                    Ok(Some(board)) if wanted.load(Ordering::Acquire) => Arc::new(board),
                    // Not looked at while the user does not want it.
                    Ok(_) if !wanted.load(Ordering::Acquire) => {
                        if !stop.sleep(LOOK) {
                            break;
                        }
                        continue;
                    }
                    found => {
                        let why = found.err().map(|e| e.to_string()).unwrap_or_default();
                        if !why.is_empty() && why != failed {
                            ctx.log(format!("cannot open the board: {why}"));
                        }
                        failed = why;
                        if !stop.sleep(LOOK) {
                            break;
                        }
                        continue;
                    }
                };
                failed.clear();
                match Inputs::new(&io4) {
                    Ok(new) => *inputs.lock().unwrap() = Some(new),
                    Err(e) => {
                        ctx.log(format!("cannot press the buttons of the game: {}", e.0));
                        return;
                    }
                }
                ctx.log(format!("the board is there: {}", board.path));
                outputs.came(&board);
                let ended = board.reader().and_then(|mut reader| loop {
                    if stop.is_set() || !wanted.load(Ordering::Acquire) {
                        break Ok(());
                    }
                    if let Some(report) = reader.next(READ_MS)?.and_then(Report::parse) {
                        if let Some(inputs) = inputs.lock().unwrap().as_mut() {
                            inputs.report(report);
                        }
                    }
                });
                outputs.gone();
                *inputs.lock().unwrap() = None;
                if let Err(e) = ended {
                    ctx.log(format!("the board is gone: {e}"));
                    stop.sleep(LOOK);
                }
            }
        })?;
        Ok(Self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::emulate::test::Rig;
    use crate::frame::Io4Board;

    /// What a board sends: `switches` as it has them, the coins that each chute has counted.
    fn report(switches: [u16; 2], coins: [u8; 2], adc0: u16) -> Report {
        let mut bytes = [0u8; REPORT_LEN];
        bytes[0] = IN_REPORT_ID;
        bytes[1..3].copy_from_slice(&adc0.to_le_bytes());
        for i in 0..2 {
            bytes[25 + i * 2..27 + i * 2]
                .copy_from_slice(&(u16::from(coins[i]) << 8).to_le_bytes());
            bytes[29 + i * 2..31 + i * 2].copy_from_slice(&switches[i].to_le_bytes());
        }
        bytes[35] = 0xAB;
        Report::parse(&bytes).unwrap()
    }

    fn words(report: &[u8], at: usize) -> [u16; 2] {
        [0, 2].map(|i| u16::from_le_bytes([report[at + i], report[at + i + 1]]))
    }

    #[test]
    fn the_game_reads_what_the_real_board_says_and_what_others_press() {
        let rig = Rig::new("io4", "", "SDEZ", Io4Board::new);
        let game: Io4 = rig.service_as();
        let low = [0xF80D, 0xF80D];
        let _low = game.set_active_low(low).unwrap();
        let io4: Io4 = rig.plugin_using("real.io4", &["io4"]).1.service_as().unwrap();
        let mut inputs = Inputs::new(&io4).unwrap();

        // Nothing pressed on a board whose buttons are low while pressed, 5 coins counted before.
        inputs.report(report(low, [5, 0], 0x1234));
        let seen = rig.device.poll().unwrap();
        assert_eq!(words(&seen, 29), low);
        assert_eq!(words(&seen, 1)[0], 0x1234);
        assert_eq!(words(&seen, 25), [0, 0], "coins from before are not new");
        assert_eq!(seen[35], 0xAB);

        // Button 1 of player 1 (0.2) and TEST (0.9, high while pressed), and two coins.
        let raw = [(low[0] & !(1 << 2)) | 1 << 9, low[1]];
        inputs.report(report(raw, [7, 0], 0x1234));
        rig.builtin.flush(); // counts the coins
        let seen = rig.device.poll().unwrap();
        assert_eq!(words(&seen, 29), raw, "as the board has them");
        assert_eq!(words(&seen, 25), [2 << 8, 0]);
        // It is a source of each of them, like any other.
        assert!(game.test().unwrap().0.value(|d| d == Some(&[1][..])));

        // The keyboard presses another button next to it.
        let key = game.switch(1, 2).unwrap();
        key.set(true);
        assert_eq!(words(&rig.device.poll().unwrap(), 29), [raw[0], low[1] & !(1 << 2)]);
        key.release();

        // The game says anew which are low while pressed: the same report means another press.
        let _low = game.set_active_low([0, 0]).unwrap();
        inputs.turned();
        assert_eq!(words(&rig.device.poll().unwrap(), 29), raw);

        drop(inputs);
        let seen = rig.device.poll().unwrap();
        assert_eq!((words(&seen, 29), words(&seen, 1)[0], seen[35]), ([0, 0], 0, 0));
        assert_eq!(words(&seen, 25), [2 << 8, 0], "the coins stay");
    }

    #[test]
    fn what_is_no_report_of_the_board_is_left_out() {
        assert!(Report::parse(&[IN_REPORT_ID; 63]).is_none());
        assert!(Report::parse(&[0x02; REPORT_LEN]).is_none());
        assert!(Report::parse(&[IN_REPORT_ID; REPORT_LEN]).is_some());
    }

    #[test]
    fn what_the_game_sets_goes_out_as_the_command_of_the_board() {
        let out = out_report(0x04, &[0x20, 0x80]);
        assert_eq!((out.len(), &out[..5]), (64, &[0x10, 0x04, 0x20, 0x80, 0][..]));
        assert_eq!(out_report(0x05, &[0xFF; 100])[63], 0xFF);
    }
}
