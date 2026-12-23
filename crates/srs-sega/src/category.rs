//! What plugins for SEGA's cabinets are for, to say in [`srs_plugin::Plugin::CATEGORY`]: lists of
//! plugins show those of a category together. Take one of these where it fits, so that your
//! plugin is found next to those of srs that are for the same.

use srs_plugin::Category;

/// Ways to play: keyboards, controllers, boards with buttons.
pub const INPUT: Category =
    Category { order: 100, texts: &[("en", "Input"), ("zh", "输入"), ("ja", "入力")] };
/// Card readers, and where cards come from.
pub const CARDS: Category = Category {
    order: 200,
    texts: &[("en", "Card readers"), ("zh", "读卡"), ("ja", "カードリーダー")],
};
pub const LIGHTS: Category =
    Category { order: 300, texts: &[("en", "Lights"), ("zh", "灯光"), ("ja", "ライト")] };
/// Servers, and the network that the game believes to be in.
pub const NETWORK: Category = Category {
    order: 400,
    texts: &[("en", "Network"), ("zh", "联网"), ("ja", "ネットワーク")],
};
/// The rest of the cabinet: its board, its screen, its drives, its clock.
pub const CABINET: Category =
    Category { order: 500, texts: &[("en", "Cabinet"), ("zh", "机台"), ("ja", "筐体")] };
/// Games, and how they are started.
pub const GAME: Category =
    Category { order: 600, texts: &[("en", "Game"), ("zh", "游戏"), ("ja", "ゲーム")] };
/// srs itself and what shows it.
pub const SRS: Category =
    Category { order: 700, texts: &[("en", "srs"), ("zh", "srs"), ("ja", "srs")] };
