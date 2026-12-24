//! Built-in `real.led15070` and `real.led15093`: the light boards of a cabinet that are plugged
//! into this PC get what the game sends to the emulated ones.
//!
//! The game keeps talking to `emulate.led15070` or `emulate.led15093`, so that plugins and pages
//! have its lights, and never opens the real board. This plugin hears of each command when it is
//! done ([`Handlers::on_done`], which has those that were answered ahead too) and writes it to
//! the real board as the game wrote it.
//!
//! The board is where the game looks for it: on the port that the plugin of the game says, see
//! `devices`. No port is searched. It is opened when the first command comes, so nothing is
//! opened while the game talks to the board itself (`[devices.<board>] enable = false`), and
//! before anything else goes there the board has to say that it is one: on that port of a PC that
//! is no cabinet there may be anything.
//!
//! Commands that put a board into its boot loader or write its firmware are never passed on.

use std::collections::BTreeMap;
use std::marker::PhantomData;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use srs_plugin::command::{HasCommands, Mux};
use srs_plugin::device::{Declared, Devices, Transport};
use srs_plugin::settings::{Config, Setting, Settings};
use srs_plugin::{Ctx, Plugin, Registrar, Result};
use srs_sega::{Led15070, Led15093};
use windows_sys::Win32::Devices::Communication::{
    SetCommState, SetCommTimeouts, COMMTIMEOUTS, DCB,
};
use windows_sys::Win32::Foundation::{
    CloseHandle, GENERIC_READ, GENERIC_WRITE, HANDLE, INVALID_HANDLE_VALUE,
};
use windows_sys::Win32::Storage::FileSystem::{CreateFileW, ReadFile, WriteFile, OPEN_EXISTING};

use crate::frame::{led15070, led15093};

pub fn register_15070(reg: &mut Registrar<'_>) {
    srs_plugin::plugin::register::<RealLed<Boards15070>>(reg);
}

pub fn register_15093(reg: &mut Registrar<'_>) {
    srs_plugin::plugin::register::<RealLed<Boards15093>>(reg);
}

/// How long a board has to say what it is.
const ANSWER: Duration = Duration::from_millis(500);
/// How long a port that could not be opened is left alone.
const AGAIN: Duration = Duration::from_secs(2);
/// Asks a board what it is.
const OP_INFO: u8 = 0xF0;
/// From this command on, the commands are those of the boot loader and the firmware.
const OP_FIRMWARE: u8 = 0xF3;
/// Puts the board into its boot loader.
const OP_BOOT: u8 = 0xFD;

/// Whether a command goes to the real board.
fn passed_on(opcode: u32) -> bool {
    opcode < u32::from(OP_FIRMWARE)
}

/// The serial port that the user has set for a board, by the name of the board, such as `led_1p`.
struct Ports<B>(BTreeMap<String, u32>, PhantomData<fn() -> B>);

/// What the setting of the board `id` is called and what it does, in each language.
fn port(id: &str) -> [(&'static str, String, &'static str); 3] {
    [
        (
            "en",
            format!("Serial port of {id}"),
            "The COM port number of this board. 0: the port where the game looks for it.",
        ),
        ("zh", format!("{id} 的串口号"), "这块灯光板所在的 COM 口号。0 表示使用游戏所用的串口。"),
        (
            "ja",
            format!("{id} のシリアルポート"),
            "このボードの COM ポート番号。0 なら、ゲームが使うポートです。",
        ),
    ]
}

impl<B: Boards> Config for Ports<B> {
    fn describe() -> Vec<Setting> {
        let mut section = Setting::section("");
        for (lang, name, doc) in B::about() {
            section = section.text(lang, name, doc);
        }
        let on = Setting::new("enable", Some(false))
            .text("en", "On", "")
            .text("zh", "启用", "")
            .text("ja", "有効", "");
        // One for each board, under the name of the board: see `describe`.
        vec![section, on, Setting::new::<u32>("*", None).hidden()]
    }

    fn read(settings: &Settings) -> Self {
        let ports = settings.keys().into_iter().filter_map(|key| {
            let port = (key != "enable").then(|| settings.get::<u32>(&key))??;
            Some((key, port))
        });
        Self(ports.collect(), PhantomData)
    }
}

/// The boards of this model that the cabinet has, as the plugin of the game has declared them,
/// each with its number.
fn boards<B: Boards>(devices: &Devices) -> Vec<(u32, Declared)> {
    let ours = |board: Declared| match &board.kind {
        Some((kind, unit)) if kind == B::ID => Some((*unit, board)),
        _ => None,
    };
    devices.declared().into_iter().filter_map(ours).collect()
}

/// Tells the user, in the config, of the port of each board that the cabinet has.
fn describe<B: Boards>(ctx: Ctx, devices: &Devices) {
    let settings = boards::<B>(devices).into_iter().map(|(_, board)| {
        let texts = port(&board.id);
        let setting = Setting::new(board.id, Some(0u32));
        texts.iter().fold(setting, |setting, (lang, name, doc)| setting.text(lang, name, doc))
    });
    let _ = ctx.describe_settings(&settings.collect::<Vec<_>>());
}

/// A model of light boards.
trait Boards: 'static {
    const NAME: &'static str;
    /// The kind that the boards are declared as.
    const ID: &'static str;
    /// How its number begins in what it says it is.
    const MODEL: &'static [u8];
    type Device: HasCommands;
    /// What the plugin is called and what it does, in each language.
    fn about() -> [(&'static str, &'static str, &'static str); 3];
    /// A command as the game writes it.
    fn request(opcode: u8, payload: &[u8]) -> Vec<u8>;
}

struct Boards15070;

impl Boards for Boards15070 {
    const NAME: &'static str = "real.led15070";
    const ID: &'static str = "led15070";
    const MODEL: &'static [u8] = b"15070";
    type Device = Led15070;
    fn about() -> [(&'static str, &'static str, &'static str); 3] {
        [
            (
                "en",
                "Real light boards 15070",
                "Sends the game's lights to 15070 light boards connected to this PC, while srs keeps emulating the boards for the game, so that pages and light plugins have the lights too. Used by maimai DX, which has two.
                 The boards are expected on the serial ports where the game looks for them. Their sections in [devices] must stay on.",
            ),
            (
                "zh",
                "实体灯光板 15070",
                "把游戏的灯光同时发给连接本机的 15070 灯光板。游戏仍然和 srs 模拟的灯光板通信，所以网页和灯光插件也能拿到灯光。舞萌 DX 使用，共两块。
                 灯光板应接在游戏使用的串口上，[devices] 里它们的小节须保持开启。",
            ),
            (
                "ja",
                "実機ライトボード 15070",
                "ゲームのライトを、この PC に接続した 15070 ライトボードにも送ります。ゲームは srs がエミュレートしたボードと通信し続けるので、ページやライトのプラグインもライトを受け取れます。maimai でらっくすが使います（2 枚）。
                 ボードはゲームが使うシリアルポートにある前提です。[devices] のそれぞれのセクションは有効のままにします。",
            ),
        ]
    }
    fn request(opcode: u8, payload: &[u8]) -> Vec<u8> {
        led15070::request(opcode, payload)
    }
}

struct Boards15093;

impl Boards for Boards15093 {
    const NAME: &'static str = "real.led15093";
    const ID: &'static str = "led15093";
    const MODEL: &'static [u8] = b"15093";
    type Device = Led15093;
    fn about() -> [(&'static str, &'static str, &'static str); 3] {
        [
            (
                "en",
                "Real light boards 15093",
                "Sends the game's lights to 15093 light boards connected to this PC, while srs keeps emulating the boards for the game, so that pages and light plugins have the lights too. Used by CHUNITHM, which has two, and ONGEKI, which has one.
                 The boards are expected on the serial ports where the game looks for them. Their sections in [devices] must stay on.",
            ),
            (
                "zh",
                "实体灯光板 15093",
                "把游戏的灯光同时发给连接本机的 15093 灯光板。游戏仍然和 srs 模拟的灯光板通信，所以网页和灯光插件也能拿到灯光。中二节奏（两块）和音击（一块）使用。
                 灯光板应接在游戏使用的串口上，[devices] 里它们的小节须保持开启。",
            ),
            (
                "ja",
                "実機ライトボード 15093",
                "ゲームのライトを、この PC に接続した 15093 ライトボードにも送ります。ゲームは srs がエミュレートしたボードと通信し続けるので、ページやライトのプラグインもライトを受け取れます。CHUNITHM（2 枚）とオンゲキ（1 枚）が使います。
                 ボードはゲームが使うシリアルポートにある前提です。[devices] のそれぞれのセクションは有効のままにします。",
            ),
        ]
    }
    fn request(opcode: u8, payload: &[u8]) -> Vec<u8> {
        led15093::request(led15093::BOARD_ADDR, opcode, payload)
    }
}

/// A serial port as this plugin needs it.
trait Line: Send {
    fn write(&mut self, data: &[u8]) -> bool;
    /// What has come so far, without waiting.
    fn read(&mut self) -> Vec<u8>;
}

struct Port(HANDLE);

// A handle of a port may be used from any thread.
unsafe impl Send for Port {}

impl Port {
    fn open(port: u32, baud_rate: u32) -> std::result::Result<Self, String> {
        let name: Vec<u16> = format!(r"\\.\COM{port}").encode_utf16().chain([0]).collect();
        let access = GENERIC_READ | GENERIC_WRITE;
        let handle = unsafe {
            CreateFileW(
                name.as_ptr(),
                access,
                0,
                std::ptr::null(),
                OPEN_EXISTING,
                0,
                std::ptr::null_mut(),
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            return Err(std::io::Error::last_os_error().to_string());
        }
        let port = Self(handle);
        let mut state: DCB = unsafe { std::mem::zeroed() };
        state.DCBlength = std::mem::size_of::<DCB>() as u32;
        state.BaudRate = baud_rate;
        state.ByteSize = 8;
        // Binary, as Windows wants it, and nothing else of the bits: no flow control.
        state._bitfield = 1;
        // What is there is read at once, and a write does not hang on a board that takes nothing.
        let timeouts = COMMTIMEOUTS {
            ReadIntervalTimeout: u32::MAX,
            ReadTotalTimeoutMultiplier: 0,
            ReadTotalTimeoutConstant: 0,
            WriteTotalTimeoutMultiplier: 1,
            WriteTotalTimeoutConstant: 100,
        };
        let set =
            unsafe { SetCommState(port.0, &state) != 0 && SetCommTimeouts(port.0, &timeouts) != 0 };
        match set {
            true => Ok(port),
            false => Err(std::io::Error::last_os_error().to_string()),
        }
    }
}

impl Drop for Port {
    fn drop(&mut self) {
        unsafe { CloseHandle(self.0) };
    }
}

impl Line for Port {
    fn write(&mut self, data: &[u8]) -> bool {
        let mut written = 0;
        let done = unsafe {
            WriteFile(self.0, data.as_ptr(), data.len() as u32, &mut written, std::ptr::null_mut())
        };
        done != 0 && written as usize == data.len()
    }

    fn read(&mut self) -> Vec<u8> {
        let (mut buf, mut n) = ([0u8; 512], 0);
        let done = unsafe {
            ReadFile(self.0, buf.as_mut_ptr(), buf.len() as u32, &mut n, std::ptr::null_mut())
        };
        match done {
            0 => Vec::new(),
            _ => buf[..n as usize].to_vec(),
        }
    }
}

/// Opens the line to the board of a number, or says why not.
type Open = Box<dyn FnMut(u32) -> std::result::Result<Box<dyn Line>, String> + Send>;

/// What the board at one place is found to be.
enum Found {
    /// Not looked for yet, or not since this time.
    NotBefore(Option<Instant>),
    There(Box<dyn Line>),
    /// What is on its port is no such board: nothing goes there.
    Other,
}

/// The real boards, each by its number, and what the game has sent to each so far.
struct Real<B> {
    boards: BTreeMap<u32, Found>,
    /// The last command of each kind, in the order in which the first of them came: a board that
    /// comes later gets them all, as it would have from the start.
    sent: BTreeMap<u32, Vec<(u8, Vec<u8>)>>,
    open: Open,
    /// What the user knows the board by.
    name: Box<dyn Fn(u32) -> String + Send>,
    log: Box<dyn Fn(String) + Send>,
    kind: PhantomData<fn() -> B>,
}

impl<B: Boards> Real<B> {
    /// Whether what is on `line` says that it is a board of this model.
    fn is_board(line: &mut dyn Line) -> bool {
        // Whatever it said before is not the answer.
        line.read();
        if !line.write(&B::request(OP_INFO, &[])) {
            return false;
        }
        let (asked, mut answer) = (Instant::now(), Vec::new());
        while asked.elapsed() < ANSWER {
            answer.extend(line.read());
            if answer.windows(B::MODEL.len()).any(|part| part == B::MODEL) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        false
    }

    /// The board `unit`, looked for if it is time to.
    fn board(&mut self, unit: u32) -> Option<&mut Box<dyn Line>> {
        let found = self.boards.entry(unit).or_insert(Found::NotBefore(None));
        if let Found::NotBefore(when) = found {
            if when.is_some_and(|when| Instant::now() < when) {
                return None;
            }
            let opened = (self.open)(unit).map(|mut line| {
                let is = Self::is_board(&mut *line);
                (line, is)
            });
            *found = match opened {
                Ok((mut line, true)) => {
                    (self.log)(format!("{} is there", (self.name)(unit)));
                    // What the game has set so far.
                    let sent = self.sent.get(&unit).map(Vec::as_slice).unwrap_or_default();
                    match sent.iter().all(|(_, wire)| line.write(wire)) {
                        true => Found::There(line),
                        false => Found::NotBefore(Some(Instant::now() + AGAIN)),
                    }
                }
                Ok((_, false)) => {
                    (self.log)(format!(
                        "what is on the port of {} does not say that it is such a board: nothing is sent there",
                        (self.name)(unit)
                    ));
                    Found::Other
                }
                Err(why) => {
                    if when.is_none() {
                        (self.log)(format!("{} is not there: {why}", (self.name)(unit)));
                    }
                    Found::NotBefore(Some(Instant::now() + AGAIN))
                }
            };
        }
        match found {
            Found::There(line) => Some(line),
            _ => None,
        }
    }

    /// The game has sent `payload` with `opcode` to its board `unit`.
    fn command(&mut self, unit: u32, opcode: u8, payload: &[u8]) {
        let wire = B::request(opcode, payload);
        let sent = self.sent.entry(unit).or_default();
        match sent.iter_mut().find(|(known, _)| *known == opcode) {
            Some((_, last)) => last.clone_from(&wire),
            None => sent.push((opcode, wire.clone())),
        }
        let was_there = matches!(self.boards.get(&unit), Some(Found::There(_)));
        let Some(line) = self.board(unit) else { return };
        if !was_there {
            // It has just got all that was sent so far, and this with it.
            return;
        }
        // What the board answers is of no use to anybody: the game has its answer.
        line.read();
        if !line.write(&wire) {
            (self.log)(format!("{} is gone", (self.name)(unit)));
            self.boards.insert(unit, Found::NotBefore(Some(Instant::now() + AGAIN)));
        }
    }
}

/// What the worker is woken with.
enum Wake {
    Command(u32, u8, Vec<u8>),
    Stop,
}

struct RealLed<B>(PhantomData<fn() -> B>);

impl<B: Boards> Plugin for RealLed<B> {
    const NAME: &'static str = B::NAME;
    const CATEGORY: srs_plugin::Category = srs_sega::category::LIGHTS;
    type Config = Ports<B>;
    type Uses = (Mux<B::Device>, Devices);

    fn start(ctx: Ctx, settings: Ports<B>, (commands, devices): Self::Uses) -> Result<Self> {
        let ports = settings.0;
        // The plugin of the game may say what the boards are called at any time.
        let named = devices;
        devices
            .interface()
            .state("declare")?
            .subscribe(false, move |_| describe::<B>(ctx, &named))?;
        describe::<B>(ctx, &devices);
        let (wake, woken) = mpsc::channel();
        let heard = wake.clone();
        commands.on_done(move |done| {
            let opcode = u8::try_from(done.opcode).ok().filter(|_| passed_on(done.opcode));
            if let Some(opcode) = opcode.filter(|&opcode| opcode != OP_BOOT) {
                let _ = heard.send(Wake::Command(done.unit, opcode, done.request.to_vec()));
            }
        })?;
        let board = move |unit: u32| {
            boards::<B>(&devices).into_iter().find(|(n, _)| *n == unit).map(|(_, board)| board)
        };
        let name = move |unit: u32| board(unit).map_or(format!("board {unit}"), |board| board.id);
        let open = move |unit: u32| {
            let board = board(unit).ok_or("no plugin says that the cabinet has it")?;
            let there = match board.transport {
                Some(Transport::Serial { port, baud_rate }) => Some((port, baud_rate)),
                _ => None,
            };
            let set = ports.get(&board.id).copied().filter(|&port| port != 0);
            let (port, baud_rate) = match (set, there) {
                (Some(port), there) => (port, there.map_or(115200, |(_, baud_rate)| baud_rate)),
                (None, Some(there)) => there,
                (None, None) => return Err("no plugin says where it is".to_string()),
            };
            Port::open(port, baud_rate)
                .map(|port| Box::new(port) as Box<dyn Line>)
                .map_err(|why| format!("COM{port}: {why}"))
        };
        ctx.spawn("boards", move |_| {
            let mut real = Real::<B> {
                boards: BTreeMap::new(),
                sent: BTreeMap::new(),
                open: Box::new(open),
                name: Box::new(name),
                log: Box::new(move |line| ctx.log(line)),
                kind: PhantomData,
            };
            while let Ok(Wake::Command(unit, opcode, payload)) = woken.recv() {
                real.command(unit, opcode, &payload);
            }
        })?;
        ctx.on_stop(move || {
            let _ = wake.send(Wake::Stop);
        });
        Ok(Self(PhantomData))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use super::*;

    /// What a board on a line has got, and what it says when asked what it is.
    #[derive(Clone, Default)]
    struct Wire {
        got: Arc<Mutex<Vec<u8>>>,
        says: Vec<u8>,
        /// Asked, and not yet read.
        asked: bool,
    }

    impl Line for Wire {
        fn write(&mut self, data: &[u8]) -> bool {
            self.asked |= data == Boards15070::request(OP_INFO, &[]);
            self.got.lock().unwrap().extend(data);
            true
        }

        fn read(&mut self) -> Vec<u8> {
            match std::mem::take(&mut self.asked) {
                true => self.says.clone(),
                false => Vec::new(),
            }
        }
    }

    fn real(wire: Option<Wire>) -> (Real<Boards15070>, Arc<Mutex<Vec<String>>>) {
        let said: Arc<Mutex<Vec<String>>> = Arc::default();
        let log = said.clone();
        let real = Real {
            boards: BTreeMap::new(),
            sent: BTreeMap::new(),
            open: Box::new(move |_| match &wire {
                Some(wire) => Ok(Box::new(wire.clone()) as Box<dyn Line>),
                None => Err("no such port".into()),
            }),
            name: Box::new(|unit| format!("board {unit}")),
            log: Box::new(move |line| log.lock().unwrap().push(line)),
            kind: PhantomData,
        };
        (real, said)
    }

    #[test]
    fn a_board_gets_what_the_game_sends_once_it_says_that_it_is_one() {
        let wire = Wire {
            says: b"\xE0\x01\x11\x0D\x01\xF0\x0115070-04\xFF\x90".to_vec(),
            ..Wire::default()
        };
        let (mut real, said) = real(Some(wire.clone()));
        real.command(0, 0x39, &[1, 2, 3]);
        real.command(0, 0x39, &[4, 5, 6]);
        let info = Boards15070::request(OP_INFO, &[]);
        let lights = |rgb: &[u8]| Boards15070::request(0x39, rgb);
        // Asked what it is, then what was sent so far, which is the first command, then the next.
        let all = [info, lights(&[1, 2, 3]), lights(&[4, 5, 6])].concat();
        assert_eq!(*wire.got.lock().unwrap(), all);
        assert_eq!(*said.lock().unwrap(), ["board 0 is there"]);
    }

    #[test]
    fn what_is_no_board_gets_nothing_more_than_the_question() {
        let wire = Wire { says: b"hello".to_vec(), ..Wire::default() };
        let (mut real, said) = real(Some(wire.clone()));
        real.command(1, 0x39, &[1, 2, 3]);
        real.command(1, 0x39, &[4, 5, 6]);
        assert_eq!(*wire.got.lock().unwrap(), Boards15070::request(OP_INFO, &[]));
        assert_eq!(said.lock().unwrap().len(), 1);
    }

    #[test]
    fn a_board_that_is_not_there_is_said_once_and_looked_for_later() {
        let (mut real, said) = real(None);
        real.command(0, 0x39, &[1, 2, 3]);
        real.command(0, 0x39, &[4, 5, 6]);
        assert_eq!(*said.lock().unwrap(), ["board 0 is not there: no such port"]);
        // It gets the last of each command when it comes.
        assert_eq!(real.sent[&0], [(0x39, Boards15070::request(0x39, &[4, 5, 6]))]);
    }

    #[test]
    fn the_firmware_of_a_board_is_left_alone() {
        assert!(passed_on(0x39) && passed_on(0xF0) && passed_on(0xF2));
        assert!(!passed_on(0xF3) && !passed_on(0xFD) && !passed_on(0x100));
    }
}
