//! Example plugin combining command hooks and events of `Service("nfc")`:
//! - Patches a single NFC command reply (`0x30` Get FW Version) via `Protocol::on_reply`
//!   without bypassing built-in `nfc`, virtual card `State("card")`, or LED/card broadcasts.
//! - Subscribes to `nfc.card.detected`, `nfc.led.changed`, and the raw command stream.
//!
//! Settings in `srs.toml`:
//! ```toml
//! [plugin.nfc_monitor]
//! enable = true
//! fw_version = ""       # non-empty overrides opcode 0x30 reply
//! log_commands = false  # log every command and its reply
//! ```

use srs_plugin::builtin::Nfc;
use srs_plugin::{CommandRecord, Config, Flow, Protocol, Registrar};

const CMD_GET_FW_VERSION: u32 = 0x30;

srs_plugin::export!(register);

fn register(reg: &mut Registrar) {
    reg.name("nfc_monitor");
    let cfg = reg.uses_as::<Config>();
    let nfc = reg.uses_as::<Nfc>();

    reg.on_init(move |host| {
        let cfg = cfg.get(&host)?.plugin(host.name());
        let fw_override = cfg.string("fw_version", "");
        let log_commands = cfg.bool("log_commands", false);

        // 1. Service-level events (fire regardless of whether a physical or virtual reader answered)
        let nfc = nfc.get(&host)?;
        nfc.on_card_detected(|ev| {
            eprintln!(
                "nfc_monitor: card detected card={:?} source={} rev={}",
                ev.card, ev.source, ev.rev
            );
        })?;
        nfc.on_led_changed(|r, g, b| {
            eprintln!("nfc_monitor: led rgb=({r}, {g}, {b})");
        })?;

        // 2. Command-level reply hook: patch a single opcode while keeping built-in `nfc` intact
        let dev = Protocol::new(nfc.interface)?;
        if !fw_override.is_empty() {
            let reply_bytes = fw_override.into_bytes();
            dev.on_reply(move |cmd| {
                if cmd.opcode == CMD_GET_FW_VERSION {
                    cmd.clear_reply();
                    cmd.reply(&reply_bytes);
                }
                Flow::Continue
            })?;
        }

        // 3. Command-level raw command stream (zero overhead when unsubscribed)
        if log_commands {
            dev.command_event()?.subscribe(|frame| {
                if let Some(cmd) = CommandRecord::from_bytes(frame) {
                    eprintln!(
                        "nfc_monitor: cmd=0x{:02X} status={} {:02X?} -> {:02X?}",
                        cmd.opcode, cmd.status, cmd.request, cmd.reply
                    );
                }
            })?;
        }

        Ok(())
    });
}
