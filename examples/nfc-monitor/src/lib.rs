//! Example plugin combining command hooks and events of `Service("nfc")`:
//! - Patches a single NFC command reply (`0x30` Get FW Version) via `Mux::on_reply`
//!   without bypassing built-in `nfc`, virtual card `State("card")`, or LED/card broadcasts.
//! - Subscribes to `nfc.card.detected`, `nfc.led.changed`, and the raw command stream.

use srs_plugin::builtin::Nfc;
use srs_plugin::command::Mux;
use srs_plugin::{config, export, Ctx, Flow, Plugin, Result};

const CMD_GET_FW_VERSION: u32 = 0x30;

config! {
    #[name(en = "Card reader monitor", zh = "读卡器监视", ja = "カードリーダーの監視")]
    #[doc(
        en = "Logs what happens at the card reader.",
        zh = "记录读卡器上发生的事。",
        ja = "カードリーダーで起きたことを記録します。",
    )]
    struct Settings {
        #[name(en = "Reader version", zh = "读卡器版本", ja = "リーダーのバージョン")]
        #[doc(
            en = "The version of the reader that the game gets to see. Empty for that of srs.",
            zh = "游戏看到的读卡器版本。留空则使用 srs 的。",
            ja = "ゲームに見せるリーダーのバージョン。空欄なら srs のもの。",
        )]
        #[advanced]
        fw_version: String = "",
        #[name(en = "Log commands", zh = "记录指令", ja = "コマンドを記録")]
        #[doc(
            en = "Logs every command of the game and its reply.",
            zh = "记录游戏发出的每条指令和回复。",
            ja = "ゲームのコマンドと応答をすべて記録します。",
        )]
        log_commands: bool = false,
    }
}

struct NfcMonitor;
export!(NfcMonitor);

impl Plugin for NfcMonitor {
    const NAME: &'static str = "nfc_monitor";
    type Config = Settings;
    type Uses = (Nfc, Mux<Nfc>);

    fn start(ctx: Ctx, config: Settings, (nfc, mux): (Nfc, Mux<Nfc>)) -> Result<Self> {
        // 1. Events of the service, no matter who answers the game
        nfc.on_card_detected(move |ev| {
            ctx.log(format!("card detected: {:?} from plugin {}", ev.card, ev.source));
        })?;
        nfc.on_led_changed(move |r, g, b| ctx.log(format!("light ({r}, {g}, {b})")))?;

        // 2. Patch a single reply, and leave everything else to the built-in reader
        if !config.fw_version.is_empty() {
            mux.on_reply(move |cmd| {
                if cmd.opcode == CMD_GET_FW_VERSION {
                    cmd.clear_reply();
                    cmd.reply(config.fw_version.as_bytes());
                }
                Flow::Continue
            })?;
        }

        // 3. Every command along with its reply. This costs nothing while nobody subscribes.
        if config.log_commands {
            mux.on_done(move |cmd| {
                ctx.log(format!(
                    "cmd=0x{:02X} status={} {:02X?} -> {:02X?}",
                    cmd.opcode, cmd.status, cmd.request, cmd.reply
                ));
            })?;
        }
        Ok(Self)
    }
}
