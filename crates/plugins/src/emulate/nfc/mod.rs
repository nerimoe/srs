mod card;
mod card_file;

use std::sync::{Arc, Mutex};

use srs_plugin::builtin::{
    Card, CardEvent, DetectResult, TransactReq, TransactResp, CARD_TYPE_FELICA, CARD_TYPE_MIFARE,
};
use srs_plugin::settings::Section;
use srs_plugin::{config, CommandChannel, Event, Export, Flow, Hook, Host, Request, Result, State};
use winhook::iobuf::{failed, ConstIoBuf, IoBuf};

use super::{handle_state, wire, Emulator};
use card::{FeliCaCard, MifareCard};
use card_file::CardFile;

const DEFAULT_UID: [u8; 4] = [1, 2, 3, 4];

// SEGA `eResponceCode` values (AiMeNFCRW.h).
const STATUS_CARD_ERROR: u8 = 1;
const STATUS_NO_ACCEPT: u8 = 2;
const STATUS_INVALID_COMMAND: u8 = 3;
const STATUS_INVALID_DATA: u8 = 4;
const STATUS_SEND_FIN: u8 = 8;
const STATUS_NEW_READER3: u8 = 0x20;

/// Agnostic NFC protocol shell.
///
/// Knows nothing about physical readers vs software cards. It owns the SEGA serial command
/// dispatch (`0x30..0x8F5`), tracks `polling` and `active_provider`, and delegates:
/// - `0x42` (`CARD_DETECT`) -> `detect` pipeline
/// - `0x43`/`0x44`/`0x51`/`0x52`/`0x55`/`0x71` -> `transact.call_provider(active_provider, ...)`
/// - `0x50`/`0x54` (`SET_KEY_A`/`SET_KEY_B`) -> `transact.run(...)` so all providers can cache keys
struct NfcShell {
    gen: u8,
    polling: bool,
    active_provider: Option<u32>,
    last_card: Option<(u32, Card)>,
    detect: Hook,
    transact: Hook,
    polling_changed: Event,
    card_detected: Event,
    card_removed: Event,
    card_read: Event,
    led_changed: Event,
    led_thinca: Event,
    to_normal_mode: Event,
}

impl NfcShell {
    fn card_detect(&mut self, cmd: &mut Request) {
        if !self.polling {
            cmd.set_status(STATUS_NO_ACCEPT);
            return;
        }
        let (outcome, data) = self.detect.run(&[]);
        if let Some(provider) = outcome.stopped_by {
            let Some(hit) = DetectResult::from_bytes(&data) else {
                self.active_provider = None;
                cmd.set_status(STATUS_CARD_ERROR);
                return;
            };
            self.active_provider = Some(provider);
            cmd.reply(&[1]);
            cmd.reply(&hit.detect_payload);
            if let Some(card) = hit.card {
                let ev = CardEvent { source: hit.source, rev: hit.rev, card };
                let key = Some((ev.source, ev.card));
                let changed = key != self.last_card;
                if changed {
                    self.last_card = key;
                }
                if self.card_read.has_subscribers() || (changed && self.card_detected.has_subscribers()) {
                    let bytes = ev.to_bytes();
                    if self.card_read.has_subscribers() {
                        self.card_read.publish(&bytes);
                    }
                    if changed && self.card_detected.has_subscribers() {
                        self.card_detected.publish(&bytes);
                    }
                }
            }
        } else {
            self.active_provider = None;
            cmd.reply(&[0]);
            if self.last_card.take().is_some() && self.card_removed.has_subscribers() {
                self.card_removed.publish(&[]);
            }
        }
    }

    fn route_transact(&mut self, cmd: &mut Request, default_ok_when_unhandled: bool) {
        let Some(provider) = self.active_provider else {
            if !default_ok_when_unhandled {
                cmd.set_status(STATUS_CARD_ERROR);
            }
            return;
        };
        let req = TransactReq::encode(cmd.opcode, cmd.data);
        let (outcome, data) = self.transact.call_provider(provider, &req);
        if outcome.stopped_by.is_some() {
            let Some(resp) = TransactResp::from_bytes(&data) else {
                cmd.set_status(STATUS_CARD_ERROR);
                return;
            };
            cmd.set_status(resp.status);
            if !resp.data.is_empty() {
                cmd.reply(&resp.data);
            }
        } else if !default_ok_when_unhandled {
            cmd.set_status(STATUS_CARD_ERROR);
        }
    }

    fn handle(&mut self, cmd: &mut Request) -> Flow {
        match cmd.opcode {
            0x030 => cmd.reply(match self.gen {
                1 => b"TN32MSEC003S F/W Ver1.2",
                _ => b"\x94",
            }),
            0x032 => cmd.reply(match self.gen {
                1 => b"TN32MSEC003S H/W Ver3.0",
                2 => b"837-15286",
                _ => b"837-15396",
            }),
            0x040 => {
                self.polling = true;
                self.polling_changed.publish(&[1]);
            }
            0x041 => {
                self.polling = false;
                self.active_provider = None;
                self.polling_changed.publish(&[0]);
            }
            0x042 => self.card_detect(cmd),
            // Key setup may arrive before any card is detected; broadcast across `transact`
            // so all providers can cache keys and return `Pass`.
            0x050 | 0x054 => {
                let req = TransactReq::encode(cmd.opcode, cmd.data);
                let (outcome, data) = self.transact.run(&req);
                if outcome.stopped_by.is_some() {
                    if let Some(resp) = TransactResp::from_bytes(&data) {
                        cmd.set_status(resp.status);
                        if !resp.data.is_empty() {
                            cmd.reply(&resp.data);
                        }
                    }
                }
            }
            // Stateful card session commands: routed strictly to the `active_provider` that won 0x42.
            0x043 => {
                if !matches!(cmd.data.len(), 4 | 7) {
                    cmd.set_status(STATUS_CARD_ERROR);
                    return Flow::Stop;
                }
                self.route_transact(cmd, true);
            }
            0x044 | 0x051 | 0x055 => self.route_transact(cmd, true),
            0x052 | 0x071 => self.route_transact(cmd, false),
            0x053 | 0x060 | 0x063 | 0x070 | 0x880 => {}
            0x061 => {
                // Tells the updater that the 3rd-gen reader already has this firmware.
                if cmd.data.len() == 0x2B {
                    cmd.set_status(STATUS_NEW_READER3);
                }
            }
            0x062 => {
                cmd.set_status(STATUS_INVALID_COMMAND);
                self.to_normal_mode.publish(&[]);
            }
            0x064 => cmd.set_status(STATUS_SEND_FIN),
            0x881 => {
                if let Some(rgb) = cmd.data.get(..3) {
                    self.led_changed.publish(rgb);
                }
            }
            0x882 => {
                self.led_thinca.publish(cmd.data);
                if let Some(rgb) = cmd.data.get(..3) {
                    self.led_changed.publish(rgb);
                }
            }
            0x8F0 => cmd.reply(match self.gen {
                1 => b"15084\xFF\x10\x00\x12",
                _ => b"000-00000\xFF\x11\x40",
            }),
            0x8F5 => cmd.reply(&[0]),
            _ => return Flow::Continue,
        }
        Flow::Stop
    }
}

/// Default software card provider registered on `detect` and `transact` (`default` stage).
///
/// Reads `state("card")` (falling back to `card_file`), passes the card through the `emulate`
/// hook right before loading it into the virtual reader (so external plugins like `hinata` can
/// expand 3-prefix Aime cards into Banapass without duplicating software emulation), and serves
/// `0x43..0x71`.
struct SoftCardProvider {
    host: Host,
    mobile_felica: bool,
    proxy_flag: u8,
    authdata_path: String,
    cards: State,
    card_file: CardFile,
    emulate: Hook,
    mifare: MifareCard,
    felica: FeliCaCard,
    /// Sector 0 key capabilities derived from the active software MIFARE card's blocks:
    /// - `allow_key_a`: Block 1 is non-zero (single-key or dual-key Banapassport).
    /// - `allow_key_b`: Block 2 is non-zero (Aime or dual-key Banapassport).
    allow_key_a: bool,
    allow_key_b: bool,
}

impl SoftCardProvider {
    fn before_emulate(&self, card: Card) -> Card {
        if self.emulate.is_empty() {
            return card;
        }
        let raw = card.to_bytes();
        let (outcome, bytes) = self.emulate.run(&raw);
        if outcome.modified || outcome.stopped_by.is_some() {
            Card::from_bytes(&bytes).unwrap_or(card)
        } else {
            card
        }
    }

    fn detect(&mut self) -> Option<DetectResult> {
        let mut found: Option<CardEvent> = None;
        self.cards.for_each_source(|source, rev, data| {
            if found.is_none() {
                if let Some(card) = Card::from_bytes(data) {
                    found = Some(CardEvent { source, rev, card });
                }
            }
        });
        if found.is_none() {
            if let Some(card) = self.card_file.read() {
                found = Some(CardEvent { source: 0, rev: 0, card });
            }
        }
        let mut ev = found?;
        ev.card = self.before_emulate(ev.card);
        let detect_payload = self.present(ev.card);
        Some(DetectResult {
            source: ev.source,
            rev: ev.rev,
            detect_payload,
            card: Some(ev.card),
        })
    }

    fn present(&mut self, card: Card) -> Vec<u8> {
        match card {
            Card::Mifare { uid, uid_len, sector0 } => {
                self.mifare.populate_sector0(&sector0);
                self.allow_key_a = sector0[16..32].iter().any(|&b| b != 0);
                self.allow_key_b = sector0[32..48].iter().any(|&b| b != 0);
                let effective_uid: &[u8] = if uid_len > 0 {
                    &uid[..(uid_len as usize).min(7)]
                } else if sector0[..4] != [0; 4] {
                    &sector0[..4]
                } else {
                    &DEFAULT_UID
                };
                [&[CARD_TYPE_MIFARE, effective_uid.len() as u8][..], effective_uid].concat()
            }
            Card::Felica { idm, pmm } => {
                self.allow_key_a = false;
                self.allow_key_b = false;
                self.felica.idm = u64::from_be_bytes(idm);
                self.felica.pmm = match pmm {
                    Some(pmm) => u64::from_be_bytes(pmm),
                    None => FeliCaCard::amusement_ic_pmm(self.mobile_felica),
                };
                [&[CARD_TYPE_FELICA, 16][..], &idm, &self.felica.pmm.to_be_bytes()].concat()
            }
        }
    }

    fn read_block(&self, block: u8) -> Option<[u8; 16]> {
        if let Some(data) = self.mifare.read_block(block) {
            return Some(data);
        }
        let mut data = [0; 16];
        let offset = match block {
            4 => {
                data[..4].copy_from_slice(&[0x54, 0x43, self.proxy_flag, 0x01]);
                return Some(data);
            }
            5 | 7 | 11 => 0,
            6 => 16,
            8 => 32,
            9 => 48,
            10 => 64,
            12 => 82,
            13 => 98,
            14 => 114,
            _ => return None,
        };
        let path = &self.authdata_path;
        let auth = std::fs::read(path)
            .inspect_err(|e| self.host.log(format!("cannot read '{path}': {e}")))
            .ok()?;
        for (dst, src) in data.iter_mut().zip(auth.iter().skip(offset)) {
            *dst = *src;
        }
        Some(data)
    }

    fn nfc_through(&mut self, data: &[u8]) -> TransactResp {
        let packet = data.get(8..).unwrap_or_default();
        let Some((&len, request)) = packet.split_first() else {
            return TransactResp::err(STATUS_CARD_ERROR as u32);
        };
        if len as usize != packet.len() {
            return TransactResp::err(STATUS_CARD_ERROR as u32);
        }
        let mut reply = vec![0u8; 256];
        let mut out = IoBuf::new(&mut reply);
        out.pos = 1;
        let hr = self.felica.transact(&mut ConstIoBuf::new(request), &mut out);
        let out_len = out.pos;
        if failed(hr) {
            return TransactResp::err(STATUS_CARD_ERROR as u32);
        }
        reply[0] = out_len as u8;
        reply.truncate(out_len);
        TransactResp::ok(reply)
    }

    fn transact(&mut self, req: TransactReq<'_>) -> Option<TransactResp> {
        match req.opcode {
            0x050 | 0x054 => None, // Let all providers see key updates via Pass.
            0x043 | 0x044 => Some(TransactResp::ok(Vec::new())),
            0x051 | 0x055 => {
                if req.data.len() < 5 {
                    return Some(TransactResp::err(STATUS_INVALID_DATA as u32));
                }
                let Some(&block) = req.data.last() else {
                    return Some(TransactResp::err(STATUS_INVALID_DATA as u32));
                };
                // Sector >= 1 (e-money blocks) allows authentication directly.
                // On Sector 0:
                // - Aime (Block 2 only): Key B (0x55) only
                // - Single-key Banapass (Block 1 only): Key A (0x51) only
                // - Dual-key Banapass (Blocks 1 & 2): both Key A (0x51) and Key B (0x55)
                let ok = if block >= 4 {
                    true
                } else if req.opcode == 0x055 {
                    self.allow_key_b
                } else {
                    self.allow_key_a
                };
                if ok {
                    Some(TransactResp::ok(Vec::new()))
                } else {
                    Some(TransactResp::err(STATUS_CARD_ERROR as u32))
                }
            }
            0x052 => match *req.data {
                [_, _, _, _, block] => match self.read_block(block) {
                    Some(data) => Some(TransactResp::ok(data.to_vec())),
                    None => Some(TransactResp::err(STATUS_CARD_ERROR as u32)),
                },
                _ => Some(TransactResp::err(STATUS_CARD_ERROR as u32)),
            },
            0x071 => Some(self.nfc_through(req.data)),
            _ => None,
        }
    }
}

config! {
    pub struct Settings {
        /// Generation of the reader, 1 to 3
        gen: u8 = 3,
        mobile_felica: bool = false,
        /// E-money: 2 or 3 depending on the game (useProxy in env.json)
        proxy_flag: u8 = 2,
        authdata_path: String = r"DEVICE\authdata.bin",
        card_file: Section<card_file::Settings>,
    }
}

pub struct NfcReader;

impl Emulator for NfcReader {
    const NAME: &'static str = "nfc";
    const PLUGIN: &'static str = "emulate.nfc";
    const COMMANDS: &'static [(u32, &'static str)] = wire::nfc::COMMANDS;
    type Config = Settings;
    type Raw = wire::nfc::Reader;

    fn raw(commands: CommandChannel, _unit: u32) -> wire::nfc::Reader {
        wire::nfc::Reader::new(commands)
    }

    fn init(host: Host, commands: CommandChannel, svc: Export, config: Settings) -> Result<()> {
        init(host, commands, svc, config)
    }
}

fn init(
    host: Host,
    device: CommandChannel,
    svc: Export,
    config: Settings,
) -> Result<()> {
    let cards = svc.state("card")?;
    let detect = svc.hook("detect")?;
    let emulate = svc.hook("emulate")?;
    let transact = svc.hook("transact")?;

    let soft = Arc::new(Mutex::new(SoftCardProvider {
        host,
        mobile_felica: config.mobile_felica,
        proxy_flag: config.proxy_flag,
        authdata_path: config.authdata_path,
        cards,
        card_file: CardFile::new(host, config.card_file.0),
        emulate,
        mifare: MifareCard::default(),
        felica: FeliCaCard::default(),
        allow_key_a: false,
        allow_key_b: false,
    }));

    let soft_detect = soft.clone();
    detect.attach(move |h| match soft_detect.lock().unwrap().detect() {
        Some(res) => {
            h.set(&res.to_bytes());
            Flow::Stop
        }
        None => Flow::Continue,
    })?;

    let soft_transact = soft;
    transact.attach(move |h| {
        let Some(req) = TransactReq::decode(h.data()) else {
            return Flow::Continue;
        };
        match soft_transact.lock().unwrap().transact(req) {
            Some(resp) => {
                h.set(&resp.to_bytes());
                Flow::Stop
            }
            None => Flow::Continue,
        }
    })?;

    handle_state(
        device,
        NfcShell {
            gen: config.gen,
            polling: false,
            active_provider: None,
            last_card: None,
            detect,
            transact,
            polling_changed: svc.event("nfc.polling.changed")?,
            card_detected: svc.event("nfc.card.detected")?,
            card_removed: svc.event("nfc.card.removed")?,
            card_read: svc.event("nfc.card.read")?,
            led_changed: svc.event("nfc.led.changed")?,
            led_thinca: svc.event("nfc.led.thinca")?,
            to_normal_mode: svc.event("nfc.mode.normal")?,
        },
        NfcShell::handle,
    )
}

#[cfg(test)]
mod tests {
    use srs_plugin::builtin::Nfc;

    use super::*;
    use crate::emulate::test::Rig;

    type NfcRig = Rig<crate::emulate::wire::nfc::Reader>;

    fn rig() -> (NfcRig, Nfc) {
        let config = "[plugin.emulate.nfc.card_file]\nenable = false";
        let rig = Rig::new("nfc", config, "SDEZ", |ch| {
            crate::emulate::wire::nfc::Reader::new(ch)
        });
        let nfc = rig.service_as::<Nfc>();
        (rig, nfc)
    }

    /// Runs a command and returns status and payload of the reply.
    fn run(rig: &NfcRig, addr: u8, code: u8, payload: &[u8]) -> Option<(u8, Vec<u8>)> {
        let n = payload.len() as u8;
        let reply = rig.device.run(&[&[5 + n, addr, 9, code, n], payload].concat())?;
        assert_eq!(reply[..4], [reply.len() as u8, addr, 9, code]);
        Some((reply[4], reply[6..].to_vec()))
    }

    #[test]
    fn card_detect_requires_polling_and_reports_source_and_rev() {
        let (rig, nfc) = rig();
        let log = rig.record("nfc", &["nfc.polling.changed", "nfc.card.detected", "nfc.card.removed", "nfc.card.read"]);

        assert_eq!(run(&rig, 0, 0x42, &[]), Some((STATUS_NO_ACCEPT, vec![])));

        assert_eq!(run(&rig, 0, 0x40, &[]), Some((0, vec![])));
        assert_eq!(run(&rig, 0, 0x42, &[]), Some((0, vec![0])));

        let luid = [0x01, 0x23, 0x45, 0x67, 0x89, 0x01, 0x23, 0x45, 0x67, 0x89];
        let card = Card::aime(luid);
        let rev = nfc.set_card(Some(card));
        assert!(rev > 0);

        for _ in 0..2 {
            assert_eq!(run(&rig, 0, 0x42, &[]), Some((0, vec![1, 0x10, 4, 1, 2, 3, 4])));
        }
        // Standard Aime card authenticates with Key B (0x55) and reads Block 2.
        assert_eq!(run(&rig, 0, 0x55, &[1, 2, 3, 4, 0]), Some((0, vec![])));
        let block2 = run(&rig, 0, 0x52, &[1, 2, 3, 4, 2]).unwrap();
        assert_eq!((block2.0, &block2.1[6..]), (0, &luid[..]));

        assert_eq!(run(&rig, 0, 0x41, &[]), Some((0, vec![])));
        assert_eq!(run(&rig, 0, 0x42, &[]), Some((STATUS_NO_ACCEPT, vec![])));

        assert_eq!(run(&rig, 0, 0x40, &[]), Some((0, vec![])));
        nfc.set_card(None);
        assert_eq!(run(&rig, 0, 0x42, &[]), Some((0, vec![0])));

        let events = rig.recorded(&log);
        let names: Vec<_> = events.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(
            names,
            [
                "nfc.polling.changed",
                "nfc.card.read",
                "nfc.card.detected",
                "nfc.card.read",
                "nfc.polling.changed",
                "nfc.polling.changed",
                "nfc.card.removed",
            ]
        );
        let ev = CardEvent::from_bytes(&events[1].1).unwrap();
        assert_eq!(ev, CardEvent { source: rig.host.id(), rev, card });
    }

    #[test]
    fn mifare_sector0_enforces_aime_single_key_and_dual_key_banapass_auth() {
        let (rig, nfc) = rig();
        assert_eq!(run(&rig, 0, 0x40, &[]), Some((0, vec![])));

        // 1. Standard Aime (Block 2 only): accepts Key B (0x55), rejects Key A (0x51) on Sector 0.
        let luid = [0x01, 0x23, 0x45, 0x67, 0x89, 0x01, 0x23, 0x45, 0x67, 0x89];
        nfc.set_card(Some(Card::aime_with_uid(luid, &[0x11, 0x22, 0x33, 0x44])));
        assert_eq!(run(&rig, 0, 0x42, &[]), Some((0, vec![1, 0x10, 4, 0x11, 0x22, 0x33, 0x44])));
        assert_eq!(run(&rig, 0, 0x55, &[0x11, 0x22, 0x33, 0x44, 2]), Some((0, vec![])));
        assert_eq!(run(&rig, 0, 0x51, &[0x11, 0x22, 0x33, 0x44, 1]), Some((STATUS_CARD_ERROR, vec![])));
        // Sector >= 1 (e-money block 4) allows Key A/B auth directly.
        assert_eq!(run(&rig, 0, 0x51, &[0x11, 0x22, 0x33, 0x44, 4]), Some((0, vec![])));

        // 2. Single-key Banapass (Block 1 only, Block 2 all zero): rejects Key B, accepts Key A.
        let mut single = [0u8; 32];
        single[0..16].fill(0x5A);
        nfc.set_card(Some(Card::mifare_blocks(&[0xDE, 0xAD, 0xBE, 0xEF], single)));
        assert_eq!(run(&rig, 0, 0x42, &[]), Some((0, vec![1, 0x10, 4, 0xDE, 0xAD, 0xBE, 0xEF])));
        assert_eq!(run(&rig, 0, 0x55, &[0xDE, 0xAD, 0xBE, 0xEF, 2]), Some((STATUS_CARD_ERROR, vec![])));
        assert_eq!(run(&rig, 0, 0x51, &[0xDE, 0xAD, 0xBE, 0xEF, 1]), Some((0, vec![])));
        assert_eq!(run(&rig, 0, 0x52, &[0xDE, 0xAD, 0xBE, 0xEF, 1]), Some((0, vec![0x5A; 16])));
        assert_eq!(run(&rig, 0, 0x52, &[0xDE, 0xAD, 0xBE, 0xEF, 2]), Some((0, vec![0x00; 16])));

        // 3. Dual-key Banapass (Blocks 1 & 2 populated): accepts both Key B (0x55) and Key A (0x51).
        let mut dual = [0u8; 32];
        dual[0..16].fill(0x5A);
        dual[16..32].fill(0xA5);
        nfc.set_card(Some(Card::mifare_blocks(&[0xCA, 0xFE, 0xBA, 0xBE], dual)));
        assert_eq!(run(&rig, 0, 0x42, &[]), Some((0, vec![1, 0x10, 4, 0xCA, 0xFE, 0xBA, 0xBE])));
        assert_eq!(run(&rig, 0, 0x55, &[0xCA, 0xFE, 0xBA, 0xBE, 2]), Some((0, vec![])));
        assert_eq!(run(&rig, 0, 0x51, &[0xCA, 0xFE, 0xBA, 0xBE, 1]), Some((0, vec![])));
        assert_eq!(run(&rig, 0, 0x52, &[0xCA, 0xFE, 0xBA, 0xBE, 1]), Some((0, vec![0x5A; 16])));
        assert_eq!(run(&rig, 0, 0x52, &[0xCA, 0xFE, 0xBA, 0xBE, 2]), Some((0, vec![0xA5; 16])));
    }

    #[test]
    fn mifare_64_byte_sector0_reads_all_four_blocks_and_uses_uid() {
        let (rig, nfc) = rig();
        assert_eq!(run(&rig, 0, 0x40, &[]), Some((0, vec![])));
        let mut sector0 = [0u8; 64];
        sector0[0..16].copy_from_slice(&[0xAA, 0xBB, 0xCC, 0xDD, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
        sector0[16..32].fill(0x22);
        sector0[32..48].fill(0x33);
        sector0[48..64].fill(0x44);
        nfc.set_card(Some(Card::mifare(&[], sector0)));

        assert_eq!(run(&rig, 0, 0x42, &[]), Some((0, vec![1, 0x10, 4, 0xAA, 0xBB, 0xCC, 0xDD])));
        for block in 0..4u8 {
            let (status, data) = run(&rig, 0, 0x52, &[0xAA, 0xBB, 0xCC, 0xDD, block]).unwrap();
            assert_eq!(status, 0);
            assert_eq!(data, sector0[block as usize * 16..(block as usize + 1) * 16]);
        }
    }

    #[test]
    fn felica_polls_and_transacts() {
        let (rig, nfc) = rig();
        assert_eq!(run(&rig, 0, 0x40, &[]), Some((0, vec![])));
        let idm = [1, 2, 3, 4, 5, 6, 7, 8];
        nfc.set_card(Some(Card::felica(idm, None)));
        let (_, detect) = run(&rig, 0, 0x42, &[]).unwrap();
        assert_eq!((&detect[..3], &detect[3..11]), (&[1, 0x20, 16][..], &idm[..]));

        let request = [&idm[..], &[6, 0x00, 0xFF, 0xFF, 0, 0]].concat();
        let (status, reply) = run(&rig, 0, 0x71, &request).unwrap();
        assert_eq!((status, reply.len(), &reply[..2]), (0, 18, &[18, 1][..]));
        assert_eq!(run(&rig, 0, 0x71, &request[..13]), Some((1, vec![])));
    }

    #[test]
    fn status_and_reply_follow_the_hardware() {
        let (rig, _) = rig();
        let log = rig.record("nfc", &["nfc.led.changed", "nfc.led.thinca"]);
        assert_eq!(run(&rig, 0, 0x62, &[]), Some((STATUS_INVALID_COMMAND, vec![])));
        assert_eq!(run(&rig, 0, 0x61, &[0; 0x2B]), Some((STATUS_NEW_READER3, vec![])));
        assert_eq!(run(&rig, 0, 0x64, &[]), Some((STATUS_SEND_FIN, vec![])));
        assert_eq!(run(&rig, 0, 0x99, &[]), Some((STATUS_INVALID_COMMAND, vec![])));
        assert_eq!(run(&rig, 0, 0x52, &[0, 0, 0, 0, 15]), Some((1, vec![])));
        assert_eq!(run(&rig, 8, 0x81, &[1, 2, 3]), None);
        assert_eq!(run(&rig, 8, 0x82, &[4, 5, 6, 0, 10, 0, 2, 0, 2]), None);
        let events = rig.recorded(&log);
        assert_eq!(events[0], ("nfc.led.changed".into(), vec![1, 2, 3]));
        assert_eq!(events[1], ("nfc.led.thinca".into(), vec![4, 5, 6, 0, 10, 0, 2, 0, 2]));
        assert_eq!(events[2], ("nfc.led.changed".into(), vec![4, 5, 6]));
        assert_eq!(run(&rig, 5, 0x42, &[]), None);
    }
}
