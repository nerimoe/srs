//! Control descriptors attached to service members.
//!
//! The bus treats member descriptors as opaque bytes. Standard controls use a compact versioned
//! binary format (`"SRSC\x01"` / `"SRSC\x02"`) so UI panels, input mappers, and CLI inspectors can
//! discover controls, payload formats, grouping, ordering, visibility levels, and i18n labels
//! without hard-coding game tables:
//!
//! ```text
//! offset  size   field
//! 0       4      magic = b"SRSC"
//! 4       1      version = 1 or 2
//! 5       1      kind: 0=Button(u8 0/1), 1=Pressure(u8 0..=255), 2=Axis(i16 LE),
//!                      3=Analog(u16 LE), 4=Pulse(empty payload)
//! 6       1      level: 0=Normal, 1=Advanced, 2=Hidden
//! 7       2      order: u16 LE
//! 9       1      group_len: u8, followed by UTF-8 group bytes
//! ..      1      text_count: u8, followed by text_count entries:
//!                  lang_len: u8, lang UTF-8
//!                  name_len: u16 LE, name UTF-8
//!                  doc_len: u16 LE, doc UTF-8
//! [v2]    1      group_text_count: u8, followed by group_text_count entries (same layout)
//! ```

pub use crate::settings::{Level, Text};

const MAGIC: &[u8; 4] = b"SRSC";
const VERSION_V1: u8 = 1;
const VERSION_V2: u8 = 2;

/// Payload format and interaction model of a control.
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ControlKind {
    /// `State`: `u8` `0` or `1`.
    Button = 0,
    /// `State`: `u8` `0..=255`.
    Pressure = 1,
    /// `State`: `i16` little-endian (`-32768..=32767`).
    Axis = 2,
    /// `State`: `u16` little-endian (`0..=65535`).
    Analog = 3,
    /// Empty payload (`&[]`) triggers one pulse on each set.
    Pulse = 4,
}

impl ControlKind {
    fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::Button),
            1 => Some(Self::Pressure),
            2 => Some(Self::Axis),
            3 => Some(Self::Analog),
            4 => Some(Self::Pulse),
            _ => None,
        }
    }
}

/// Self-describing metadata for a physical pin, logical game control, or trigger.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Control {
    pub kind: ControlKind,
    pub level: Level,
    pub group: String,
    pub order: u16,
    pub texts: Vec<Text>,
    pub group_texts: Vec<Text>,
}

impl Control {
    pub fn new(kind: ControlKind) -> Self {
        Self {
            kind,
            level: Level::Normal,
            group: String::new(),
            order: 0,
            texts: Vec::new(),
            group_texts: Vec::new(),
        }
    }

    pub fn button() -> Self {
        Self::new(ControlKind::Button)
    }

    pub fn pressure() -> Self {
        Self::new(ControlKind::Pressure)
    }

    pub fn axis() -> Self {
        Self::new(ControlKind::Axis)
    }

    pub fn analog() -> Self {
        Self::new(ControlKind::Analog)
    }

    pub fn pulse() -> Self {
        Self::new(ControlKind::Pulse)
    }

    pub fn text(mut self, lang: &str, name: &str, doc: &str) -> Self {
        self.texts.push(Text { lang: lang.into(), name: name.into(), doc: doc.into() });
        self
    }

    pub fn level(mut self, level: Level) -> Self {
        self.level = level;
        self
    }

    pub fn advanced(self) -> Self {
        self.level(Level::Advanced)
    }

    pub fn hidden(self) -> Self {
        self.level(Level::Hidden)
    }

    pub fn group(mut self, group: &str) -> Self {
        self.group = group.into();
        self
    }

    pub fn group_text(mut self, lang: &str, name: &str) -> Self {
        self.group_texts.push(Text { lang: lang.into(), name: name.into(), doc: String::new() });
        self
    }

    pub fn group_texts(mut self, texts: &[(&str, &str)]) -> Self {
        for &(lang, name) in texts {
            self.group_texts.push(Text {
                lang: lang.into(),
                name: name.into(),
                doc: String::new(),
            });
        }
        self
    }

    pub fn order(mut self, order: u16) -> Self {
        self.order = order;
        self
    }

    /// Best matching `(name, doc)` for `lang`, falling back to `"en"` then the first text.
    pub fn pick_text(&self, lang: &str) -> Option<&Text> {
        pick_from(&self.texts, lang)
    }

    /// Best matching localized group display text for `lang`.
    pub fn pick_group_text(&self, lang: &str) -> Option<&Text> {
        pick_from(&self.group_texts, lang)
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(64);
        out.extend_from_slice(MAGIC);
        let ver = if self.group_texts.is_empty() { VERSION_V1 } else { VERSION_V2 };
        out.push(ver);
        out.push(self.kind as u8);
        out.push(match self.level {
            Level::Normal => 0,
            Level::Advanced => 1,
            Level::Hidden => 2,
        });
        out.extend_from_slice(&self.order.to_le_bytes());

        let group_bytes = self.group.as_bytes();
        let group_len = group_bytes.len().min(u8::MAX as usize);
        out.push(group_len as u8);
        out.extend_from_slice(&group_bytes[..group_len]);

        encode_texts(&mut out, &self.texts);
        if ver == VERSION_V2 {
            encode_texts(&mut out, &self.group_texts);
        }
        out
    }

    pub fn decode(data: &[u8]) -> Option<Self> {
        let (magic, rest) = data.split_first_chunk::<4>()?;
        if magic != MAGIC {
            return None;
        }
        let (&ver, rest) = rest.split_first()?;
        if ver != VERSION_V1 && ver != VERSION_V2 {
            return None;
        }
        let (&kind_b, rest) = rest.split_first()?;
        let kind = ControlKind::from_u8(kind_b)?;
        let (&level_b, rest) = rest.split_first()?;
        let level = match level_b {
            0 => Level::Normal,
            1 => Level::Advanced,
            2 => Level::Hidden,
            _ => return None,
        };
        let (order_b, rest) = rest.split_first_chunk::<2>()?;
        let order = u16::from_le_bytes(*order_b);

        let (&group_len, rest) = rest.split_first()?;
        let (group_b, rest) = rest.split_at_checked(group_len as usize)?;
        let group = std::str::from_utf8(group_b).ok()?.to_string();

        let (texts, rest) = decode_texts(rest)?;
        let group_texts = if ver == VERSION_V2 {
            let (gt, _) = decode_texts(rest)?;
            gt
        } else {
            Vec::new()
        };
        Some(Self { kind, level, group, order, texts, group_texts })
    }
}

fn pick_from<'a>(texts: &'a [Text], lang: &str) -> Option<&'a Text> {
    texts
        .iter()
        .find(|t| t.lang == lang)
        .or_else(|| texts.iter().find(|t| t.lang == "en"))
        .or_else(|| texts.first())
}

fn encode_texts(out: &mut Vec<u8>, texts: &[Text]) {
    let text_count = texts.len().min(u8::MAX as usize);
    out.push(text_count as u8);
    for t in &texts[..text_count] {
        let lang_b = t.lang.as_bytes();
        let lang_len = lang_b.len().min(u8::MAX as usize);
        out.push(lang_len as u8);
        out.extend_from_slice(&lang_b[..lang_len]);

        let name_b = t.name.as_bytes();
        let name_len = name_b.len().min(u16::MAX as usize);
        out.extend_from_slice(&(name_len as u16).to_le_bytes());
        out.extend_from_slice(&name_b[..name_len]);

        let doc_b = t.doc.as_bytes();
        let doc_len = doc_b.len().min(u16::MAX as usize);
        out.extend_from_slice(&(doc_len as u16).to_le_bytes());
        out.extend_from_slice(&doc_b[..doc_len]);
    }
}

fn decode_texts(mut rest: &[u8]) -> Option<(Vec<Text>, &[u8])> {
    let (&count, more) = rest.split_first()?;
    rest = more;
    let mut texts = Vec::with_capacity(count as usize);
    for _ in 0..count {
        let (&lang_len, more) = rest.split_first()?;
        let (lang_b, more) = more.split_at_checked(lang_len as usize)?;
        let (name_len_b, more) = more.split_first_chunk::<2>()?;
        let (name_b, more) = more.split_at_checked(u16::from_le_bytes(*name_len_b) as usize)?;
        let (doc_len_b, more) = more.split_first_chunk::<2>()?;
        let (doc_b, more) = more.split_at_checked(u16::from_le_bytes(*doc_len_b) as usize)?;
        texts.push(Text {
            lang: std::str::from_utf8(lang_b).ok()?.to_string(),
            name: std::str::from_utf8(name_b).ok()?.to_string(),
            doc: std::str::from_utf8(doc_b).ok()?.to_string(),
        });
        rest = more;
    }
    Some((texts, rest))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_through_binary_encoding() {
        let orig = Control::axis()
            .group("1P")
            .order(3)
            .level(Level::Normal)
            .text("en", "Lever", "Cabinet lever")
            .text("zh", "摇杆", "机台摇杆");
        let bytes = orig.encode();
        assert_eq!(&bytes[..5], b"SRSC\x01");
        assert_eq!(Control::decode(&bytes), Some(orig));
        assert_eq!(Control::decode(b"bad"), None);

        let with_group_texts = Control::button()
            .group("ir")
            .group_text("en", "AIR Sensors")
            .group_text("zh", "红外感应")
            .text("en", "AIR 1", "");
        let v2 = with_group_texts.encode();
        assert_eq!(&v2[..5], b"SRSC\x02");
        assert_eq!(Control::decode(&v2), Some(with_group_texts));
    }
}
