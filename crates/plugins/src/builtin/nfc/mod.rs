mod card;
mod card_file;

use windows_sys::Win32::Foundation::E_FAIL;

use srs_plugin::builtin::Card;
use srs_plugin::{Device, Event, Failed, Handled, Host, Outcome, Request, Result, State};
use winhook::iobuf::{failed, ConstIoBuf, IoBuf};

use super::Commands;
use card::{FeliCaCard, MifareCard};
use card_file::CardFile;

const DEFAULT_UID: [u8; 4] = [1, 2, 3, 4];

struct Reader {
    host: Host,
    gen: i64,
    mobile_felica: bool,
    proxy_flag: u8,
    authdata_path: String,
    /// Cards other plugins put on the reader.
    cards: State,
    /// Used when there is none.
    card_file: CardFile,
    mifare: MifareCard,
    felica: FeliCaCard,
    last_card: Option<Card>,
    card_detected: Event,
    card_removed: Event,
    led_changed: Event,
    radio_changed: Event,
    reset: Event,
}

impl Reader {
    /// Loads `card` into the card emulator and describes it: type (0x10 MIFARE, 0x20 FeliCa),
    /// ID length, ID. `None` if it is invalid.
    fn present(&mut self, card: Card) -> Option<Vec<u8>> {
        let uid = match card {
            Card::Aime { luid, uid } => {
                if failed(self.mifare.populate_aime(&luid)) {
                    return None;
                }
                uid
            }
            Card::Mifare { blocks, uid } => {
                self.mifare.populate_raw_blocks(&blocks);
                uid
            }
            Card::Felica { idm, pmm } => {
                self.felica.idm = u64::from_be_bytes(idm);
                self.felica.pmm = match pmm {
                    Some(pmm) => u64::from_be_bytes(pmm),
                    None => FeliCaCard::amusement_ic_pmm(self.mobile_felica),
                };
                return Some([&[0x20, 16][..], &idm, &self.felica.pmm.to_be_bytes()].concat());
            }
        };
        Some([&[0x10, 4][..], &uid.unwrap_or(DEFAULT_UID)].concat())
    }

    /// Reply: card count, then the card.
    fn poll(&mut self, cmd: &mut Request) -> Outcome {
        let mut cards = Vec::new();
        self.cards.for_each(|data| cards.extend(Card::from_bytes(data)));
        if cards.is_empty() {
            cards.extend(self.card_file.read());
        }
        let found = cards.into_iter().find_map(|card| Some((card, self.present(card)?)));
        match &found {
            Some((_, description)) => {
                cmd.reply(&[1]);
                cmd.reply(description);
            }
            None => cmd.reply(&[0]),
        }
        let card = found.map(|(card, _)| card);
        if card != self.last_card {
            self.last_card = card;
            match card {
                Some(card) => self.card_detected.publish(&card.to_bytes()),
                None => self.card_removed.publish(&[]),
            }
        }
        Handled
    }

    fn read_block(&self, block: u8) -> Option<[u8; 16]> {
        let mut data = [0; 16];
        let offset = match block {
            0..=3 => return Some(self.mifare.read_block(block)),
            // E-money authentication: one plain block, the others from a file.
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

    /// Request: IDm[8], then a FeliCa packet starting with its length byte. Reply: same, no IDm.
    fn felica_transact(&mut self, cmd: &mut Request) -> Outcome {
        let packet = cmd.data.get(8..).unwrap_or_default();
        let Some((&len, request)) = packet.split_first() else {
            return Failed(E_FAIL);
        };
        if len as usize != packet.len() {
            return Failed(E_FAIL);
        }
        let mut reply = vec![0; cmd.capacity()];
        let mut out = IoBuf::new(&mut reply);
        out.pos = 1;
        let hr = self.felica.transact(&mut ConstIoBuf::new(request), &mut out);
        let len = out.pos;
        if failed(hr) {
            return Failed(hr);
        }
        reply[0] = len as u8;
        cmd.reply(&reply[..len]);
        Handled
    }
}

pub fn init(host: Host, device: Device) -> Result<()> {
    let config = host.config().section("nfc");
    let export = host.export("nfc")?;
    let nfc = Commands::new(
        device,
        Reader {
            host,
            gen: config.int("gen", 3),
            mobile_felica: config.bool("mobile_felica", false),
            proxy_flag: config.int("proxy_flag", 2) as u8,
            authdata_path: config.string("authdata_path", r"DEVICE\authdata.bin"),
            cards: export.state("card")?,
            card_file: CardFile::new(host, &config.section("card_file")),
            mifare: MifareCard::default(),
            felica: FeliCaCard::default(),
            last_card: None,
            card_detected: export.event("card_detected")?,
            card_removed: export.event("card_removed")?,
            led_changed: export.event("led_changed")?,
            radio_changed: export.event("radio_changed")?,
            reset: export.event("reset")?,
        },
    );

    nfc.on("get_fw_version", |st, cmd| {
        cmd.reply(match st.gen {
            1 => b"TN32MSEC003S F/W Ver1.2",
            _ => b"\x94",
        });
        Handled
    })?;
    nfc.on("get_hw_version", |st, cmd| {
        cmd.reply(match st.gen {
            1 => b"TN32MSEC003S H/W Ver3.0",
            2 => b"837-15286",
            _ => b"837-15396",
        });
        Handled
    })?;
    nfc.on("radio_on", |st, _| {
        st.radio_changed.publish(&[1]);
        Handled
    })?;
    nfc.on("radio_off", |st, _| {
        st.radio_changed.publish(&[0]);
        Handled
    })?;
    nfc.on("poll", Reader::poll)?;
    nfc.on("mifare_select", |_, cmd| match cmd.data.len() {
        4 => Handled,
        _ => Failed(E_FAIL),
    })?;
    // Request: UID[4], block number. Reply: 16 bytes.
    nfc.on("mifare_read_block", |st, cmd| {
        let &[_, _, _, _, block] = cmd.data else {
            return Failed(E_FAIL);
        };
        let Some(data) = st.read_block(block) else {
            return Failed(E_FAIL);
        };
        cmd.reply(&data);
        Handled
    })?;
    nfc.on("felica_transact", Reader::felica_transact)?;
    for command in [
        "mifare_set_key_aime",
        "mifare_auth_aime",
        "mifare_set_key_bana",
        "mifare_auth_bana",
        "to_update_mode",
        "send_hex_data",
    ] {
        nfc.on(command, |_, _| Handled)?;
    }
    nfc.on("reset", |st, _| {
        st.reset.publish(&[]);
        Handled
    })?;

    nfc.on("led_reset", |_, cmd| {
        cmd.reply(&[0]);
        Handled
    })?;
    nfc.on("set_led", |st, cmd| {
        let Some(rgb) = cmd.data.get(..3) else {
            return Failed(E_FAIL);
        };
        st.led_changed.publish(rgb);
        Handled
    })?;
    nfc.on("led_get_info", |st, cmd| {
        cmd.reply(match st.gen {
            1 => b"15084\xFF\x10\x00\x12",
            _ => b"000-00000\xFF\x11\x40",
        });
        Handled
    })
}

#[cfg(test)]
mod tests {
    use srs_plugin::builtin::Nfc;

    use super::*;
    use crate::builtin::test::Rig;

    type NfcRig = Rig<devices::nfc::Reader>;

    fn rig() -> (NfcRig, Nfc) {
        let config = "[plugin.builtin.nfc.card_file]\nenable = false";
        let rig = Rig::new(config, "SDEZ", devices::nfc::Reader::new);
        let nfc = rig.host.plugin("builtin").import().unwrap();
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
    fn cards_are_polled_and_announced_once() {
        let (rig, nfc) = rig();
        let log = rig.record("nfc", &["card_detected", "card_removed"]);
        assert_eq!(run(&rig, 0, 0x42, &[]), Some((0, vec![0])));
        let luid = [0x01, 0x23, 0x45, 0x67, 0x89, 0x01, 0x23, 0x45, 0x67, 0x89];
        nfc.set_card(Some(Card::aime(luid)));
        for _ in 0..2 {
            assert_eq!(run(&rig, 0, 0x42, &[]), Some((0, vec![1, 0x10, 4, 1, 2, 3, 4])));
        }
        let block2 = run(&rig, 0, 0x52, &[1, 2, 3, 4, 2]).unwrap();
        assert_eq!((block2.0, &block2.1[6..]), (0, &luid[..]));
        nfc.set_card(None);
        run(&rig, 0, 0x42, &[]);
        let events = rig.recorded(&log);
        let names: Vec<_> = events.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(names, ["card_detected", "card_removed"]);
    }

    #[test]
    fn felica_polls_and_transacts() {
        let (rig, nfc) = rig();
        let idm = [1, 2, 3, 4, 5, 6, 7, 8];
        nfc.set_card(Some(Card::Felica { idm, pmm: None }));
        let (_, poll) = run(&rig, 0, 0x42, &[]).unwrap();
        assert_eq!((&poll[..3], &poll[3..11]), (&[1, 0x20, 16][..], &idm[..]));

        // IDm, then: length, polling command, system code, request code, time slot
        let request = [&idm[..], &[6, 0x00, 0xFF, 0xFF, 0, 0]].concat();
        let (status, reply) = run(&rig, 0, 0x71, &request).unwrap();
        assert_eq!((status, reply.len(), &reply[..2]), (0, 18, &[18, 1][..]));
        assert_eq!(run(&rig, 0, 0x71, &request[..13]), Some((1, vec![])));
    }

    #[test]
    fn status_and_reply_follow_the_hardware() {
        let (rig, _) = rig();
        let log = rig.record("nfc", &["led_changed"]);
        assert_eq!(run(&rig, 0, 0x62, &[]), Some((3, vec![])));
        assert_eq!(run(&rig, 0, 0x61, &[0; 0x2B]), Some((0x20, vec![])));
        assert_eq!(run(&rig, 0, 0x99, &[]), Some((1, vec![])));
        assert_eq!(run(&rig, 0, 0x52, &[0, 0, 0, 0, 15]), Some((1, vec![])));
        assert_eq!(run(&rig, 8, 0x81, &[1, 2, 3]), None);
        assert_eq!(rig.recorded(&log)[0].1, [1, 2, 3]);
        assert_eq!(run(&rig, 5, 0x42, &[]), None);
    }
}
