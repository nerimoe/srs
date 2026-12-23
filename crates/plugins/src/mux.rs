//! Built-in `mux.*` plugins: let any number of plugins answer the commands of a device. They know
//! nothing about the device, so there is only one for all, apart from `mux.nfc`, which can wait for
//! a card.

use std::marker::PhantomData;

use srs_plugin::command::{serve_mux, serve_mux_waiting, Frame, HasCommands};
use srs_plugin::plugin::register;
use srs_plugin::{config, Ctx, Plugin, Registrar, Result};
use srs_sega::{Hwmon, Io4, Led15070, Led15093, Nfc, Nusec, Slider, Vfd};

pub struct Multiplexer<D>(PhantomData<fn() -> D>);

impl<D: HasCommands> Plugin for Multiplexer<D> {
    const NAME: &'static str = D::MUX;
    const PROVIDES: &'static [&'static str] = &[D::MUX];
    type Config = ();
    type Uses = Frame<D>;

    fn start(ctx: Ctx, (): (), commands: Frame<D>) -> Result<Self> {
        serve_mux(ctx, D::MUX, *commands)?;
        Ok(Self(PhantomData))
    }
}

config! {
    #[name(en = "Card reader commands", zh = "读卡器命令", ja = "カードリーダーのコマンド")]
    #[doc(
        en = "Allows several plugins to answer the game's card reader commands.",
        zh = "允许多个插件同时应答游戏的读卡器命令。",
        ja = "複数のプラグインがゲームのカードリーダーコマンドに応答できるようにします。",
    )]
    pub struct NfcSettings {
        #[name(en = "Fast read", zh = "快速读卡", ja = "高速読み取り")]
        #[doc(
            en = "Reads a card as soon as it is placed on the reader, without waiting about 300 ms for the game's next poll.",
            zh = "卡片放上读卡器后立即读取，无需等待游戏约 300 毫秒后的下一次寻卡。",
            ja = "カードをリーダーに置くと即座に読み取ります。ゲームの次のポーリングまでの約 300 ミリ秒を待つ必要がありません。",
        )]
        fast_read: bool = false,
    }
}

/// `mux.nfc`, which can wait for a card, see [`NfcSettings`].
pub struct NfcMultiplexer;

impl Plugin for NfcMultiplexer {
    const NAME: &'static str = Nfc::MUX;
    const CATEGORY: srs_plugin::Category = srs_sega::category::CARDS;
    const PROVIDES: &'static [&'static str] = &[Nfc::MUX];
    type Config = NfcSettings;
    type Uses = Frame<Nfc>;

    fn start(ctx: Ctx, config: NfcSettings, commands: Frame<Nfc>) -> Result<Self> {
        let wait = config.fast_read.then_some(Nfc::WAIT_FOR_CARD);
        serve_mux_waiting(ctx, Nfc::MUX, *commands, wait)?;
        Ok(Self)
    }
}

pub const ALL: &[fn(&mut Registrar<'_>)] = &[
    register::<Multiplexer<Hwmon>>,
    register::<Multiplexer<Io4>>,
    register::<Multiplexer<Led15070>>,
    register::<Multiplexer<Led15093>>,
    register::<NfcMultiplexer>,
    register::<Multiplexer<Nusec>>,
    register::<Multiplexer<Slider>>,
    register::<Multiplexer<Vfd>>,
];
