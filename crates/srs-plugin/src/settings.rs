//! Settings of a plugin: what is in `[plugin.<name>]` of the config, as a struct.

use std::ffi::c_void;
use std::ops::Deref;

use crate::{abi, c_str, write_to_vec, Host};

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

/// Describes a setting, so that srs can check the config and fill in defaults.
#[derive(Clone, Debug)]
pub struct Setting {
    /// Relative to the plugin's section, e.g. `port` or `keyboard.test`. `*` stands for any.
    pub key: String,
    pub doc: String,
    /// One of `abi::VALUE_*`.
    pub kind: u8,
    pub default: Option<Raw>,
    /// Don't write the default to the config.
    pub hidden: bool,
    /// For numbers.
    pub range: (i64, i64),
}

impl Setting {
    pub fn new<T: Value>(key: impl Into<String>, doc: &str, default: Option<T>) -> Self {
        Self {
            key: key.into(),
            doc: doc.to_string(),
            kind: T::KIND,
            default: default.map(|d| d.to_raw()),
            hidden: false,
            range: T::RANGE,
        }
    }

    pub fn hidden(mut self) -> Self {
        self.hidden = true;
        self
    }
}

/// The settings of a running plugin, or a section of them.
#[derive(Clone)]
pub struct Settings {
    host: Host,
    prefix: String,
}

impl Settings {
    pub(crate) fn of(host: &Host) -> Self {
        Self { host: *host, prefix: String::new() }
    }

    pub fn section(&self, name: &str) -> Self {
        Self { host: self.host, prefix: format!("{}{name}.", self.prefix) }
    }

    /// What is set, or the default if the plugin has described this setting.
    pub fn raw(&self, key: &str) -> Option<Raw> {
        let key = c_str(&format!("{}{key}", self.prefix));
        let mut out = Vec::new();
        let sink = &mut out as *mut Vec<u8> as *mut c_void;
        let H(host) = self.host.0;
        let get = self.host.0.api().get_setting;
        let found = unsafe { get(host, key.as_ptr(), write_to_vec, sink) } != 0;
        found.then(|| Raw::decode(&out)).flatten()
    }

    /// `None` if it is not set, or not usable.
    pub fn get<T: Value>(&self, key: &str) -> Option<T> {
        T::from_raw(&self.raw(key)?)
            .inspect_err(|why| self.host.log(format!("setting {}{key}: {why}", self.prefix)))
            .ok()
    }

    /// Everything that is set in this section, e.g. `port` or `keyboard.test`.
    pub fn keys(&self) -> Vec<String> {
        let mut out = Vec::new();
        let sink = &mut out as *mut Vec<u8> as *mut c_void;
        unsafe { (self.host.0.api().setting_keys)(self.host.0 .0, write_to_vec, sink) };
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
    fn describe(key: &str, doc: &str, default: Option<Self>) -> Vec<Setting> {
        vec![Setting::new(key, doc, default)]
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
number! { i8 i16 i32 u8 u16 u32 u64 }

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
    fn describe(key: &str, doc: &str, _: Option<Self>) -> Vec<Setting> {
        T::describe(key, doc, None)
    }
    fn read(settings: &Settings, key: &str, _: Option<Self>) -> Self {
        settings.get(key)
    }
}
impl<T: Value> NoDefault for Option<T> {}

/// A section with settings of its own, e.g. `[plugin.example.keyboard]`.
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
    fn describe(key: &str, _: &str, _: Option<Self>) -> Vec<Setting> {
        let settings = T::describe().into_iter();
        settings.map(|s| Setting { key: format!("{key}.{}", s.key), ..s }).collect()
    }
    fn read(settings: &Settings, key: &str, _: Option<Self>) -> Self {
        Self(T::read(&settings.section(key)))
    }
}
impl<T: Config> NoDefault for Section<T> {}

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

/// Declares the settings of a plugin as a struct, with defaults. The comments end up in the user's
/// config along with the defaults.
///
/// ```
/// use srs_plugin::{config, settings::Section};
///
/// config! {
///     struct Settings {
///         /// Where to listen
///         listen: String = "127.0.0.1:8765",
///         hold_ms: u64 = 1000,
///         /// Without a default, so that you can tell whether it is set
///         token: Option<String>,
///         /// Not written to the user's config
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
    (@doc doc $text:literal) => { $text.trim() };
    (@doc hidden) => { "" };
    (@hidden doc) => { false };
    (@hidden hidden) => { true };
    (
        $(#[$meta:meta])*
        $vis:vis struct $name:ident {
            $(
                $(#[$attr:ident $(= $text:literal)?])*
                $field_vis:vis $field:ident: $t:ty $(= $d:expr)?
            ),* $(,)?
        }
    ) => {
        $(#[$meta])*
        $vis struct $name {
            $($field_vis $field: $t),*
        }

        impl $crate::settings::Config for $name {
            fn describe() -> Vec<$crate::settings::Setting> {
                let mut all = Vec::new();
                $({
                    let doc: &[&str] = &[$($crate::config!(@doc $attr $($text)?)),*];
                    let hidden = false $(|| $crate::config!(@hidden $attr))*;
                    let settings = <$t as $crate::settings::Value>::describe(
                        stringify!($field),
                        doc.join("\n").trim(),
                        $crate::config!(@default $t $(, $d)?),
                    );
                    all.extend(settings.into_iter().map(|mut setting| {
                        setting.hidden |= hidden;
                        setting
                    }));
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
