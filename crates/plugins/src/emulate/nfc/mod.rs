mod card;
mod card_file;

use srs_plugin::command::{Handlers, Request};
use srs_plugin::control::Control;
use srs_plugin::settings::Section;
use srs_plugin::{config, Ctx, Export, Flow, Hook, MergeMode, Result, State};
use srs_sega::{Card, CardEvent, Nfc, CARD_TYPE_FELICA, CARD_TYPE_MIFARE};
use winhook::iobuf::{failed, ConstIoBuf, IoBuf};

use super::{handle_state, Emulator};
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

/// The reader, with a virtual card on it that consists of what the state `card` or the files say.
struct Reader {
    ctx: Ctx,
    /// As set, 0 for the one that the plugin of the game says its cabinet has.
    gen: u8,
    /// What the plugin of the game says: `1`, `2` or `3`.
    model: State,
    mobile_felica: bool,
    proxy_flag: u8,
    authdata_path: String,
    polling: bool,
    /// What the game has found on the reader, until it looks again.
    card: Option<CardEvent>,

    cards: State,
    scan: State,
    card_file: CardFile,
    /// Plugins may change a card before it gets onto the reader.
    emulate: Hook,
    mifare: MifareCard,
    felica: FeliCaCard,
    /// Sector 0 key capabilities derived from the active software MIFARE card's blocks:
    /// - `allow_key_a`: Block 1 is non-zero (single-key or dual-key Banapassport).
    /// - `allow_key_b`: Block 2 is non-zero (Aime or dual-key Banapassport).
    allow_key_a: bool,
    allow_key_b: bool,

    polling_changed: State,
    card_detected: State,
    card_removed: State,
    card_read: State,
    led_changed: State,
    led_thinca: State,
    to_normal_mode: State,
}

impl Reader {
    /// The model of the reader, which games do not all take: 3 where nobody says another.
    fn gen(&self) -> u8 {
        let said = |text: Option<&[u8]>| std::str::from_utf8(text?).ok()?.trim().parse().ok();
        match self.gen {
            0 => self.model.value(said).unwrap_or(3),
            gen => gen,
        }
    }

    fn handle(&mut self, cmd: &mut Request) -> Flow {
        match cmd.addr {
            0 => self.reader(cmd),
            Nfc::LED_BOARD => self.led_board(cmd),
            _ => Flow::Continue,
        }
    }

    /// The LED board of the reader, on the same line.
    fn led_board(&mut self, cmd: &mut Request) -> Flow {
        match cmd.opcode {
            0x80 => {}
            0x81 => {
                if let Some(rgb) = cmd.data.get(..3) {
                    self.led_changed.set(rgb);
                }
            }
            0x82 => {
                self.led_thinca.set(cmd.data);
                if let Some(rgb) = cmd.data.get(..3) {
                    self.led_changed.set(rgb);
                }
            }
            0xF0 => cmd.reply(match self.gen() {
                1 => b"15084\xFF\x10\x00\x12",
                _ => b"000-00000\xFF\x11\x40",
            }),
            0xF5 => cmd.reply(&[0]),
            _ => return Flow::Continue,
        }
        // None of this depends on a card.
        cmd.keep();
        Flow::Stop
    }

    fn reader(&mut self, cmd: &mut Request) -> Flow {
        match cmd.opcode {
            0x030 => cmd.reply(match self.gen() {
                1 => b"TN32MSEC003S F/W Ver1.2",
                _ => b"\x94",
            }),
            0x032 => cmd.reply(match self.gen() {
                1 => b"TN32MSEC003S H/W Ver3.0",
                2 => b"837-15286",
                _ => b"837-15396",
            }),
            // Others may want to know about these, too.
            0x040 | 0x041 => {
                self.polling = cmd.opcode == 0x040;
                self.polling_changed.set(&[self.polling as u8]);
                cmd.release();
                cmd.answer();
                cmd.keep();
                return Flow::Continue;
            }
            0x050 | 0x054 => {
                cmd.answer();
                cmd.keep();
                return Flow::Continue;
            }
            0x042 => {
                self.card_detect(cmd);
                return Flow::Stop;
            }
            0x043 | 0x044 | 0x051 | 0x052 | 0x053 | 0x055 | 0x071 => {
                match self.card {
                    Some(_) => self.card_command(cmd),
                    None => cmd.set_status(STATUS_CARD_ERROR),
                }
                return Flow::Stop;
            }
            0x060 | 0x063 | 0x070 => {}
            0x061 => {
                // Tells the updater that the reader already has this firmware, as its model says it:
                // the first one calls the command invalid.
                if cmd.data.len() == 0x2B {
                    cmd.set_status(match self.gen() {
                        1 => STATUS_INVALID_COMMAND,
                        _ => STATUS_NEW_READER3,
                    });
                }
            }
            0x062 => {
                cmd.set_status(STATUS_INVALID_COMMAND);
                self.to_normal_mode.set(&[]);
            }
            0x064 => cmd.set_status(STATUS_SEND_FIN),
            _ => return Flow::Continue,
        }
        // None of this depends on a card.
        cmd.keep();
        Flow::Stop
    }

    fn card_detect(&mut self, cmd: &mut Request) {
        if !self.polling {
            cmd.set_status(STATUS_NO_ACCEPT);
            return;
        }
        if cmd.is_prebuild() {
            // Speculative mirror prebuild must never consume a pending card or enter a card session.
            if self.card.is_none() && self.find_card().is_none() {
                cmd.release();
                cmd.reply(&[0]);
                cmd.keep();
            }
            return;
        }
        let last = self.card.take();
        let Some(mut found) = self.find_card() else {
            cmd.release();
            cmd.reply(&[0]);
            cmd.keep();
            if last.is_some() {
                self.card_removed.set(&[]);
            }
            return;
        };
        found.card = self.before_emulate(found.card);
        // What the game does with it from now on concerns nobody else.
        cmd.hold();
        cmd.reply(&[1]);
        cmd.reply(&self.present(found.card));
        if self.card_read.has_subscribers() {
            self.card_read.set(&found.to_bytes());
        }
        if last.is_none_or(|last| (last.source, last.card) != (found.source, found.card)) {
            self.card_detected.set(&found.to_bytes());
        }
        self.card = Some(found);
    }

    fn find_card(&self) -> Option<CardEvent> {
        let mut found: Option<CardEvent> = None;
        self.cards.sources(|s| {
            if found.is_none() {
                found = Card::from_bytes(s.data).map(|card| CardEvent {
                    source: s.plugin_id,
                    rev: s.rev,
                    card,
                });
            }
        });
        found.or_else(|| {
            let active =
                self.scan.value(|d| d.is_some_and(|data| data.first().is_some_and(|&p| p != 0)));
            Some(CardEvent { source: 0, rev: 0, card: self.card_file.read(active)? })
        })
    }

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
            .inspect_err(|e| self.ctx.log(format!("cannot read '{path}': {e}")))
            .ok()?;
        for (dst, src) in data.iter_mut().zip(auth.iter().skip(offset)) {
            *dst = *src;
        }
        Some(data)
    }

    fn nfc_through(&mut self, data: &[u8]) -> Option<Vec<u8>> {
        let packet = data.get(8..).unwrap_or_default();
        let (&len, request) = packet.split_first()?;
        if len as usize != packet.len() {
            return None;
        }
        let mut reply = vec![0u8; 256];
        let mut out = IoBuf::new(&mut reply);
        out.pos = 1;
        let hr = self.felica.transact(&mut ConstIoBuf::new(request), &mut out);
        let out_len = out.pos;
        if failed(hr) {
            return None;
        }
        reply[0] = out_len as u8;
        reply.truncate(out_len);
        Some(reply)
    }

    /// Anything that needs a card
    fn card_command(&mut self, cmd: &mut Request) {
        let reply = match (cmd.opcode, cmd.data) {
            (0x043, uid) => matches!(uid.len(), 4 | 7).then(Vec::new),
            (0x044, _) => Some(Vec::new()),
            // Sector >= 1 (e-money blocks) allows authentication directly.
            // On Sector 0:
            // - Aime (Block 2 only): Key B (0x55) only
            // - Single-key Banapass (Block 1 only): Key A (0x51) only
            // - Dual-key Banapass (Blocks 1 & 2): both Key A (0x51) and Key B (0x55)
            (0x051 | 0x055, &[_, _, _, _, .., block]) => {
                let allowed = if cmd.opcode == 0x055 { self.allow_key_b } else { self.allow_key_a };
                (block >= 4 || allowed).then(Vec::new)
            }
            (0x051 | 0x055, _) => return cmd.set_status(STATUS_INVALID_DATA),
            (0x052, &[_, _, _, _, block]) => self.read_block(block).map(Vec::from),
            (0x053, &[_, _, _, _, block, ref data @ ..]) => data
                .try_into()
                .ok()
                .and_then(|data| self.mifare.write_block(block, data))
                .map(|_| Vec::new()),
            (0x071, data) => self.nfc_through(data),
            _ => None,
        };
        match reply {
            Some(reply) => cmd.reply(&reply),
            None => cmd.set_status(STATUS_CARD_ERROR),
        }
    }
}

config! {
    #[name(en = "Card reader (emulated)", zh = "读卡器（模拟）", ja = "カードリーダー（エミュレート）")]
    #[doc(
        en = "The card reader that the game talks to, emulated by srs. Cards come from the scan key and the card files,
              from phones, or from card reader plugins in the srs_plugins folder, aimeio DLLs included.
              Keep it on when using card reader plugins as well.
              When turned off, the game reports a card reader error unless another plugin answers.",
        zh = "游戏所连接的读卡器，由 srs 模拟。卡片来自刷卡键与卡号文件、手机，
              或 srs_plugins 文件夹中的读卡器插件（含 aimeio DLL）。
              使用读卡器插件时也需保持开启。
              关闭时游戏会报读卡器错误，除非有其他插件应答。",
        ja = "ゲームが接続するカードリーダー。srs がエミュレートします。カードは、スキャンキーとカードファイル、スマートフォン、
              srs_plugins フォルダーのカードリーダープラグイン（aimeio DLL を含む）から来ます。
              カードリーダープラグインを使う場合もオンのままにします。
              オフにすると、代わりに応答するプラグインがない限りカードリーダーのエラーになります。",
    )]
    pub struct Settings {
        #[name(en = "Reader model", zh = "读卡器型号", ja = "リーダーの型")]
        #[doc(
            en = "The reader model reported to the game: 1 is the oldest, 3 the current one. 0: the one of the game's cabinet. A model the game does not expect makes it report a card reader error.",
            zh = "向游戏报告的读卡器型号：1 为最早的型号，3 为现行型号。0 表示按游戏的机台来定。型号与游戏不符时游戏会报读卡器错误。",
            ja = "ゲームに通知するリーダーの型：1 が最も古い型、3 が現行の型。0 はゲームの筐体に合わせます。ゲームと一致しないとカードリーダーのエラーになります。",
        )]
        #[advanced]
        gen: u8 = 0,
        #[name(en = "FeliCa as a phone", zh = "FeliCa 视为手机", ja = "FeliCa を携帯として")]
        #[doc(
            en = "Reports FeliCa cards to the game as phones (Osaifu-Keitai).",
            zh = "向游戏报告 FeliCa 卡为手机（Osaifu-Keitai）。",
            ja = "FeliCa カードをおサイフケータイとしてゲームに通知します。",
        )]
        #[advanced]
        mobile_felica: bool = false,
        #[name(en = "E-money flag", zh = "电子支付标志", ja = "電子マネーのフラグ")]
        #[doc(
            en = "For e-money. 2 or 3, matching useProxy in the game's env.json.",
            zh = "用于电子支付。取值 2 或 3，与游戏 env.json 中的 useProxy 一致。",
            ja = "電子マネー用。2 または 3 で、ゲームの env.json の useProxy と一致させます。",
        )]
        #[advanced]
        proxy_flag: u8 = 2,
        #[name(en = "E-money file", zh = "电子支付认证文件", ja = "電子マネーの認証ファイル")]
        #[doc(
            en = "The authentication data the reader gives the game for e-money.",
            zh = "电子支付时读卡器交给游戏的认证数据。",
            ja = "電子マネーでリーダーがゲームに渡す認証データ。",
        )]
        #[advanced]
        authdata_path: String = r"DEVICE\authdata.bin",
        card_file: Section<card_file::Settings>,
    }
}

pub struct NfcReader;

impl Emulator for NfcReader {
    const NAME: &'static str = "nfc";
    const CATEGORY: srs_plugin::Category = srs_sega::category::CARDS;
    const PLUGIN: &'static str = "emulate.nfc";
    type Device = Nfc;
    type Config = Settings;

    fn init(ctx: Ctx, commands: Handlers, svc: Export, config: Settings) -> Result<()> {
        let Settings { gen, mobile_felica, proxy_flag, authdata_path, card_file } = config;
        let cards = svc.state("card", MergeMode::Highest)?;
        let scan = svc.state("scan", MergeMode::Or)?;
        svc.describe(
            "scan",
            &Control::button()
                .group("card")
                .group_texts(&[("en", "Card Reader"), ("zh", "读卡器"), ("ja", "カードリーダー")])
                .order(0)
                .text("en", "Scan card", "While held, the card is on the reader.")
                .text("zh", "刷卡", "按住时，卡片视为放在读卡器上。")
                .text(
                    "ja",
                    "カードをかざす",
                    "押している間、カードがリーダーに置かれた状態になります。",
                ),
        )?;
        let polling_changed = svc.state("nfc.polling.changed", MergeMode::Latest)?;
        let card_detected = svc.state("nfc.card.detected", MergeMode::Latest)?;
        let card_removed = svc.state("nfc.card.removed", MergeMode::Latest)?;
        for st in [&cards, &scan, &polling_changed, &card_detected, &card_removed] {
            commands.refresh_on(st)?;
        }
        let snapshots = commands.snapshot_publisher();

        let reader = Reader {
            ctx,
            card_file: CardFile::new(ctx, card_file.0),
            gen,
            model: svc.state("model", MergeMode::Highest)?,
            mobile_felica,
            proxy_flag,
            authdata_path,
            polling: false,
            card: None,
            cards,
            scan,
            emulate: svc.hook("emulate")?,
            mifare: MifareCard::default(),
            felica: FeliCaCard::default(),
            allow_key_a: false,
            allow_key_b: false,
            polling_changed,
            card_detected,
            card_removed,
            card_read: svc.state("nfc.card.read", MergeMode::Latest)?,
            led_changed: svc.state("nfc.led.changed", MergeMode::Latest)?,
            led_thinca: svc.state("nfc.led.thinca", MergeMode::Latest)?,
            to_normal_mode: svc.state("nfc.mode.normal", MergeMode::Latest)?,
        };
        handle_state(commands, reader, Reader::handle)?;
        snapshots.publish();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::emulate::test::Rig;
    use crate::host::test::TestDevices as _;

    type NfcRig = Rig<crate::frame::Reader>;

    fn rig() -> (NfcRig, Nfc) {
        let config = "[emulate.nfc.card_file]\nenable = false";
        let rig = Rig::new("nfc", config, "SDEZ", crate::frame::Reader::new);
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
        let log = rig.record(
            "nfc",
            &["nfc.polling.changed", "nfc.card.detected", "nfc.card.removed", "nfc.card.read"],
        );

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
        assert_eq!(ev, CardEvent { source: rig.ctx.id(), rev, card });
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
        assert_eq!(
            run(&rig, 0, 0x51, &[0x11, 0x22, 0x33, 0x44, 1]),
            Some((STATUS_CARD_ERROR, vec![]))
        );
        // Sector >= 1 (e-money block 4) allows Key A/B auth directly.
        assert_eq!(run(&rig, 0, 0x51, &[0x11, 0x22, 0x33, 0x44, 4]), Some((0, vec![])));

        // 2. Single-key Banapass (Block 1 only, Block 2 all zero): rejects Key B, accepts Key A.
        let mut single = [0u8; 32];
        single[0..16].fill(0x5A);
        nfc.set_card(Some(Card::mifare_blocks(&[0xDE, 0xAD, 0xBE, 0xEF], single)));
        assert_eq!(run(&rig, 0, 0x42, &[]), Some((0, vec![1, 0x10, 4, 0xDE, 0xAD, 0xBE, 0xEF])));
        assert_eq!(
            run(&rig, 0, 0x55, &[0xDE, 0xAD, 0xBE, 0xEF, 2]),
            Some((STATUS_CARD_ERROR, vec![]))
        );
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
        sector0[0..16]
            .copy_from_slice(&[0xAA, 0xBB, 0xCC, 0xDD, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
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
    fn without_a_card_nothing_pretends_that_there_is_one() {
        let (rig, nfc) = rig();
        run(&rig, 0, 0x40, &[]);
        let uid = [1, 2, 3, 4];
        let write = [&uid[..], &[2], &[7; 16]].concat();
        let fails =
            |code, data: &[u8]| run(&rig, 0, code, data) == Some((STATUS_CARD_ERROR, vec![]));
        let all = || {
            fails(0x43, &uid)
                && fails(0x44, &uid)
                && fails(0x55, &[1, 2, 3, 4, 2])
                && fails(0x52, &[1, 2, 3, 4, 2])
                && fails(0x53, &write)
        };
        assert!(all());
        nfc.set_card(Some(Card::aime([1; 10])));
        assert!(all(), "the game has not found it yet");
        run(&rig, 0, 0x42, &[]);
        // Stopping to look for cards does not remove this one.
        run(&rig, 0, 0x41, &[]);
        nfc.set_card(None);
        assert_eq!(run(&rig, 0, 0x53, &write), Some((0, vec![])));
        assert_eq!(run(&rig, 0, 0x52, &[1, 2, 3, 4, 2]), Some((0, vec![7; 16])));
        run(&rig, 0, 0x40, &[]);
        run(&rig, 0, 0x42, &[]);
        assert!(all());
    }

    #[test]
    fn the_reader_is_the_model_that_the_game_says_unless_one_is_set() {
        let (rig, _) = rig();
        let version = |rig: &NfcRig| run(rig, 0, 0x32, &[]).unwrap().1;
        assert_eq!(version(&rig), b"837-15396");
        let said = rig.service("nfc").state("model").unwrap();
        said.set(b"2");
        assert_eq!(version(&rig), b"837-15286");
        assert_eq!(run(&rig, 0, 0x61, &[0; 0x2B]), Some((STATUS_NEW_READER3, vec![])));
        said.set(b"1");
        assert_eq!(version(&rig), b"TN32MSEC003S H/W Ver3.0");
        assert_eq!(run(&rig, 0, 0x61, &[0; 0x2B]), Some((STATUS_INVALID_COMMAND, vec![])));

        let config = "[emulate.nfc]\ngen = 3\n[emulate.nfc.card_file]\nenable = false";
        let rig: NfcRig = Rig::new("nfc", config, "SDEZ", crate::frame::Reader::new);
        rig.service("nfc").state("model").unwrap().set(b"1");
        assert_eq!(version(&rig), b"837-15396");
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

    #[test]
    fn scan_state_drives_card_file() {
        let dir = std::env::temp_dir().join(format!("srs_nfc_scan_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let aime = dir.join("aime.txt");
        let luid = "01234567890123456789";
        std::fs::write(&aime, luid).unwrap();
        let config = format!(
            "[emulate.nfc.card_file]\nenable = true\naime_gen = false\naime_path = '{}'",
            aime.to_string_lossy().replace('\\', "\\\\")
        );
        let rig = Rig::new("nfc", &config, "SDEZ", crate::frame::Reader::new);
        let nfc = rig.service_as::<Nfc>();
        assert_eq!(run(&rig, 0, 0x40, &[]), Some((0, vec![])));
        assert_eq!(run(&rig, 0, 0x42, &[]), Some((0, vec![0])));

        let scan = nfc.scan().unwrap();
        scan.set(true);
        assert_eq!(run(&rig, 0, 0x42, &[]), Some((0, vec![1, 0x10, 4, 1, 2, 3, 4])));
        scan.set(false);
        assert_eq!(run(&rig, 0, 0x42, &[]), Some((0, vec![0])));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn nfc_idle_card_detect_mirror_activates_while_polling_and_clears_on_card() {
        use std::sync::{Arc, Mutex};
        use std::time::{Duration, Instant};

        use bus::{MirrorKind, MirrorSink, ShmMirrorSpec, MAX_MIRROR_SLOTS};
        use srs_plugin::command::{serve_mux, Commands, Mux};

        type Slots = [Option<(u8, Vec<u8>)>; MAX_MIRROR_SLOTS];
        #[derive(Default)]
        struct Sink(Mutex<Slots>);
        impl MirrorSink for Sink {
            fn set_active(&self, _active: bool) {}
            fn set_slot(&self, slot: usize, spec: Option<&ShmMirrorSpec>, data: Option<&[u8]>) {
                self.0.lock().unwrap()[slot] = spec.zip(data).map(|(s, d)| (s.kind, d.to_vec()));
            }
        }

        let t =
            crate::host::test::TestBus::new("SDEZ", "[emulate.nfc.card_file]\nenable = false\n");
        let (_fp, frame_ctx) = t.plugin_with("frame.nfc", &["frame.nfc"], &[]);
        let dev = frame_ctx
            .register_transport(
                "nfc",
                &srs_plugin::device::Transport::Serial { port: 1, baud_rate: 115200 },
            )
            .unwrap();
        let sink = Arc::new(Sink::default());
        t.bus
            .find_device("nfc")
            .unwrap()
            .attach_mirror_sink(Arc::downgrade(&sink) as std::sync::Weak<dyn MirrorSink>);
        let disp = srs_plugin::command::Dispatcher::provide(frame_ctx, "frame.nfc", &[]).unwrap();
        let raw = crate::frame::nfc::Reader::attach(disp, dev).unwrap();
        dev.claim(raw).unwrap();

        let (_mp, mux_ctx) = t.plugin_with("mux.nfc", &["mux.nfc"], &["frame.nfc"]);
        serve_mux(
            mux_ctx,
            "mux.nfc",
            Commands::new(mux_ctx.service("frame.nfc").unwrap()).unwrap(),
        )
        .unwrap();
        let (_ep, emu_ctx) = t.plugin_with("emulate.nfc", &["nfc"], &["mux.nfc"]);
        let cmds = emu_ctx.service_as::<Mux<Nfc>>().unwrap();
        let cfg = <Settings as srs_plugin::settings::Config>::read(&emu_ctx.settings());
        NfcReader::init(emu_ctx, (*cmds).clone(), emu_ctx.provide("nfc").unwrap(), cfg).unwrap();

        let (_, test_ctx) = t.plugin_with("tester", &[], &["nfc"]);
        let nfc = test_ctx.service_as::<Nfc>().unwrap();
        let raw_dev = t.bus.find_device("nfc").unwrap().raw().unwrap();

        let wait_idle = |want: bool| {
            let deadline = Instant::now() + Duration::from_secs(2);
            loop {
                let has = sink.0.lock().unwrap().iter().any(|s| {
                    s.as_ref().is_some_and(|(k, _)| *k == MirrorKind::SerialReqReply as u8)
                });
                if has == want {
                    return;
                }
                if Instant::now() >= deadline {
                    let dump_svc = |svc_name: &str| {
                        t.bus
                            .service(svc_name)
                            .map(|s| {
                                s.states()
                                    .into_iter()
                                    .map(|(n, st)| {
                                        let val = st.with_value(|v| v.map(<[u8]>::to_vec));
                                        format!("{n}={val:?}")
                                    })
                                    .collect::<Vec<_>>()
                            })
                            .unwrap_or_default()
                    };
                    panic!(
                        "timed out waiting for nfc mirror={want}; sink={:?}; mux={:?}; frame={:?}; nfc={:?}",
                        sink.0.lock().unwrap(),
                        dump_svc("mux.nfc"),
                        dump_svc("frame.nfc"),
                        dump_svc("nfc"),
                    );
                }
                std::thread::sleep(Duration::from_millis(2));
            }
        };

        let sg_req = |code: u8| {
            let mut wire = Vec::new();
            crate::frame::sg::encode_frame(&mut wire, &[5, 0, 1, code, 0]);
            wire
        };

        wait_idle(false);
        assert_eq!(raw_dev.on_open(), 0);
        // start_polling (0x40) with no card enables idle card_detect mirror.
        assert_eq!(raw_dev.on_write(&sg_req(0x40)), 0);
        wait_idle(true);

        // Presenting a card withdraws only card_detect while keeping LED write-behind active!
        nfc.set_card(Some(Card::aime([1; 10])));
        wait_idle(false);
        assert!(
            sink.0
                .lock()
                .unwrap()
                .iter()
                .any(|s| s.as_ref().is_some_and(|(k, _)| *k == MirrorKind::WriteBehind as u8)),
            "LED write-behind mirrors must stay active while a card is present"
        );
        nfc.set_card(None);
        wait_idle(true);

        // stop_polling (0x41) withdraws it again.
        assert_eq!(raw_dev.on_write(&sg_req(0x41)), 0);
        wait_idle(false);
    }
}
