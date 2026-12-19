//! Telling a game by its files, as the plugin of the game describes them
//! (`srs_plugin::game_files::GameFiles`). They come with every dump, set up or not, unlike `ICF1`.
//! This knows how to read kinds of files, and no game.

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
        let parts: Vec<&str> = text.split('.').map(str::trim).collect();
        let [major, minor, release] = parts[..] else { return Err(()) };
        Ok(Self {
            major: major.parse().map_err(drop)?,
            minor: minor.parse().map_err(drop)?,
            release: release.parse().map_err(drop)?,
        })
    }
}

pub fn is_id(s: &str) -> bool {
    s.len() == 4 && s.bytes().all(|b| b.is_ascii_alphanumeric())
}

/// Something that a file of the game says.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Place {
    /// The values of `section.key`s in a `.conf` or `.ini`.
    Conf { file: String, keys: Vec<String> },
    /// The text of elements, such as `version/major`.
    Xml { file: String, keys: Vec<String> },
    /// The one ID of the game that is a string in .NET code.
    Literal { file: String },
}

impl Place {
    /// `<kind> <keys> <file>`, with a comma between keys and `-` for none.
    fn parse(text: &str) -> Option<Self> {
        let mut parts = text.splitn(3, ' ');
        let (kind, keys, file) = (parts.next()?, parts.next()?, parts.next()?.trim().to_string());
        let keys = keys.split(',').filter(|k| *k != "-").map(str::to_string).collect();
        Some(match kind {
            "conf" => Self::Conf { file, keys },
            "xml" => Self::Xml { file, keys },
            "literal" => Self::Literal { file },
            _ => return None,
        })
    }

    /// What is there in the game whose exe is in `dir`, several values with a dot between them.
    fn read(&self, dir: &Path, ids: &[String]) -> Option<String> {
        match self {
            Self::Conf { file, keys } => {
                // These have comments in Japanese, in whatever encoding.
                let text = std::fs::read(dir.join(file)).ok()?;
                let text = String::from_utf8_lossy(&text);
                let all = segatools::parse(text.trim_start_matches('\u{feff}'));
                let get = |key: &String| {
                    let (section, key) = key.rsplit_once('.')?;
                    let same = |s: &str, k: &str| {
                        s.eq_ignore_ascii_case(section) && k.eq_ignore_ascii_case(key)
                    };
                    all.iter().find(|(s, k, _)| same(s, k)).map(|(_, _, value)| value.clone())
                };
                Some(keys.iter().map(get).collect::<Option<Vec<_>>>()?.join("."))
            }
            Self::Xml { file, keys } => {
                let text = std::fs::read_to_string(dir.join(file)).ok()?;
                let get = |key: &String| {
                    let within = |text: &str, tag| within(text, tag).map(str::to_string);
                    key.split('/').try_fold(text.clone(), |text, tag| within(&text, tag))
                };
                Some(keys.iter().map(get).collect::<Option<Vec<_>>>()?.join("."))
            }
            Self::Literal { file } => {
                let code = std::fs::read(dir.join(file)).ok()?;
                only(ids.iter().filter(|id| has_literal(&code, id)))
            }
        }
    }
}

/// What is in the first element `tag` of `text`.
fn within<'a>(text: &'a str, tag: &str) -> Option<&'a str> {
    let (_, rest) = text.split_once(&format!("<{tag}>"))?;
    Some(rest.split_once(&format!("</{tag}>"))?.0)
}

/// The one there is. With several, there is no telling.
fn only<'a>(mut found: impl Iterator<Item = &'a String>) -> Option<String> {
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

/// A game, as its plugin describes it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Game {
    /// Never empty. The first one is what it is if its files do not tell.
    pub ids: Vec<String>,
    /// The service that names its controls.
    pub service: String,
    pub exe: String,
    pub args: String,
    /// The kind of cabinet, such as `ACA1`.
    pub platform: String,
    id: Vec<Place>,
    version: Vec<Place>,
}

impl Game {
    /// The games in the state `srs.games` of `srs`, the one that counts first first.
    pub fn decode(text: &str) -> Vec<Self> {
        let mut games: Vec<Self> = Vec::new();
        for line in text.lines() {
            let (key, value) = line.split_once(' ').unwrap_or((line, ""));
            let value = value.trim();
            if key == "game" {
                games.push(Self { platform: "ACA1".into(), ..Self::default() });
            }
            let Some(game) = games.last_mut() else { continue };
            match key {
                "ids" => game.ids = value.split(' ').map(str::to_string).collect(),
                "service" => game.service = value.into(),
                "exe" => game.exe = value.into(),
                "args" => game.args = value.into(),
                "platform" => game.platform = value.into(),
                "id" => game.id.extend(Place::parse(value)),
                "version" => game.version.extend(Place::parse(value)),
                _ => {}
            }
        }
        games.retain(|game| !game.exe.is_empty() && game.ids.iter().all(|id| is_id(id)));
        games.retain(|game| !game.ids.is_empty());
        games
    }

    /// The ID that the files in `dir`, where the exe is, say.
    pub fn id(&self, dir: &Path) -> Option<String> {
        let found = self.id.iter().filter_map(|place| place.read(dir, &self.ids));
        found.map(|id| id.to_ascii_uppercase()).find(|id| is_id(id))
    }

    pub fn version(&self, dir: &Path) -> Option<Version> {
        self.version.iter().find_map(|place| place.read(dir, &self.ids)?.parse().ok())
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// The games that come with srs, as `srs` says them.
    pub(crate) fn games() -> Vec<Game> {
        let specs = crate::games::ALL.map(|register| crate::loader::builtin_spec(register));
        Game::decode(&crate::core::games_text(&specs))
    }

    fn game(service: &str) -> Game {
        games().into_iter().find(|game| game.service == service).unwrap()
    }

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
    fn a_description_that_is_no_game_is_left_out_and_what_is_not_known_ignored() {
        let text = "game a\nids SDXX SDXY\nservice a\nexe A Game.exe\nargs -x  1\nnew thing\n\
                    id conf main.id some folder/a.conf\nid what - x\n\
                    game b\nids SDXX\n\
                    game c\nids x1\nexe c.exe\n\
                    game d\nexe d.exe\n";
        let games = Game::decode(text);
        let place = Place::Conf { file: "some folder/a.conf".into(), keys: vec!["main.id".into()] };
        assert_eq!(
            games,
            [Game {
                ids: vec!["SDXX".into(), "SDXY".into()],
                service: "a".into(),
                exe: "A Game.exe".into(),
                args: "-x  1".into(),
                platform: "ACA1".into(),
                id: vec![place],
                version: vec![],
            }]
        );
    }

    #[test]
    fn an_id_in_the_code_counts_only_as_a_whole_string_and_alone() {
        let code = code_with(&["Y:/SDEZ/bin/", "SDGA", "COM1"]);
        assert!(has_literal(&code, "SDGA"));
        assert!(!has_literal(&code, "SDEZ"), "it is only part of a path");
        let ids = ["SDGA", "SDGB"].map(String::from);
        assert_eq!(only(ids[..1].iter()), Some("SDGA".into()));
        assert_eq!(only(ids.iter()), None);
        assert_eq!(only([].iter()), None);
    }

    #[test]
    fn chunithm_says_it_next_to_its_exe_or_in_its_data() {
        let root = std::env::temp_dir().join(format!("srs-dump-chunithm-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let (bin, data) = (root.join("bin"), root.join("data").join("A000"));
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::create_dir_all(&data).unwrap();
        let chunithm = game("chusan");
        assert_eq!(chunithm.version(&bin), None);
        std::fs::write(
            data.join("data.conf"),
            "# \n[Version]\nName = CHUNITHM\nVerMajor   = 2\nVerMinor   = 30\nVerRelease = 0\n",
        )
        .unwrap();
        assert_eq!(chunithm.version(&bin).unwrap().to_string(), "2.30.00");
        assert_eq!(chunithm.id(&bin), None);
        // Its comments may be in Shift JIS.
        let mut conf = b"# \x83o\x81[\x83W\x83\x87\x83\x93\r\n".to_vec();
        conf.extend_from_slice(
            b"[Version]\r\nVerMajor = 2\r\nVerMinor = 55\r\nVerRelease = 1\r\n\
              [Project]\r\nGameID = SDGS\r\n[Cvt]\r\nVerMajor = 9\r\n",
        );
        std::fs::write(bin.join("project.conf"), conf).unwrap();
        assert_eq!(chunithm.version(&bin).unwrap().to_string(), "2.55.01");
        assert_eq!(chunithm.id(&bin).as_deref(), Some("SDGS"));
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
        assert_eq!(game("mai2").version(&dir).unwrap().to_string(), "1.70.00");
        assert_eq!(game("mu3").version(&dir), None);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
