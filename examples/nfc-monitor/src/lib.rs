//! Example plugin combining command hooks and events of `Service("nfc")`:
//! - Patches a single NFC command reply (`0x30` Get FW Version) via `Protocol::on_reply`
//!   without bypassing built-in `nfc`, virtual card `State("card")`, or LED/card broadcasts.
//! - Subscribes to `nfc.card.detected`, `nfc.led.changed`, and the raw command stream.

use srs_plugin::builtin::Nfc;
use srs_plugin::{config, export, CommandRecord, Flow, Host, Plugin, Protocol, Result};

const CMD_GET_FW_VERSION: u32 = 0x30;

config! {
    struct Settings {
        /// Sent to the game as the version of the reader, unless empty
        fw_version: String = "",
        /// Log every command and its reply
        log_commands: bool = false,
    }
}

struct NfcMonitor;
export!(NfcMonitor);

impl Plugin for NfcMonitor {
    const NAME: &'static str = "nfc_monitor";
    type Config = Settings;
    type Uses = Nfc;

    fn start(host: &Host, config: Settings, nfc: Nfc) -> Result<Self> {
        let host = *host;

        // 1. Events of the service, no matter who answers the game
        nfc.on_card_detected(move |ev| {
            host.log(format!("card detected: {:?} from plugin {}", ev.card, ev.source));
        })?;
        nfc.on_led_changed(move |r, g, b| host.log(format!("light ({r}, {g}, {b})")))?;

        // 2. Patch a single reply, and leave everything else to the built-in reader
        let commands = Protocol::new(nfc.interface)?;
        if !config.fw_version.is_empty() {
            commands.on_reply(move |cmd| {
                if cmd.opcode == CMD_GET_FW_VERSION {
                    cmd.clear_reply();
                    cmd.reply(config.fw_version.as_bytes());
                }
                Flow::Continue
            })?;
        }

        // 3. Every command along with its reply. This costs nothing while nobody subscribes.
        if config.log_commands {
            commands.command_event()?.subscribe(move |data| {
                if let Some(cmd) = CommandRecord::from_bytes(data) {
                    host.log(format!(
                        "cmd=0x{:02X} status={} {:02X?} -> {:02X?}",
                        cmd.opcode, cmd.status, cmd.request, cmd.reply
                    ));
                }
            })?;
        }
        Ok(Self)
    }
}
