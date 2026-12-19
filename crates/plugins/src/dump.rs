//! What the files of a game say about it: its ID and its version. They come with every dump, set up
//! or not, unlike `ICF1`. Each kind of game says it in its own way, see `auto::PROFILES`.

use std::fmt;
use std::path::Path;

use crate::segatools;

/// The version of a game, such as 2.55.00.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Version {
    pub major: u16,
    pub minor: u8,
    pub release: u8,
}

impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{:02}.{:02}", self.major, self.minor, self.release)
    }
}

impl std::str::FromStr for Version {
    type Err = ();

    fn from_str(text: &str) -> Result<Self, ()> {
        let parts: Vec<&str> = text.trim().split('.').collect();
        let [major, minor, release] = parts[..] else { return Err(()) };
        Self::of(major, minor, release).ok_or(())
    }
}

impl Version {
    fn of(major: &str, minor: &str, release: &str) -> Option<Self> {
        Some(Self {
            major: major.trim().parse().ok()?,
            minor: minor.trim().parse().ok()?,
            release: release.trim().parse().ok()?,
        })
    }
}

/// How to tell one kind of game from its files. Both are given the folder of its exe.
pub struct Reader {
    /// The ID, where one exe goes by several.
    pub game_id: fn(&Path) -> Option<String>,
    pub version: fn(&Path) -> Option<Version>,
}

/// `project.conf` next to the exe has both, and the data has the version, too.
pub const CHUNITHM: Reader = Reader {
    game_id: |dir| conf(&dir.join("project.conf"), "project", "gameid").filter(|id| is_id(id)),
    version: |dir| {
        conf_version(&dir.join("project.conf"))
            .or_else(|| conf_version(&dir.parent()?.join("data").join("A000").join("data.conf")))
    },
};

/// The regions of maimai DX share the name of their exe. The ID is a string in their code.
pub const MAIMAI: Reader = Reader {
    game_id: |dir| {
        let code = dir.join("Sinmai_Data").join("Managed").join("Assembly-CSharp.dll");
        let code = std::fs::read(code).ok()?;
        only(["SDEZ", "SDGA", "SDGB"].into_iter().filter(|id| has_literal(&code, id)))
    },
    version: |dir| unity_version(dir, "Sinmai_Data/StreamingAssets/A000"),
};

pub const ONGEKI: Reader = Reader {
    game_id: |_| None,
    version: |dir| unity_version(dir, "mu3_Data/StreamingAssets/GameData/A000"),
};

pub fn is_id(s: &str) -> bool {
    s.len() == 4 && s.bytes().all(|b| b.is_ascii_alphanumeric())
}

/// The one there is. With several, there is no telling.
fn only<'a>(mut found: impl Iterator<Item = &'a str>) -> Option<String> {
    let first = found.next()?;
    found.next().is_none().then(|| first.to_string())
}

/// Whether .NET code has the string `text`, as a whole: in the heap of its strings, each comes
/// after its length in bytes, with one more byte at the end.
fn has_literal(code: &[u8], text: &str) -> bool {
    let mut literal = vec![text.len() as u8 * 2 + 1];
    literal.extend(text.encode_utf16().flat_map(u16::to_le_bytes));
    literal.push(0);
    code.windows(literal.len()).any(|bytes| bytes == literal)
}

/// What `key` in `[section]` of a `.conf` is, both in lower case. These have comments in Japanese,
/// in whatever encoding.
fn conf(path: &Path, section: &str, key: &str) -> Option<String> {
    let text = std::fs::read(path).ok()?;
    let text = String::from_utf8_lossy(&text);
    let values = segatools::parse(text.trim_start_matches('\u{feff}'));
    values.into_iter().find(|(s, k, _)| s == section && k == key).map(|(_, _, value)| value)
}

fn conf_version(path: &Path) -> Option<Version> {
    let get = |key| conf(path, "version", key);
    Version::of(&get("vermajor")?, &get("verminor")?, &get("verrelease")?)
}

/// The version in `DataConfig.xml` of the data that comes with a game made with Unity.
fn unity_version(dir: &Path, data: &str) -> Option<Version> {
    let text = std::fs::read_to_string(dir.join(data).join("DataConfig.xml")).ok()?;
    let within = |text: &str, tag: &str| {
        let (_, rest) = text.split_once(&format!("<{tag}>"))?;
        Some(rest.split_once(&format!("</{tag}>"))?.0.to_string())
    };
    let version = within(&text, "version")?;
    let get = |tag| within(&version, tag);
    Version::of(&get("major")?, &get("minor")?, &get("release")?)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// The part of .NET code that has `texts` as its strings.
    pub(crate) fn code_with(texts: &[&str]) -> Vec<u8> {
        let mut code = vec![0];
        for text in texts {
            code.push(text.len() as u8 * 2 + 1);
            code.extend(text.encode_utf16().flat_map(u16::to_le_bytes));
            code.push(0);
        }
        code
    }

    #[test]
    fn versions_are_written_as_the_games_have_them() {
        let version = Version { major: 2, minor: 5, release: 0 };
        assert_eq!(version.to_string(), "2.05.00");
        assert_eq!("2.05.00".parse(), Ok(version));
        for bad in ["", "2.5", "2.5.0.0", "a.b.c", "2.300.0"] {
            assert!(bad.parse::<Version>().is_err(), "{bad}");
        }
    }

    #[test]
    fn an_id_in_the_code_counts_only_as_a_whole_string_and_alone() {
        let code = code_with(&["Y:/SDEZ/bin/", "SDGA", "COM1"]);
        assert!(has_literal(&code, "SDGA"));
        assert!(!has_literal(&code, "SDEZ"), "it is only part of a path");
        assert_eq!(only(["SDGA"].into_iter()), Some("SDGA".into()));
        assert_eq!(only(["SDGA", "SDGB"].into_iter()), None);
        assert_eq!(only([].into_iter()), None);
    }

    #[test]
    fn chunithm_says_it_next_to_its_exe_or_in_its_data() {
        let root = std::env::temp_dir().join(format!("srs-dump-chunithm-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let (bin, data) = (root.join("bin"), root.join("data").join("A000"));
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::create_dir_all(&data).unwrap();
        assert_eq!((CHUNITHM.version)(&bin), None);
        std::fs::write(
            data.join("data.conf"),
            "# \n[Version]\nName = CHUNITHM\nVerMajor   = 2\nVerMinor   = 30\nVerRelease = 0\n",
        )
        .unwrap();
        assert_eq!((CHUNITHM.version)(&bin).unwrap().to_string(), "2.30.00");
        assert_eq!((CHUNITHM.game_id)(&bin), None);
        // Its comments may be in Shift JIS.
        let mut conf = b"# \x83o\x81[\x83W\x83\x87\x83\x93\r\n".to_vec();
        conf.extend_from_slice(
            b"[Version]\r\nVerMajor = 2\r\nVerMinor = 55\r\nVerRelease = 1\r\n\
              [Project]\r\nGameID = SDGS\r\n[Cvt]\r\nVerMajor = 9\r\n",
        );
        std::fs::write(bin.join("project.conf"), conf).unwrap();
        assert_eq!((CHUNITHM.version)(&bin).unwrap().to_string(), "2.55.01");
        assert_eq!((CHUNITHM.game_id)(&bin).as_deref(), Some("SDGS"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn games_made_with_unity_have_their_version_in_their_data() {
        let dir = std::env::temp_dir().join(format!("srs-dump-unity-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let data = dir.join("Sinmai_Data/StreamingAssets/A000");
        std::fs::create_dir_all(&data).unwrap();
        std::fs::write(
            data.join("DataConfig.xml"),
            "<?xml version=\"1.0\"?>\n<DataConfig>\n  <version>\n    <major>1</major>\n    \
             <minor>70</minor>\n    <release>0</release>\n  </version>\n  <cardMakerVersion>\n    \
             <major>9</major>\n  </cardMakerVersion>\n</DataConfig>",
        )
        .unwrap();
        assert_eq!((MAIMAI.version)(&dir).unwrap().to_string(), "1.70.00");
        assert_eq!((ONGEKI.version)(&dir), None);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
