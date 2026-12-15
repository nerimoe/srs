//! Built-in `keyboard.<game>` plugins: play with the keyboard, and with the mouse for the lever of
//! O.N.G.E.K.I. Their settings say which key presses which input of the game; what the inputs are
//! called and where they go is up to the game plugin. Controllers come as plugins of their own, in
//! the same way.

use std::time::Duration;

use windows_sys::Win32::Foundation::POINT;
use windows_sys::Win32::UI::WindowsAndMessaging::{GetCursorPos, GetSystemMetrics, SM_CXSCREEN};

use srs_plugin::games::{Chuni, Chusan, Mai2, Mu3};
use srs_plugin::plugin::register;
use srs_plugin::settings::{Config, IntoSetting, Setting, Settings};
use srs_plugin::{Ctx, Interface, Plugin, Registrar, Result, State};

use crate::emulate::keys::Key;

pub const ALL: [fn(&mut Registrar<'_>); 4] = [
    register::<Keyboard<Mai2Keys>>,
    register::<Keyboard<Mu3Keys>>,
    register::<Keyboard<ChusanKeys>>,
    register::<Keyboard<ChuniKeys>>,
];

/// What a key does.
#[derive(Clone, Copy)]
enum Input {
    /// A state of the game, 1 while the key is down.
    Button(&'static str),
    /// A column of the slider, from the left.
    Column(u8),
    /// A coin each time the key goes down.
    Coin,
}

/// A key: what it is called in the settings, what it does, and the key by default.
type Binding = (&'static str, Input, &'static str);

/// How hard a key presses a column of the slider.
const PRESSURE: u8 = 128;

/// Those of every cabinet, which are shown in the settings; the others are only when set.
const COMMON: [Binding; 3] = [
    ("test", Input::Button("test"), "F1"),
    ("service", Input::Button("service"), "F2"),
    ("coin", Input::Coin, "F3"),
];

/// The keys of a game. Becomes a plugin as [`Keyboard`].
trait Layout: 'static {
    const NAME: &'static str;
    const GAMES: &'static [&'static str];
    const KEYS: &'static [Binding];
    /// Whether there is a lever, which the mouse moves.
    const LEVER: bool = false;
    type Game: srs_plugin::Import;
    fn interface(game: &Self::Game) -> Interface;
}

macro_rules! layout {
    ($layout:ident, $name:literal, $game:ty, $games:expr, $keys:expr $(, $lever:ident)?) => {
        struct $layout;
        impl Layout for $layout {
            const NAME: &'static str = $name;
            const GAMES: &'static [&'static str] = &$games;
            const KEYS: &'static [Binding] = $keys;
            $(const $lever: bool = true;)?
            type Game = $game;
            fn interface(game: &$game) -> Interface {
                game.interface
            }
        }
    };
}

/// Buttons of the game, each a key.
macro_rules! buttons {
    ($($name:literal => $key:literal),+ $(,)?) => {
        &[$(($name, Input::Button($name), $key)),+]
    };
}

layout!(
    Mai2Keys,
    "keyboard.mai2",
    Mai2,
    ["SDEZ", "SDGA", "SDGB"],
    buttons! {
        "p1_button1" => "W", "p1_button2" => "E", "p1_button3" => "D", "p1_button4" => "C",
        "p1_button5" => "X", "p1_button6" => "Z", "p1_button7" => "A", "p1_button8" => "Q",
        "p1_select" => "3",
        "p2_button1" => "Numpad8", "p2_button2" => "Numpad9", "p2_button3" => "Numpad6",
        "p2_button4" => "Numpad3", "p2_button5" => "Numpad2", "p2_button6" => "Numpad1",
        "p2_button7" => "Numpad4", "p2_button8" => "Numpad7", "p2_select" => "NumpadMultiply",
    }
);
layout!(
    Mu3Keys,
    "keyboard.mu3",
    Mu3,
    ["SDDT"],
    buttons! {
        "left1" => "A", "left2" => "S", "left3" => "D", "right1" => "J", "right2" => "K",
        "right3" => "L", "left_side" => "Q", "right_side" => "E", "left_menu" => "U",
        "right_menu" => "O",
    },
    LEVER
);
layout!(ChusanKeys, "keyboard.chusan", Chusan, ["SDHD", "SDGS"], CHUNI_KEYS);
layout!(
    ChuniKeys,
    "keyboard.chuni",
    Chuni,
    ["SDBT"],
    buttons! {
        "ir1" => "1", "ir2" => "2", "ir3" => "3", "ir4" => "4", "ir5" => "5", "ir6" => "6",
    }
);

/// The air sensors from the bottom, then the slider from the left.
const CHUNI_KEYS: &[Binding] = &[
    ("ir1", Input::Button("ir1"), "1"),
    ("ir2", Input::Button("ir2"), "2"),
    ("ir3", Input::Button("ir3"), "3"),
    ("ir4", Input::Button("ir4"), "4"),
    ("ir5", Input::Button("ir5"), "5"),
    ("ir6", Input::Button("ir6"), "6"),
    ("slider1", Input::Column(1), "Z"),
    ("slider2", Input::Column(2), "S"),
    ("slider3", Input::Column(3), "X"),
    ("slider4", Input::Column(4), "D"),
    ("slider5", Input::Column(5), "C"),
    ("slider6", Input::Column(6), "F"),
    ("slider7", Input::Column(7), "V"),
    ("slider8", Input::Column(8), "G"),
    ("slider9", Input::Column(9), "B"),
    ("slider10", Input::Column(10), "H"),
    ("slider11", Input::Column(11), "N"),
    ("slider12", Input::Column(12), "J"),
    ("slider13", Input::Column(13), "M"),
    ("slider14", Input::Column(14), "K"),
    ("slider15", Input::Column(15), "0xBC"),
    ("slider16", Input::Column(16), "L"),
];

fn all_keys<L: Layout>() -> impl Iterator<Item = &'static Binding> {
    COMMON.iter().chain(L::KEYS)
}

/// `[keyboard.<game>]`
struct Keys<L> {
    enable: bool,
    keys: Vec<(Input, Key)>,
    mouse_lever: bool,
    layout: std::marker::PhantomData<fn() -> L>,
}

impl<L: Layout> Config for Keys<L> {
    fn describe() -> Vec<Setting> {
        let mut all = vec![
            Setting::section("")
                .text("en", "Keyboard", "Plays the game with the keyboard. Keys such as F1, Enter or A, or codes such as 0x70.")
                .text("zh", "键盘", "用键盘玩这款游戏。按键名如 F1、Enter、A，或按键代码如 0x70。")
                .text("ja", "キーボード", "キーボードでこのゲームを遊びます。F1、Enter、A のようなキー名、または 0x70 のようなキーコード。"),
            Setting::new("enable", Some(true)).text("en", "On", "").text("zh", "启用", "").text("ja", "有効", ""),
        ];
        let texts = [
            ("test", ["Test", "测试键", "テスト"]),
            ("service", ["Service", "服务键", "サービス"]),
            ("coin", ["Coin", "投币键", "コイン"]),
        ];
        for &(name, _, key) in all_keys::<L>() {
            let default: Key = key.into_setting();
            let setting = Setting::new(name, Some(default));
            all.push(match texts.iter().find(|(n, _)| *n == name) {
                Some((_, [en, zh, ja])) => {
                    setting.text("en", en, "").text("zh", zh, "").text("ja", ja, "")
                }
                // The keys of the game are many, and seldom changed.
                None => setting.hidden(),
            });
        }
        if L::LEVER {
            all.push(
                Setting::new("lever", Some("Mouse".to_string()))
                    .text("en", "Lever", "\"Mouse\" to move it with the mouse, \"\" for none.")
                    .text("zh", "摇杆", "\"Mouse\" 用鼠标左右移动来控制，\"\" 表示不用。")
                    .text(
                        "ja",
                        "レバー",
                        "\"Mouse\" ならマウスで動かします。\"\" なら使いません。",
                    ),
            );
        }
        all
    }

    fn read(settings: &Settings) -> Self {
        let keys = all_keys::<L>()
            .map(|&(name, input, key)| (input, settings.get(name).unwrap_or(key.into_setting())));
        Self {
            enable: settings.get("enable").unwrap_or(true),
            keys: keys.filter(|(_, key): &(Input, Key)| key.0 != 0).collect(),
            mouse_lever: L::LEVER
                && settings
                    .get::<String>("lever")
                    .unwrap_or("Mouse".into())
                    .eq_ignore_ascii_case("mouse"),
            layout: std::marker::PhantomData,
        }
    }
}

struct Keyboard<L>(std::marker::PhantomData<fn() -> L>);

impl<L: Layout> Plugin for Keyboard<L> {
    const NAME: &'static str = L::NAME;
    const GAMES: &'static [&'static str] = L::GAMES;
    type Config = Keys<L>;
    type Uses = L::Game;

    fn start(ctx: Ctx, config: Keys<L>, game: L::Game) -> Result<Self> {
        if config.enable {
            watch(ctx, L::interface(&game), config)?;
        }
        Ok(Self(std::marker::PhantomData))
    }
}

/// What a key writes, and where.
enum Target {
    State(State, u8),
    Coin,
}

fn watch<L>(ctx: Ctx, game: Interface, config: Keys<L>) -> Result<()> {
    let mut keys = Vec::new();
    for (input, key) in config.keys {
        let target = match input {
            Input::Button(name) => Target::State(game.state(name)?, 1),
            Input::Column(column) => {
                Target::State(game.state(&format!("slider.{column}"))?, PRESSURE)
            }
            Input::Coin => Target::Coin,
        };
        keys.push((key, target, false));
    }
    let lever = match config.mouse_lever {
        true => Some(game.state("lever")?),
        false => None,
    };
    // Where the lever is from the start, not from when the thread first looks.
    let mut last_lever = lever.map(|lever| {
        let position = mouse_position();
        lever.set(&position.to_le_bytes());
        position
    });
    if keys.is_empty() && lever.is_none() {
        return Ok(());
    }
    ctx.spawn("keyboard", move |stop| {
        let mut tick = stop.every(Duration::from_millis(1));
        while tick.wait() {
            for (key, target, was_down) in &mut keys {
                let down = key.down();
                if down == *was_down {
                    continue;
                }
                *was_down = down;
                match target {
                    Target::State(state, pressed) => {
                        _ = state.set(&[if down { *pressed } else { 0 }])
                    }
                    Target::Coin if down => _ = game.send("coin", &[]),
                    Target::Coin => {}
                }
            }
            if let Some(lever) = &lever {
                let position = mouse_position();
                if last_lever != Some(position) {
                    last_lever = Some(position);
                    lever.set(&position.to_le_bytes());
                }
            }
        }
    })
}

/// Where the mouse is, from the left of the screen to the right, as the lever has it.
fn mouse_position() -> i16 {
    let mut point = POINT { x: 0, y: 0 };
    let width = unsafe {
        GetCursorPos(&mut point);
        GetSystemMetrics(SM_CXSCREEN).max(1)
    };
    let x = point.x.clamp(0, width) as i64;
    (x * u16::MAX as i64 / width as i64 + i16::MIN as i64) as i16
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_keys_are_keys_and_differ() {
        fn check<L: Layout>() {
            let keys: Vec<_> = all_keys::<L>().collect();
            for (i, (name, _, key)) in keys.iter().enumerate() {
                assert!(Key::parse(key).is_some(), "{}.{name}: bad key", L::NAME);
                for (other, _, other_key) in &keys[..i] {
                    assert_ne!(name, other, "{}: twice {name}", L::NAME);
                    assert_ne!(key, other_key, "{}: {name} and {other} have the same key", L::NAME);
                }
            }
        }
        check::<Mai2Keys>();
        check::<Mu3Keys>();
        check::<ChusanKeys>();
        check::<ChuniKeys>();
    }
}
