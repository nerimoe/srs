//! Reads what a plugin says of itself as text, see `srs_plugin::manifest`.

use srs_plugin::abi;
use winhook::toml::{TomlDoc, TomlValue};

use crate::config::{Level, Setting, Text, SECTION};
use crate::instances::Category;

/// What a plugin says of itself when it registers.
#[derive(Debug, Default)]
pub struct Manifest {
    pub name: String,
    pub version: String,
    pub update_url: String,
    pub min_srs: String,
    pub games: Vec<String>,
    pub provides: Vec<String>,
    pub uses: Vec<String>,
    pub resident: bool,
    pub game_files: Vec<String>,
    pub category: Category,
    pub settings: Vec<Setting>,
    /// Keys that this srs does not know, which it leaves out.
    pub unknown: Vec<String>,
}

const ABOUT: &str = "about";
const CATEGORY: &str = "category";

/// `text` as TOML. `Err` says which line cannot be read.
fn parse(text: &str) -> Result<TomlDoc, String> {
    let doc = TomlDoc::parse(text);
    match doc.unread().into_iter().next() {
        Some(why) => Err(format!("in what it says of itself, {why}")),
        None => Ok(doc),
    }
}

pub fn read(text: &str) -> Result<Manifest, String> {
    let doc = parse(text)?;
    let category = doc.table(CATEGORY);
    let texts = category
        .keys()
        .iter()
        .filter(|key| *key != "order")
        .filter_map(|lang| Some((lang.clone(), category.get(lang)?.as_str()?.to_string())));
    let category = Category {
        texts: texts.collect(),
        order: category.get_int("order", 0).clamp(0, u32::MAX.into()) as u32,
    };
    let (settings, mut unknown) = settings(&doc);
    let said = Manifest {
        name: doc.get_str("name", ""),
        version: doc.get_str("version", ""),
        update_url: doc.get_str("update_url", ""),
        min_srs: doc.get_str("min_srs", ""),
        games: doc.get_string_list("games"),
        provides: doc.get_string_list("provides"),
        uses: doc.get_string_list("uses"),
        resident: doc.get_bool("resident", false),
        game_files: doc.get_string_list("game_files"),
        category,
        settings,
        unknown: Vec::new(),
    };
    let known = |key: &&str| [ABOUT, CATEGORY].iter().any(|table| in_table(key, table).is_some());
    unknown.extend(doc.unused_keys().into_iter().filter(|key| !known(key)).map(String::from));
    Ok(Manifest { unknown, ..said })
}

/// The settings that the tables `[about.<key>]` of `text` describe, as a plugin describes those
/// that it only knows of while it runs.
pub fn about(text: &str) -> Result<Vec<Setting>, String> {
    Ok(settings(&parse(text)?).0)
}

/// `key` without `table.`, or empty if it is `table` itself.
fn in_table<'a>(key: &'a str, table: &str) -> Option<&'a str> {
    key.strip_prefix(table)?.strip_prefix('.')
}

/// What the tables `[about]` and `[about.<key>]` describe, in their order, and what of them this
/// srs does not know.
fn settings(doc: &TomlDoc) -> (Vec<Setting>, Vec<String>) {
    let (mut all, mut unknown): (Vec<(Setting, bool)>, Vec<String>) = (Vec::new(), Vec::new());
    for whole in doc.keys() {
        let Some(rest) = in_table(whole, ABOUT) else { continue };
        let (key, what) = rest.rsplit_once('.').unwrap_or(("", rest));
        let Some(value) = doc.get(whole) else { continue };
        let at = all.iter().position(|(s, _)| s.key == key).unwrap_or_else(|| {
            // A section, until it says that it is a setting.
            all.push((Setting { key: key.into(), kind: SECTION, ..Setting::any() }, false));
            all.len() - 1
        });
        let (setting, typed) = &mut all[at];
        match (what, value) {
            ("type", TomlValue::Str(word)) => match kind(word) {
                Some(kind) => (setting.kind, *typed) = (kind, true),
                None => unknown.push(format!("{whole} = \"{word}\"")),
            },
            ("default", value) => {
                if !*typed {
                    setting.kind = kind_of(value);
                }
                setting.default = Some(value.clone());
            }
            ("min", TomlValue::Int(n)) => setting.range.0 = *n,
            ("max", TomlValue::Int(n)) => setting.range.1 = *n,
            ("level", TomlValue::Str(word)) => match word.as_str() {
                "normal" => setting.level = Level::Normal,
                "advanced" => setting.level = Level::Advanced,
                "hidden" => setting.level = Level::Hidden,
                _ => unknown.push(format!("{whole} = \"{word}\"")),
            },
            ("secret", TomlValue::Bool(secret)) => setting.secret = *secret,
            // Anything else is a language: what it is called there, and what it does.
            (lang, TomlValue::Array(words)) => {
                let word = |n: usize| words.get(n).and_then(TomlValue::as_str).unwrap_or_default();
                let (name, doc) = (word(0).to_string(), word(1).to_string());
                setting.add_text(Text { lang: lang.into(), name, doc });
            }
            _ => unknown.push(whole.clone()),
        }
    }
    (all.into_iter().map(|(setting, _)| setting).collect(), unknown)
}

/// What `type` says.
fn kind(word: &str) -> Option<u8> {
    Some(match word {
        "bool" => abi::VALUE_BOOL,
        "int" => abi::VALUE_INT,
        "string" => abi::VALUE_STR,
        "list" => abi::VALUE_LIST,
        "any" => abi::VALUE_ANY,
        "section" => SECTION,
        _ => return None,
    })
}

/// What a setting is that only says its default.
fn kind_of(value: &TomlValue) -> u8 {
    match value {
        TomlValue::Bool(_) => abi::VALUE_BOOL,
        TomlValue::Int(_) => abi::VALUE_INT,
        TomlValue::Str(_) => abi::VALUE_STR,
        TomlValue::Array(_) => abi::VALUE_LIST,
    }
}

#[cfg(test)]
mod tests {
    use srs_plugin::manifest::Manifest as Written;
    use srs_plugin::settings::{Section, Setting as Described, Table, Value};

    use super::*;

    srs_plugin::config! {
        #[name(en = "Keys", zh = "按键")]
        struct Keys {
            test: String = "F1",
        }
    }

    /// What the SDK writes is what srs reads, whatever is in the texts.
    #[test]
    fn what_a_plugin_writes_of_itself_is_what_srs_reads() {
        let nasty = "a \"quoted\" [list], a # that is no comment, a = sign\nand a 'second' line\\";
        let mut settings = vec![
            Described::section("").text("en", "Example", nasty).text("zh", "例子", "做什么"),
            Described::new("port", Some("COM5".to_string())).text("en", "Port", "Where it is."),
            Described::new("count", Some(3u8)).advanced(),
            Described::new::<String>("token", None).secret().hidden(),
            Described::new("names", Some(vec!["a, b".to_string(), "]".to_string()])),
            Described::new("on", Some(true)),
        ];
        settings.extend(<Section<Keys>>::describe("keyboard", &Default::default(), None));
        settings.extend(<Table<String>>::describe("urls", &Default::default(), None));
        let written = Written {
            name: "example".into(),
            version: "1.2.0".into(),
            update_url: "https://example.com/u.json".into(),
            min_srs: "0.5.0".into(),
            games: vec!["SDEZ".into(), "SDHD".into()],
            provides: vec!["example".into()],
            uses: vec!["nfc".into(), "mux.nfc".into()],
            resident: true,
            game_files: vec!["exe Sinmai.exe\nfile a\\b".into()],
            category: Some((
                30,
                vec![("en".into(), "Lights".into()), ("zh".into(), "灯光".into())],
            )),
            settings: settings.clone(),
        };
        let read = read(&written.text()).unwrap();
        assert_eq!(read.unknown, Vec::<String>::new());
        assert_eq!(
            (read.name, read.version, read.update_url, read.min_srs),
            (written.name, written.version, written.update_url, written.min_srs)
        );
        assert_eq!(
            (read.games, read.provides, read.uses, read.resident, read.game_files),
            (written.games, written.provides, written.uses, true, written.game_files)
        );
        let (order, texts) = written.category.unwrap();
        assert_eq!(read.category, Category { order, texts });

        // Each setting as it was described, and in that order.
        let keys = |keys: Vec<&str>| keys.into_iter().map(String::from).collect::<Vec<_>>();
        assert_eq!(
            read.settings.iter().map(|s| s.key.clone()).collect::<Vec<_>>(),
            keys(vec![
                "",
                "port",
                "count",
                "token",
                "names",
                "on",
                "keyboard",
                "keyboard.test",
                "urls",
                "urls.*"
            ])
        );
        for (read, said) in read.settings.iter().zip(&settings) {
            let default = said.default.as_ref().map(|d| TomlValue::decode(&encoded(d)).unwrap());
            let texts = |lang: &str| said.about.texts.iter().find(|t| t.lang == lang).cloned();
            assert_eq!((read.kind, &read.default), (said.kind, &default), "{}", read.key);
            // Only numbers have one.
            if said.kind == abi::VALUE_INT {
                assert_eq!(read.range, said.range, "{}", read.key);
            }
            assert_eq!((read.level, read.secret), (said.about.level, said.about.secret));
            assert_eq!(read.texts.len(), said.about.texts.len(), "{}", read.key);
            for text in &read.texts {
                assert_eq!(Some(text), texts(&text.lang).as_ref(), "{}", read.key);
            }
        }
        assert_eq!(read.settings[0].texts[0].doc, nasty);
    }

    /// As srs gives a plugin the value of a setting.
    fn encoded(raw: &srs_plugin::settings::Raw) -> Vec<u8> {
        use srs_plugin::settings::Raw;
        match raw {
            Raw::Bool(b) => TomlValue::Bool(*b),
            Raw::Int(n) => TomlValue::Int(*n),
            Raw::Str(s) => TomlValue::Str(s.clone()),
            Raw::List(items) => TomlValue::Array(
                items.iter().map(|item| TomlValue::decode(&encoded(item)).unwrap()).collect(),
            ),
        }
        .encode()
    }

    /// What a plugin in C writes out: a default says what a setting is, a table without one is
    /// the text of a section, and srs says what it does not know.
    #[test]
    fn a_manifest_written_by_hand_is_read_and_what_is_not_known_is_told() {
        let text = "uses = ['nfc']\nfuture = 1\n\
                    [about]\nen = ['Lights', 'Shows them.']\n\
                    [about.show]\ndefault = true\nzh = ['显示', '']\nshade = 'dark'\n\
                    [about.token]\ntype = 'string'\nlevel = 'secretive'\n";
        let read = read(text).unwrap();
        assert_eq!(read.uses, ["nfc"]);
        assert_eq!(
            read.unknown,
            ["about.show.shade", "about.token.level = \"secretive\"", "future"]
        );
        let kinds: Vec<(&str, u8)> =
            read.settings.iter().map(|s| (s.key.as_str(), s.kind)).collect();
        assert_eq!(kinds, [("", SECTION), ("show", abi::VALUE_BOOL), ("token", abi::VALUE_STR)]);
        assert_eq!(read.settings[1].default, Some(TomlValue::Bool(true)));

        let why = super::read("name = example\n").unwrap_err();
        assert!(why.contains("line 1") && why.contains("'name'"), "{why}");
    }
}
