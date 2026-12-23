//! The card from `aime.txt` (or `felica.txt`), on the reader while `nfc.scan` is active.

use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use srs_plugin::{config, Ctx};
use srs_sega::Card;

config! {
    #[name(en = "Card files", zh = "卡号文件", ja = "カードファイル")]
    #[doc(
        en = "While the scan key is held, the card from the card files is on the reader.",
        zh = "按住刷卡键时，卡号文件中的卡视为放在读卡器上。",
        ja = "スキャンキーを押している間、カードファイルのカードがリーダーに置かれた状態になります。",
    )]
    pub struct Settings {
        #[name(en = "On", zh = "启用", ja = "有効")]
        enable: bool = true,
        #[name(en = "Aime card file", zh = "Aime 卡号文件", ja = "Aime カードのファイル")]
        #[doc(
            en = "Contains the 20-digit number of an Aime card. Takes precedence when both files exist.",
            zh = "内容为 Aime 卡的 20 位卡号。两个文件同时存在时优先使用。",
            ja = "Aime カードの 20 桁の番号を記載します。両方のファイルがある場合はこちらが優先されます。",
        )]
        aime_path: String = r"DEVICE\aime.txt",
        #[name(en = "Make up a card", zh = "自动生成卡号", ja = "カードを自動作成")]
        #[doc(
            en = "When neither file exists, generates a random card number and writes it to the Aime card file.",
            zh = "两个文件都不存在时，随机生成卡号并写入 Aime 卡号文件。",
            ja = "どちらのファイルもない場合、カード番号をランダムに生成して Aime カードのファイルに書き込みます。",
        )]
        aime_gen: bool = true,
        #[name(en = "FeliCa card file", zh = "FeliCa 卡号文件", ja = "FeliCa カードのファイル")]
        #[doc(
            en = "Contains the IDm of a FeliCa card (16 hexadecimal digits).",
            zh = "内容为 FeliCa 卡的 IDm（16 位十六进制数）。",
            ja = "FeliCa カードの IDm（16 桁の 16 進数）を記載します。",
        )]
        felica_path: String = r"DEVICE\felica.txt",
    }
}

pub struct CardFile {
    ctx: Ctx,
    config: Settings,
}

impl CardFile {
    pub fn new(ctx: Ctx, config: Settings) -> Self {
        Self { ctx, config }
    }

    pub fn read(&self, active: bool) -> Option<Card> {
        if !self.config.enable || !active {
            return None;
        }
        if let Some(luid) = read_id(&self.config.aime_path) {
            return Some(Card::aime(luid));
        }
        if let Some(idm) = read_id(&self.config.felica_path) {
            return Some(Card::Felica { idm, pmm: None });
        }
        // Only create a file that is missing; never overwrite one the user got wrong.
        if self.config.aime_gen && !Path::new(&self.config.aime_path).exists() {
            return self.generate_aime().map(Card::aime);
        }
        None
    }

    fn generate_aime(&self) -> Option<[u8; 10]> {
        let path = &self.config.aime_path;
        let now = SystemTime::now().duration_since(UNIX_EPOCH).ok()?;
        let id = random_aime_id(now.as_nanos() as u64);
        if let Some(dir) = Path::new(path).parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        if let Err(e) = std::fs::write(path, &id) {
            self.ctx.log(format!("cannot write '{path}': {e}"));
            return None;
        }
        self.ctx.log(format!("generated a random Aime ID in '{path}'"));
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

/// Starts with 0: those that start with 3 are Banapassports, and newer amdaemon turns down Aime
/// cards that start with anything else.
fn random_aime_id(mut seed: u64) -> String {
    let digits = (1..20).map(|_| {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
        (b'0' + ((seed >> 33) % 10) as u8) as char
    });
    std::iter::once('0').chain(digits).collect()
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
    fn generated_ids_are_bcd_and_start_with_0() {
        let ids: Vec<String> = (0..200).map(|seed| random_aime_id(seed << 33)).collect();
        for id in &ids {
            assert_eq!(id.len(), 20);
            assert!(id.bytes().all(|b| b.is_ascii_digit()) && id.starts_with('0'), "{id}");
        }
        assert!(ids.iter().any(|id| id != &ids[0]));
    }
}
