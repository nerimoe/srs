//! Built-in `system` plugin: the settings that the board of a cabinet keeps, which the game reads
//! from `sysfile.dat` on the drive of the system files: free play, and the DIP switches as plugins
//! have set them (`Srs::dipsw`). It writes them there when a game connects, before the game reads
//! them. Where the file is follows from the state `paths` of `srs`.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use srs_plugin::{config, Ctx, Plugin, Result, Srs, Update};
use winhook::path::{parse_line, redirect};

use crate::icf::crc32;

/// On a cabinet.
const FILE: &str = r"E:\sysfile.dat";
const SIZE: usize = 0x6000;
/// Everything is in blocks of this size, each with a CRC32 of the rest of it at its start, and
/// there twice: again `COPY` bytes further on.
const BLOCK: usize = 0x200;
const COPY: usize = 0x3000;
const CREDIT: usize = 0;
const DIPSW: usize = 0x2800;

config! {
    #[name(en = "Cabinet", zh = "机台", ja = "筐体")]
    #[doc(
        en = "Settings of the board of the cabinet. Its DIP switches follow from the kind of cabinet and from [amdaemon] delivery. When turned off, the game's own settings are kept.
              Takes effect when the game starts again.",
        zh = "机台主板的设置。主板上的 DIP 开关由机台类型和 [amdaemon] 的 delivery 决定。关闭时沿用游戏原有的设置。
              重新启动游戏后生效。",
        ja = "筐体の基板の設定。基板の DIP スイッチは筐体の種類と [amdaemon] の delivery で決まります。オフにすると、ゲーム本来の設定を使います。
              ゲームの再起動後に反映されます。",
    )]
    pub struct Settings {
        #[name(en = "Free play", zh = "免费游玩", ja = "フリープレイ")]
        #[doc(
            en = "Play without inserting coins.",
            zh = "无需投币即可游玩。",
            ja = "コインを入れずに遊べます。",
        )]
        freeplay: bool = false,
    }
}

/// Sets byte `at` of the block at `block`, in both copies of it.
fn set(data: &mut [u8], block: usize, at: usize, value: u8) {
    let mut bytes = data[block..][..BLOCK].to_vec();
    bytes[at] = value;
    let crc = crc32(&bytes[4..]);
    bytes[..4].copy_from_slice(&crc.to_le_bytes());
    for copy in [block, block + COPY] {
        data[copy..][..BLOCK].copy_from_slice(&bytes);
    }
}

/// Where `lines`, which are those of `paths` of `srs`, lead `path`: by the longest start of it.
fn find(lines: &str, path: &str) -> Option<PathBuf> {
    let mut rules: Vec<_> = lines.lines().filter_map(|line| parse_line(line).ok()).collect();
    rules.sort_by_key(|(from, _)| std::cmp::Reverse(from.len()));
    rules.iter().find_map(|(from, to)| redirect(path, from, to)).map(PathBuf::from)
}

fn write(path: &Path, freeplay: bool, dipsw: u8) -> std::result::Result<(), String> {
    let Ok(old) = std::fs::read(path) else {
        return Err(
            "it is not there yet: the game makes it, and has these from its next start".into()
        );
    };
    if old.len() != SIZE {
        return Err(format!(
            "it has {:#x} bytes instead of {SIZE:#x}, so it stays as it is",
            old.len()
        ));
    }
    let mut data = old.clone();
    set(&mut data, CREDIT, 10, u8::from(freeplay));
    set(&mut data, DIPSW, 8, dipsw);
    // Every process of the game connects, and one may have it open by then.
    match data == old {
        true => Ok(()),
        false => std::fs::write(path, data).map_err(|e| e.to_string()),
    }
}

pub struct System {
    freeplay: Arc<Mutex<bool>>,
}

impl Plugin for System {
    const NAME: &'static str = "system";
    const CATEGORY: srs_plugin::Category = srs_sega::category::CABINET;
    const FORMERLY: &'static [&'static str] = &["srs.system"];
    type Config = Settings;
    type Uses = Srs;

    fn start(ctx: Ctx, settings: Settings, srs: Srs) -> Result<Self> {
        let freeplay = Arc::new(Mutex::new(settings.freeplay));
        let (wanted, paths) = (freeplay.clone(), srs.state("paths")?);
        let switches = (1..=8).map(|n| srs.dipsw(n)).collect::<Result<Vec<_>>>()?;
        srs.on_handshake(move || {
            let lines = paths.value(|v| String::from_utf8_lossy(v.unwrap_or(&[])).into_owned());
            // Without that drive, the game is at a real one.
            let Some(path) = find(&lines, FILE) else { return };
            let mut bits = 0;
            for (i, switch) in switches.iter().enumerate() {
                // Those that nobody sets are off, but for the first.
                let on =
                    switch.0.value(|v| v.map_or(i == 0, |v| v.first().is_some_and(|b| *b != 0)));
                bits |= u8::from(on) << i;
            }
            let freeplay = *wanted.lock().unwrap();
            match write(&path, freeplay, bits) {
                Ok(()) => ctx.log(format!("DIP switches {bits:#010b}, free play {freeplay}")),
                Err(why) => ctx.log(format!("{}: {why}", path.display())),
            }
        })?;
        Ok(Self { freeplay })
    }

    /// The game reads it as it starts; the next one gets these.
    fn update(&mut self, _: Ctx, settings: Settings) -> Result<Update> {
        *self.freeplay.lock().unwrap() = settings.freeplay;
        Ok(Update::Applied)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_file_is_where_the_drive_leads() {
        let lines = "Y: D:\\appdata\\\nE: D:\\some amfs\\\nE:\\sysfile.datx D:\\no\n";
        assert_eq!(find(lines, FILE), Some(PathBuf::from(r"D:\some amfs\sysfile.dat")));
        assert_eq!(find("Y: D:\\appdata\\\n", FILE), None);
    }

    #[test]
    fn both_copies_of_both_blocks_change_and_nothing_else() {
        let dir = std::env::temp_dir().join(format!("srs-system-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("sysfile.dat");
        assert!(write(&path, true, 1).unwrap_err().contains("not there yet"));
        std::fs::write(&path, [7; 16]).unwrap();
        assert!(write(&path, true, 1).unwrap_err().contains("0x10 bytes"));
        assert_eq!(std::fs::read(&path).unwrap(), [7; 16]);

        let before: Vec<u8> = (0..SIZE).map(|i| (i / 7) as u8).collect();
        std::fs::write(&path, &before).unwrap();
        write(&path, true, 0b101).unwrap();
        let after = std::fs::read(&path).unwrap();
        for (block, at, value) in [(CREDIT, 10, 1), (DIPSW, 8, 0b101)] {
            let bytes = &after[block..][..BLOCK];
            assert_eq!(bytes[at], value);
            assert_eq!(bytes[..4], crc32(&bytes[4..]).to_le_bytes());
            assert_eq!(bytes, &after[block + COPY..][..BLOCK]);
            let changed = (4..BLOCK).filter(|i| bytes[*i] != before[block + i]);
            assert!(changed.into_iter().all(|i| i == at));
        }
        assert_eq!(after[BLOCK..DIPSW], before[BLOCK..DIPSW]);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
