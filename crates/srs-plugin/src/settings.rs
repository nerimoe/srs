//! Settings of a plugin: what is in `[<name>]` of the config, as a struct.

use std::ffi::c_void;
use std::ops::Deref;

use crate::{abi, c_str, write_to_vec, Ctx};

/// A value as it is in the config.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Raw {
    Bool(bool),
    Int(i64),
    Str(String),
    List(Vec<Raw>),
}

impl Raw {
    pub(crate) fn encode(&self) -> Vec<u8> {
        match self {
            Self::Bool(b) => vec![abi::VALUE_BOOL, *b as u8],
            Self::Int(n) => [&[abi::VALUE_INT][..], &n.to_le_bytes()].concat(),
            Self::Str(s) => [&[abi::VALUE_STR][..], s.as_bytes()].concat(),
            Self::List(items) => {
                let mut out = vec![abi::VALUE_LIST];
                for item in items.iter().map(Raw::encode) {
                    out.extend_from_slice(&(item.len() as u32).to_le_bytes());
                    out.extend_from_slice(&item);
                }
                out
            }
        }
    }

    fn decode(data: &[u8]) -> Option<Self> {
        let (&tag, mut rest) = data.split_first()?;
        Some(match tag {
            abi::VALUE_BOOL => Self::Bool(*rest.first()? != 0),
            abi::VALUE_INT => Self::Int(i64::from_le_bytes(rest.try_into().ok()?)),
            abi::VALUE_STR => Self::Str(String::from_utf8(rest.to_vec()).ok()?),
            abi::VALUE_LIST => {
                let mut items = Vec::new();
                while let Some((len, more)) = rest.split_first_chunk::<4>() {
                    let (item, more) = more.split_at_checked(u32::from_le_bytes(*len) as usize)?;
                    items.push(Self::decode(item)?);
                    rest = more;
                }
                Self::List(items)
            }
            _ => return None,
        })
    }
}

/// What a setting or a section is called, and what it does, in one language.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Text {
    /// `en`, `zh`, `ja`, ...
    pub lang: String,
    /// Short, as a title.
    pub name: String,
    /// What it does, and what happens if it is changed. Lines are separated by `\n`.
    pub doc: String,
}

/// How much users have to know about a setting before they change it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    #[default]
    Normal,
    /// Written to the config with a warning not to change it without knowing what it does.
    Advanced,
    /// Not written to the config.
    Hidden,
}

/// What users are told about a setting or a section.
#[derive(Clone, Debug, Default)]
pub struct About {
    pub texts: Vec<Text>,
    pub level: Level,
    /// A token, a password or the like: nobody is told what it is set to.
    pub secret: bool,
}

impl About {
    /// `abi::SETTING_*`
    pub(crate) fn flags(&self) -> u32 {
        let level = match self.level {
            Level::Normal => 0,
            Level::Advanced => abi::SETTING_ADVANCED,
            Level::Hidden => abi::SETTING_HIDDEN,
        };
        level | if self.secret { abi::SETTING_SECRET } else { 0 }
    }

    fn text(&mut self, lang: &str) -> &mut Text {
        match self.texts.iter().position(|t| t.lang == lang) {
            Some(at) => &mut self.texts[at],
            None => {
                let text = Text { lang: lang.into(), name: String::new(), doc: String::new() };
                self.texts.push(text);
                self.texts.last_mut().unwrap()
            }
        }
    }

    pub fn name(&mut self, lang: &str, name: &str) -> &mut Self {
        self.text(lang).name = name.trim().to_string();
        self
    }

    /// Indentation and blank lines around it are taken away, so it may be written as it reads.
    pub fn doc(&mut self, lang: &str, doc: &str) -> &mut Self {
        let lines: Vec<&str> = doc.lines().map(str::trim).collect();
        self.text(lang).doc = lines.join("\n").trim_matches('\n').to_string();
        self
    }
}

/// Not a value, but a section with a text of its own, such as `keyboard`, or `""` for the plugin.
pub const SECTION: u8 = u8::MAX;

/// Describes a setting, so that srs can check the config and fill in defaults.
#[derive(Clone, Debug)]
pub struct Setting {
    /// Relative to the plugin's section, e.g. `port` or `keyboard.test`. `*` stands for any, and
    /// `urls.*` for any of `[<name>.urls]`: srs gives those to the plugin as they are, which sees
    /// to what they are itself.
    pub key: String,
    /// One of `abi::VALUE_*`, or [`SECTION`].
    pub kind: u8,
    pub default: Option<Raw>,
    /// For numbers.
    pub range: (i64, i64),
    pub about: About,
}

impl Setting {
    pub fn new<T: Value>(key: impl Into<String>, default: Option<T>) -> Self {
        Self {
            key: key.into(),
            kind: T::KIND,
            default: default.map(|d| d.to_raw()),
            range: T::RANGE,
            about: About::default(),
        }
    }

    /// The text of a section such as `keyboard`, or `""` for the plugin's own.
    pub fn section(key: impl Into<String>) -> Self {
        let about = About::default();
        Self { key: key.into(), kind: SECTION, default: None, range: (0, 0), about }
    }

    /// What it is called and what it does in the language `lang`, e.g. `en`.
    pub fn text(mut self, lang: &str, name: &str, doc: &str) -> Self {
        self.about.name(lang, name).doc(lang, doc);
        self
    }

    pub fn advanced(mut self) -> Self {
        self.about.level = self.about.level.max(Level::Advanced);
        self
    }

    pub fn hidden(mut self) -> Self {
        self.about.level = Level::Hidden;
        self
    }

    /// A token, a password or the like, see [`About::secret`].
    pub fn secret(mut self) -> Self {
        self.about.secret = true;
        self
    }

    fn with(mut self, about: &About) -> Self {
        self.about.secret |= about.secret;
        for text in &about.texts {
            self.about.name(&text.lang, &text.name).doc(&text.lang, &text.doc);
        }
        self.about.level = self.about.level.max(about.level);
        self
    }
}

/// The settings of a running plugin, or a section of them.
#[derive(Clone)]
pub struct Settings {
    ctx: Ctx,
    prefix: String,
}

impl Settings {
    pub(crate) fn of(ctx: Ctx) -> Self {
        Self { ctx, prefix: String::new() }
    }

    pub fn section(&self, name: &str) -> Self {
        Self { ctx: self.ctx, prefix: format!("{}{name}.", self.prefix) }
    }

    /// What is set, or the default if the plugin has described this setting.
    pub fn raw(&self, key: &str) -> Option<Raw> {
        let key = c_str(&format!("{}{key}", self.prefix));
        let mut out = Vec::new();
        let sink = &mut out as *mut Vec<u8> as *mut c_void;
        let H(ctx) = self.ctx.0;
        let get = self.ctx.0.api().get_setting;
        let found = unsafe { get(ctx, key.as_ptr(), write_to_vec, sink) } != 0;
        found.then(|| Raw::decode(&out)).flatten()
    }

    /// `None` if it is not set, or not usable.
    pub fn get<T: Value>(&self, key: &str) -> Option<T> {
        T::from_raw(&self.raw(key)?)
            .inspect_err(|why| self.ctx.log(format!("setting {}{key}: {why}", self.prefix)))
            .ok()
    }

    /// Everything that is set in this section, e.g. `port` or `keyboard.test`.
    pub fn keys(&self) -> Vec<String> {
        let mut out = Vec::new();
        let sink = &mut out as *mut Vec<u8> as *mut c_void;
        unsafe { (self.ctx.0.api().setting_keys)(self.ctx.0 .0, write_to_vec, sink) };
        let text = String::from_utf8_lossy(&out);
        text.lines().filter_map(|key| key.strip_prefix(&self.prefix)).map(String::from).collect()
    }
}

use crate::H;

/// A type that a setting can have. Implement [`Self::KIND`], [`Self::from_raw`] and
/// [`Self::to_raw`] for types of your own.
pub trait Value: Sized {
    const KIND: u8;
    const RANGE: (i64, i64) = (i64::MIN, i64::MAX);

    /// `Err` says what is wrong with it.
    fn from_raw(raw: &Raw) -> Result<Self, String>;
    fn to_raw(&self) -> Raw;

    #[doc(hidden)]
    fn describe(key: &str, about: &About, default: Option<Self>) -> Vec<Setting> {
        vec![Setting::new(key, default).with(about)]
    }

    #[doc(hidden)]
    fn read(settings: &Settings, key: &str, default: Option<Self>) -> Self {
        settings.get(key).or(default).expect("`config!` demands a default")
    }
}

/// Types that don't need a default in [`config!`](crate::config).
pub trait NoDefault: Value {}

macro_rules! value {
    ($($t:ty, $kind:ident, $raw:ident;)+) => {$(
        impl Value for $t {
            const KIND: u8 = abi::$kind;
            fn from_raw(raw: &Raw) -> Result<Self, String> {
                match raw {
                    Raw::$raw(value) => Ok(value.clone()),
                    _ => Err("it has the wrong type".into()),
                }
            }
            fn to_raw(&self) -> Raw {
                Raw::$raw(self.clone())
            }
        }
        impl IntoSetting<$t> for $t {
            fn into_setting(self) -> $t {
                self
            }
        }
    )+};
}

macro_rules! number {
    ($($t:ty)+) => {$(
        impl Value for $t {
            const KIND: u8 = abi::VALUE_INT;
            const RANGE: (i64, i64) = (<$t>::MIN as i64, {
                if <$t>::MAX as u64 > i64::MAX as u64 { i64::MAX } else { <$t>::MAX as i64 }
            });
            fn from_raw(raw: &Raw) -> Result<Self, String> {
                match raw {
                    Raw::Int(n) => (*n).try_into().map_err(|_| format!("{n} is out of range")),
                    _ => Err("it has the wrong type".into()),
                }
            }
            fn to_raw(&self) -> Raw {
                Raw::Int(i64::try_from(*self).unwrap_or(i64::MAX))
            }
        }
        impl IntoSetting<$t> for $t {
            fn into_setting(self) -> $t {
                self
            }
        }
    )+};
}

/// Turns what is written as a default in [`config!`](crate::config) into the type of the setting.
pub trait IntoSetting<T> {
    fn into_setting(self) -> T;
}

impl IntoSetting<String> for &str {
    fn into_setting(self) -> String {
        self.to_string()
    }
}

impl<T, U: IntoSetting<T>, const N: usize> IntoSetting<Vec<T>> for [U; N] {
    fn into_setting(self) -> Vec<T> {
        self.into_iter().map(U::into_setting).collect()
    }
}

value! {
    bool, VALUE_BOOL, Bool;
    i64, VALUE_INT, Int;
    String, VALUE_STR, Str;
}
number! { i8 i16 i32 u8 u16 u32 u64 usize }

impl<T: Value> Value for Vec<T> {
    const KIND: u8 = abi::VALUE_LIST;
    fn from_raw(raw: &Raw) -> Result<Self, String> {
        match raw {
            Raw::List(items) => items.iter().map(T::from_raw).collect(),
            _ => Err("it has the wrong type".into()),
        }
    }
    fn to_raw(&self) -> Raw {
        Raw::List(self.iter().map(T::to_raw).collect())
    }
}

/// `None` if it is not set.
impl<T: Value> Value for Option<T> {
    const KIND: u8 = T::KIND;
    const RANGE: (i64, i64) = T::RANGE;
    fn from_raw(raw: &Raw) -> Result<Self, String> {
        T::from_raw(raw).map(Some)
    }
    fn to_raw(&self) -> Raw {
        unreachable!("an Option has no default")
    }
    fn describe(key: &str, about: &About, _: Option<Self>) -> Vec<Setting> {
        T::describe(key, about, None)
    }
    fn read(settings: &Settings, key: &str, _: Option<Self>) -> Self {
        settings.get(key)
    }
}
impl<T: Value> NoDefault for Option<T> {}

/// A section with settings of its own, e.g. `[example.keyboard]`.
pub struct Section<T>(pub T);

impl<T> Deref for Section<T> {
    type Target = T;
    fn deref(&self) -> &T {
        &self.0
    }
}

impl<T: Config> Value for Section<T> {
    const KIND: u8 = 0;
    fn from_raw(_: &Raw) -> Result<Self, String> {
        unreachable!("a section is not a value")
    }
    fn to_raw(&self) -> Raw {
        unreachable!("a section is not a value")
    }
    /// What the field says about the section goes with what the section says about itself.
    fn describe(key: &str, about: &About, _: Option<Self>) -> Vec<Setting> {
        let mut all = vec![Setting::section("").with(about)];
        all.extend(T::describe());
        let nested = |inner: &str| match inner {
            "" => key.to_string(),
            inner => format!("{key}.{inner}"),
        };
        let all = all.into_iter().map(|s| {
            let level = s.about.level.max(about.level);
            let key = nested(&s.key);
            Setting { key, about: About { level, ..s.about }, ..s }
        });
        all.filter(|s| s.kind != SECTION || !s.about.texts.is_empty()).collect()
    }

    fn read(settings: &Settings, key: &str, _: Option<Self>) -> Self {
        Self(T::read(&settings.section(key)))
    }
}
impl<T: Config> NoDefault for Section<T> {}

/// A section in which the user names the keys, e.g. `[example.urls]` with one address for each
/// name: whatever is set there, by key.
pub struct Table<T>(pub std::collections::BTreeMap<String, T>);

impl<T> Deref for Table<T> {
    type Target = std::collections::BTreeMap<String, T>;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl<T: Value> Value for Table<T> {
    const KIND: u8 = 0;
    fn from_raw(_: &Raw) -> Result<Self, String> {
        unreachable!("a table is not a value")
    }
    fn to_raw(&self) -> Raw {
        unreachable!("a table is not a value")
    }
    /// The section with its text, and any key in it.
    fn describe(key: &str, about: &About, _: Option<Self>) -> Vec<Setting> {
        let any = Setting {
            key: format!("{key}.*"),
            kind: T::KIND,
            default: None,
            range: T::RANGE,
            about: About::default(),
        };
        vec![Setting::section(key).with(about), any.hidden()]
    }

    fn read(settings: &Settings, key: &str, _: Option<Self>) -> Self {
        let table = settings.section(key);
        let set = table.keys().into_iter().filter_map(|key| Some((table.get(&key)?, key)));
        Self(set.map(|(value, key)| (key, value)).collect())
    }
}
impl<T: Value> NoDefault for Table<T> {}

/// All settings of a plugin. Usually made with [`config!`](crate::config).
pub trait Config: Sized {
    fn describe() -> Vec<Setting>;
    fn read(settings: &Settings) -> Self;
}

/// No settings
impl Config for () {
    fn describe() -> Vec<Setting> {
        Vec::new()
    }
    fn read(_: &Settings) {}
}

/// Declares the settings of a plugin as a struct, with defaults. What each one is called and what it
/// does ends up in the user's config, in the user's language: `#[name(...)]` and `#[doc(...)]` take
/// any number of languages. Say what the user has, wants, and gets to see, rather than how it works.
/// The same on the struct describes the section, e.g. the plugin itself.
///
/// `#[advanced]` adds a warning not to change it without knowing what it does, and `#[hidden]`
/// keeps it out of the config. `#[secret]` is for tokens and passwords: the web pages say whether one
/// is set, but not what it is.
///
/// ```
/// use srs_plugin::{config, settings::Section};
///
/// config! {
///     #[name(en = "Card scanner", zh = "扫卡器")]
///     #[doc(en = "Scans cards that are sent over the network.", zh = "扫描从网络发来的卡。")]
///     struct Settings {
///         #[name(en = "Address", zh = "地址")]
///         #[doc(en = "0.0.0.0:8765 lets others on your network scan cards, too.",
///               zh = "填 0.0.0.0:8765 时，同一网络里的其他设备也能刷卡。")]
///         listen: String = "127.0.0.1:8765",
///         hold_ms: u64 = 1000,
///         /// Without a default, so that you can tell whether it is set
///         token: Option<String>,
///         #[hidden]
///         debug: bool = false,
///         keyboard: Section<Keyboard>,
///     }
/// }
/// config! {
///     struct Keyboard {
///         enable: bool = true,
///     }
/// }
/// ```
///
/// `///` comments are only for those who read the code.
#[macro_export]
macro_rules! config {
    (@default $t:ty) => {{
        fn no_default<T: $crate::settings::NoDefault>() -> Option<T> {
            None
        }
        no_default::<$t>()
    }};
    (@default $t:ty, $d:expr) => {
        Some($crate::settings::IntoSetting::<$t>::into_setting($d))
    };
    (@about $a:ident name ($($lang:ident = $text:literal),* $(,)?)) => {
        $($a.name(stringify!($lang), $text);)*
    };
    (@about $a:ident doc ($($lang:ident = $text:literal),* $(,)?)) => {
        $($a.doc(stringify!($lang), $text);)*
    };
    (@about $a:ident doc = $text:literal) => {};
    (@about $a:ident advanced) => {
        $a.level = $a.level.max($crate::settings::Level::Advanced);
    };
    (@about $a:ident secret) => {
        $a.secret = true;
    };
    (@about $a:ident hidden) => {
        $a.level = $crate::settings::Level::Hidden;
    };
    (
        $(#[$sattr:ident $($srest:tt)*])*
        $vis:vis struct $name:ident {
            $(
                $(#[$attr:ident $($rest:tt)*])*
                $field_vis:vis $field:ident: $t:ty $(= $d:expr)?
            ),* $(,)?
        }
    ) => {
        $vis struct $name {
            $($field_vis $field: $t),*
        }

        impl $crate::settings::Config for $name {
            fn describe() -> Vec<$crate::settings::Setting> {
                let mut section = $crate::settings::About::default();
                $($crate::config!(@about section $sattr $($srest)*);)*
                let mut all = Vec::new();
                if !section.texts.is_empty() {
                    let mut own = $crate::settings::Setting::section("");
                    own.about = section;
                    all.push(own);
                }
                $({
                    #[allow(unused_mut)]
                    let mut about = $crate::settings::About::default();
                    $($crate::config!(@about about $attr $($rest)*);)*
                    all.extend(<$t as $crate::settings::Value>::describe(
                        stringify!($field),
                        &about,
                        $crate::config!(@default $t $(, $d)?),
                    ));
                })*
                all
            }

            fn read(settings: &$crate::settings::Settings) -> Self {
                Self {
                    $($field: $crate::settings::Value::read(
                        settings,
                        stringify!($field),
                        $crate::config!(@default $t $(, $d)?),
                    )),*
                }
            }
        }
    };
}
