//! The card from `aime.txt` (or `felica.txt`), on the reader while a key is held.

use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use srs_plugin::builtin::Card;
use srs_plugin::{config, Ctx};

use crate::emulate::keys::Key;

config! {
    #[name(en = "Scan key and card files", zh = "刷卡键与卡号文件", ja = "スキャンキーとカードファイル")]
    #[doc(
        en = "While the scan key is held, the card of the card files is on the reader.",
        zh = "按住刷卡键时，卡号文件里的卡就放在读卡器上。",
        ja = "スキャンキーを押している間、カードファイルのカードがリーダーに置かれます。",
    )]
    pub struct Settings {
        #[name(en = "On", zh = "启用", ja = "有効")]
        enable: bool = true,
        #[name(en = "Scan key", zh = "刷卡键", ja = "スキャンキー")]
        #[doc(
            en = "A key such as Enter or F5, or a code such as 0x0D.",
            zh = "按键名如 Enter、F5，或按键代码如 0x0D。",
            ja = "Enter や F5 のようなキー名、または 0x0D のようなキーコード。",
        )]
        scan_key: Key = "Enter",
        #[name(en = "Aime card file", zh = "Aime 卡号文件", ja = "Aime カードのファイル")]
        #[doc(
            en = "Holds the 20 digits of an Aime card. It comes first if both files are there.",
            zh = "里面写 Aime 卡的 20 位数字。两个文件都在时优先用它。",
            ja = "Aime カードの 20 桁の数字を書きます。両方のファイルがあればこちらが優先です。",
        )]
        aime_path: String = r"DEVICE\aime.txt",
        #[name(en = "Make up a card", zh = "自动生成卡号", ja = "カードを自動作成")]
        #[doc(
            en = "If neither file is there, writes a random Aime card to the Aime card file.",
            zh = "两个文件都不存在时，随机生成一张 Aime 卡写进 Aime 卡号文件。",
            ja = "どちらのファイルもなければ、ランダムな Aime カードを Aime カードのファイルに書きます。",
        )]
        aime_gen: bool = true,
        #[name(en = "FeliCa card file", zh = "FeliCa 卡号文件", ja = "FeliCa カードのファイル")]
        #[doc(
            en = "Holds the IDm of a FeliCa card, 16 hexadecimal digits.",
            zh = "里面写 FeliCa 卡的 IDm，16 位十六进制数。",
            ja = "FeliCa カードの IDm（16 桁の 16 進数）を書きます。",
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

    pub fn read(&self) -> Option<Card> {
        if !self.config.enable || !self.config.scan_key.down() {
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
