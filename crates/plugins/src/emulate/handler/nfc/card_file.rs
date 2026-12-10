//! The card from `aime.txt` (or `felica.txt`), on the reader while a key is held.

use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use srs_plugin::builtin::Card;
use srs_plugin::{Config, Host};

use crate::emulate::handler::keys::Key;

pub struct CardFile {
    host: Host,
    scan_key: Key,
    aime_path: String,
    aime_gen: bool,
    felica_path: String,
}

impl CardFile {
    pub fn new(host: Host, config: &Config) -> Self {
        let enable = config.bool("enable", true);
        let scan_key = Key::load(host, config, "scan_key", "Enter");
        Self {
            host,
            scan_key: if enable { scan_key } else { Key(0) },
            aime_path: config.string("aime_path", r"DEVICE\aime.txt"),
            aime_gen: config.bool("aime_gen", true),
            felica_path: config.string("felica_path", r"DEVICE\felica.txt"),
        }
    }

    pub fn read(&self) -> Option<Card> {
        if !self.scan_key.down() {
            return None;
        }
        if let Some(luid) = read_id(&self.aime_path) {
            return Some(Card::aime(luid));
        }
        if let Some(idm) = read_id(&self.felica_path) {
            return Some(Card::Felica { idm, pmm: None });
        }
        // Only create a file that is missing; never overwrite one the user got wrong.
        if self.aime_gen && !Path::new(&self.aime_path).exists() {
            return self.generate_aime().map(Card::aime);
        }
        None
    }

    fn generate_aime(&self) -> Option<[u8; 10]> {
        let path = &self.aime_path;
        let now = SystemTime::now().duration_since(UNIX_EPOCH).ok()?;
        let id = random_aime_id(now.as_nanos() as u64);
        if let Some(dir) = Path::new(path).parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        if let Err(e) = std::fs::write(path, &id) {
            self.host.log(format!("cannot write '{path}': {e}"));
            return None;
        }
        self.host.log(format!("generated a random Aime ID in '{path}'"));
        parse_id(&id)
    }
}

fn parse_id<const N: usize>(text: &str) -> Option<[u8; N]> {
    let digits: Vec<u8> = text.chars().filter_map(|c| c.to_digit(16).map(|d| d as u8)).collect();
    let mut id = [0; N];
    for (i, byte) in id.iter_mut().enumerate() {
        *byte = digits.get(i * 2)? << 4 | digits.get(i * 2 + 1)?;
    }
    Some(id)
}

fn read_id<const N: usize>(path: &str) -> Option<[u8; N]> {
    parse_id(&std::fs::read_to_string(path).ok()?)
}

fn random_aime_id(mut seed: u64) -> String {
    (0..20)
        .map(|i| {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            // Games mistake Aime IDs starting with 3 for Banapassports.
            match (seed >> 33) % 10 {
                3 if i == 0 => '0',
                digit => (b'0' + digit as u8) as char,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_ids() {
        assert_eq!(parse_id("01 23\r\n"), Some([0x01, 0x23]));
        assert_eq!(parse_id::<2>("012"), None);
    }

    #[test]
    fn generated_ids_are_bcd_and_not_banapass() {
        for seed in 0..200 {
            let id = random_aime_id(seed << 33);
            assert_eq!(id.len(), 20);
            assert!(id.bytes().all(|b| b.is_ascii_digit()) && !id.starts_with('3'));
        }
    }
}
