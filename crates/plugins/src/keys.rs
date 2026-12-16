use windows_sys::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState;

use srs_plugin::abi::VALUE_STR;
use srs_plugin::settings::{IntoSetting, Raw, Value};

/// A key on the keyboard. 0 is none.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Key(pub u16);

const NAMED: &[(&str, u16)] = &[
    ("Backspace", 0x08),
    ("Tab", 0x09),
    ("Enter", 0x0D),
    ("Shift", 0x10),
    ("Ctrl", 0x11),
    ("Alt", 0x12),
    ("Esc", 0x1B),
    ("Space", 0x20),
    ("PageUp", 0x21),
    ("PageDown", 0x22),
    ("End", 0x23),
    ("Home", 0x24),
    ("Left", 0x25),
    ("Up", 0x26),
    ("Right", 0x27),
    ("Down", 0x28),
    ("Insert", 0x2D),
    ("Delete", 0x2E),
    ("NumpadMultiply", 0x6A),
    ("NumpadAdd", 0x6B),
    ("NumpadSubtract", 0x6D),
    ("NumpadDecimal", 0x6E),
    ("NumpadDivide", 0x6F),
];

impl Key {
    /// `W`, `3`, `F1`, `Numpad8`, `Enter`, ..., a virtual key code like `0x42`, or empty.
    pub fn parse(name: &str) -> Option<Self> {
        let name = name.to_ascii_lowercase();
        let number = |prefix: &str| name.strip_prefix(prefix)?.parse::<u16>().ok();
        let code = match (name.as_bytes(), number("f"), number("numpad")) {
            ([], ..) => 0,
            ([c], ..) if c.is_ascii_alphanumeric() => c.to_ascii_uppercase() as u16,
            (_, Some(n @ 1..=24), _) => 0x6F + n,
            (_, _, Some(n @ 0..=9)) => 0x60 + n,
            _ => match name.strip_prefix("0x") {
                Some(hex) => u16::from_str_radix(hex, 16).ok().filter(|c| *c < 256)?,
                None => NAMED.iter().find(|(n, _)| n.eq_ignore_ascii_case(&name))?.1,
            },
        };
        Some(Self(code))
    }

    pub fn label(self) -> String {
        match self.to_raw() {
            Raw::Str(s) => s,
            _ => String::new(),
        }
    }

    pub fn down(self) -> bool {
        self.0 != 0 && unsafe { GetAsyncKeyState(self.0 as i32) } < 0
    }
}

/// Written by name in the config.
impl Value for Key {
    const KIND: u8 = VALUE_STR;
    fn from_raw(raw: &Raw) -> Result<Self, String> {
        match raw {
            Raw::Str(name) => Self::parse(name).ok_or(format!("there is no key called '{name}'")),
            _ => Err("it has the wrong type".into()),
        }
    }
    fn to_raw(&self) -> Raw {
        Raw::Str(match NAMED.iter().find(|(_, code)| *code == self.0) {
            Some((name, _)) => name.to_string(),
            None => match self.0 as u8 {
                0 => String::new(),
                c @ (b'0'..=b'9' | b'A'..=b'Z') => (c as char).to_string(),
                c @ 0x60..=0x69 => format!("Numpad{}", c - 0x60),
                c @ 0x70..=0x87 => format!("F{}", c - 0x6F),
                c => format!("0x{c:02X}"),
            },
        })
    }
}

impl IntoSetting<Key> for &str {
    fn into_setting(self) -> Key {
        Key::parse(self).expect("defaults are valid")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_key_names() {
        let code = |name| Key::parse(name).map(|k| k.0);
        assert_eq!(code("w"), Some(0x57));
        assert_eq!(code("3"), Some(0x33));
        assert_eq!(code("F1"), Some(0x70));
        assert_eq!(code("f"), Some(0x46));
        assert_eq!(code("numpad8"), Some(0x68));
        assert_eq!(code("enter"), Some(0x0D));
        assert_eq!(code("0x42"), Some(0x42));
        assert_eq!(code(""), Some(0));
        for name in
            ["W", "3", "F1", "F24", "Numpad8", "Enter", "0x42", "0xBA", "", "NumpadMultiply"]
        {
            let key = Key::parse(name).unwrap();
            assert_eq!(Key::from_raw(&key.to_raw()).unwrap(), key, "{name}");
        }
        for bad in ["F25", "Numpad10", "wat", "0x1000", "ü"] {
            assert_eq!(code(bad), None);
        }
    }
}
