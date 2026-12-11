//! Example plugin combining `Device` layer hooks and `Service("nfc")` events:
//! - Patches a single NFC command reply (`0x30` Get FW Version) via `device("nfc")?.on_reply(...)`
//!   without bypassing built-in `nfc`, virtual card `State("card")`, or LED/card broadcasts.
//! - Subscribes to `nfc.card.detected`, `nfc.led.changed`, and `device.nfc.command`.
//!
//! Settings in `srs.toml`:
//! ```toml
//! [plugin.nfc_monitor]
//! enable = true
//! fw_version = ""       # non-empty overrides opcode 0x30 reply
//! log_commands = false  # subscribe to raw device.nfc.command frames
//! ```

use srs_plugin::builtin::Nfc;
use srs_plugin::{Config, Flow, Protocol, Registrar};

const CMD_GET_FW_VERSION: u32 = 0x30;

srs_plugin::export!(register);

fn parse_raw_header(frame: &[u8]) -> Option<(u32, u32)> {
    if frame.len() < 12 {
        return None;
    }
    let opcode = u32::from_le_bytes(frame[0..4].try_into().ok()?);
    let status = u32::from_le_bytes(frame[4..8].try_into().ok()?);
    Some((opcode, status))
}

fn register(reg: &mut Registrar) {
    reg.name("nfc_monitor");
    let cfg = reg.uses_as::<Config>();
    let nfc = reg.uses_as::<Nfc>();
    let nfc_proto = reg.uses("protocol.nfc");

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

    // 2. Device-level reply hook: patch a single opcode while keeping built-in `nfc` intact
    let dev = Protocol::new(nfc_proto.get(&host)?)?;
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

    // 3. Device-level raw command stream (zero overhead when unsubscribed)
    if log_commands {
        dev.command_event()?.subscribe(|frame| {
            if let Some((opcode, status)) = parse_raw_header(frame) {
                eprintln!(
                    "nfc_monitor: raw cmd=0x{opcode:02X} status={status} len={}",
                    frame.len()
                );
            }
        })?;
    }

        Ok(())
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_command_event_header() {
        let mut frame = Vec::new();
        frame.extend_from_slice(&0x30u32.to_le_bytes());
        frame.extend_from_slice(&0u32.to_le_bytes());
        frame.extend_from_slice(&0u32.to_le_bytes());
        assert_eq!(parse_raw_header(&frame), Some((0x30, 0)));
        assert_eq!(parse_raw_header(&[0; 4]), None);
    }
}
