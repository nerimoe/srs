//! Built-in `mux.*` plugins: let any number of plugins answer the commands of a device. They know
//! nothing about the device, so there is only one for all, apart from `mux.nfc`, which can wait for
//! a card.

use std::marker::PhantomData;

use srs_plugin::builtin::{Hwmon, Io4, Led15070, Led15093, Net, Nfc, Nusec, Slider, Vfd};
use srs_plugin::command::{serve_mux, serve_mux_waiting, Frame, HasCommands};
use srs_plugin::plugin::register;
use srs_plugin::{config, Ctx, Plugin, Registrar, Result};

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
        en = "Lets any number of plugins answer the card reader of the game.",
        zh = "让任意多个插件应答游戏的读卡器。",
        ja = "ゲームのカードリーダーに、いくつのプラグインでも応答できるようにします。",
    )]
    pub struct NfcSettings {
        #[name(en = "Fast read", zh = "快速读卡", ja = "高速読み取り")]
        #[doc(
            en = "When the game looks for a card and there is none, it is told so only after up to a second, and as soon as there is one, of whichever plugin: a card is read as soon as it is put on, not at the next look of the game, some 300 ms later. As the HINATA firmware does.",
            zh = "游戏找卡而没有卡时，最多等一秒再告诉它，期间不论哪个插件一有卡就立刻回答：卡一放上就读，不用等游戏约 300 毫秒后的下一次找卡。和 HINATA 固件的做法一样。",
            ja = "ゲームがカードを探してないとき、最大 1 秒待ってから伝え、その間にどのプラグインでもカードが来ればすぐ答えます：約 300 ミリ秒後の次の探索を待たずに、置いたらすぐ読めます。HINATA のファームウェアと同じです。",
        )]
        fast_read: bool = false,
    }
}

/// `mux.nfc`, which can wait for a card, see [`NfcSettings`].
pub struct NfcMultiplexer;

impl Plugin for NfcMultiplexer {
    const NAME: &'static str = Nfc::MUX;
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
    register::<Multiplexer<Net>>,
    register::<NfcMultiplexer>,
    register::<Multiplexer<Nusec>>,
    register::<Multiplexer<Slider>>,
    register::<Multiplexer<Vfd>>,
];
