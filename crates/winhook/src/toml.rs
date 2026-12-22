use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Mutex;

/// Minimal, zero-dependency TOML subset parser for `srs.toml`.
/// Supports:
/// - `[section]` and `[section.subsection]` table headers
/// - `#` line comments
/// - Strings (`"..."` with basic escapes, `'...'` literal)
/// - Integers (decimal and `0x..` hex)
/// - Booleans (`true` / `false`)
/// - Homogeneous arrays (`[ "a", "b" ]`, `[ 21, 23 ]`, multi-line arrays)
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TomlValue {
    Str(String),
    Int(i64),
    Bool(bool),
    Array(Vec<TomlValue>),
}

const TAG_BOOL: u8 = 1;
const TAG_INT: u8 = 2;
const TAG_STR: u8 = 3;
const TAG_LIST: u8 = 4;

impl TomlValue {
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::Str(s) => Some(s),
            _ => None,
        }
    }

    /// As it is written in a config.
    pub fn to_toml(&self) -> String {
        match self {
            Self::Bool(b) => b.to_string(),
            Self::Int(n) => n.to_string(),
            Self::Str(s) => quote(s),
            Self::Array(items) => {
                format!("[{}]", items.iter().map(Self::to_toml).collect::<Vec<_>>().join(", "))
            }
        }
    }

    /// Tagged bytes, as plugins get their settings:
    /// - `0x01` + 1 byte (`0`/`1`): boolean
    /// - `0x02` + 8 bytes LE: `i64`
    /// - `0x03` + UTF-8 bytes: string
    /// - `0x04` + for each item a `u32` LE length and the encoded item: list
    pub fn encode(&self) -> Vec<u8> {
        match self {
            Self::Bool(b) => vec![TAG_BOOL, *b as u8],
            Self::Int(n) => [&[TAG_INT][..], &n.to_le_bytes()].concat(),
            Self::Str(s) => [&[TAG_STR][..], s.as_bytes()].concat(),
            Self::Array(items) => {
                let mut out = vec![TAG_LIST];
                for item in items {
                    push_sized(&mut out, &item.encode());
                }
                out
            }
        }
    }

    pub fn decode(bytes: &[u8]) -> Option<Self> {
        let (&tag, mut rest) = bytes.split_first()?;
        match tag {
            TAG_BOOL => Some(Self::Bool(*rest.first()? != 0)),
            TAG_INT => Some(Self::Int(i64::from_le_bytes(rest.try_into().ok()?))),
            TAG_STR => Some(Self::Str(std::str::from_utf8(rest).ok()?.to_string())),
            TAG_LIST => {
                let mut items = Vec::new();
                while !rest.is_empty() {
                    items.push(Self::decode(take_sized(&mut rest)?)?);
                }
                Some(Self::Array(items))
            }
            _ => None,
        }
    }
}

fn push_sized(out: &mut Vec<u8>, bytes: &[u8]) {
    out.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
    out.extend_from_slice(bytes);
}

fn take_sized<'a>(data: &mut &'a [u8]) -> Option<&'a [u8]> {
    let (len, rest) = data.split_first_chunk::<4>()?;
    let (item, rest) = rest.split_at_checked(u32::from_le_bytes(*len) as usize)?;
    *data = rest;
    Some(item)
}

#[derive(Debug, Default)]
pub struct TomlDoc {
    entries: BTreeMap<String, TomlValue>,
    /// Keys something asked for, to find the misspelled ones.
    used: Mutex<BTreeSet<String>>,
    /// What `parse` could not read: the line, and the key if the line has one. Never the value,
    /// which may be a secret.
    unread: Vec<(usize, Option<String>)>,
    /// Settings that are turned off, see [`OFF_MARK`].
    off: BTreeMap<String, TomlValue>,
}

/// What a line starts with that holds a setting that is turned off: `#~ <table>.<key> = <value>`,
/// with the whole key, wherever the line is. To everything else it is a comment; srs writes such
/// lines for what nothing uses, and takes them back when something does.
pub const OFF_MARK: &str = "#~";

impl TomlDoc {
    pub fn from_entries(entries: impl IntoIterator<Item = (String, TomlValue)>) -> Self {
        Self { entries: entries.into_iter().collect(), ..Self::default() }
    }

    /// All settings, for sending them to another process.
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::new();
        for (key, value) in &self.entries {
            push_sized(&mut out, key.as_bytes());
            push_sized(&mut out, &value.encode());
        }
        out
    }

    pub fn from_bytes(mut data: &[u8]) -> Option<Self> {
        let mut entries = BTreeMap::new();
        while !data.is_empty() {
            let key = std::str::from_utf8(take_sized(&mut data)?).ok()?.to_string();
            entries.insert(key, TomlValue::decode(take_sized(&mut data)?)?);
        }
        Some(Self::from_entries(entries))
    }

    pub fn load_file(path: &Path) -> Option<Self> {
        let text = std::fs::read_to_string(path).ok()?;
        Some(Self::parse(&text))
    }

    pub fn parse(src: &str) -> Self {
        let mut entries = BTreeMap::new();
        let mut section = String::new();
        let mut pending_key: Option<String> = None;
        let mut pending_val = String::new();
        let mut pending_line = 0;
        let mut bracket_depth: i32 = 0;
        let mut unread = Vec::new();
        let mut off = BTreeMap::new();

        let src = src.strip_prefix('\u{feff}').unwrap_or(src);
        for (number, raw_line) in src.lines().enumerate() {
            let number = number + 1;
            if let Some(setting) = raw_line.trim().strip_prefix(OFF_MARK) {
                let pair = strip_comment(setting).split_once('=');
                if let Some((key, Some(value))) =
                    pair.map(|(k, v)| (k.trim(), parse_value(v.trim())))
                {
                    off.insert(key.to_string(), value);
                }
                continue;
            }
            let line = strip_comment(raw_line).trim();
            if line.is_empty() {
                continue;
            }

            if let Some(ref key) = pending_key {
                pending_val.push(' ');
                pending_val.push_str(line);
                bracket_depth += count_brackets(line);
                if bracket_depth <= 0 {
                    match parse_value(pending_val.trim()) {
                        Some(val) => _ = entries.insert(key.clone(), val),
                        None => unread.push((pending_line, Some(key.clone()))),
                    }
                    pending_key = None;
                    pending_val.clear();
                    bracket_depth = 0;
                }
                continue;
            }

            if line.starts_with('[') && line.ends_with(']') {
                section = line[1..line.len() - 1].trim().to_string();
                continue;
            }

            let Some(eq) = line.find('=') else {
                unread.push((number, None));
                continue;
            };
            let k = line[..eq].trim();
            let v_str = line[eq + 1..].trim();
            let full_key =
                if section.is_empty() { k.to_string() } else { format!("{section}.{k}") };

            let depth = count_brackets(v_str);
            if depth > 0 {
                pending_key = Some(full_key);
                pending_val = v_str.to_string();
                pending_line = number;
                bracket_depth = depth;
            } else {
                match parse_value(v_str) {
                    Some(val) => _ = entries.insert(full_key, val),
                    None => unread.push((number, Some(full_key))),
                }
            }
        }
        // A list that is never closed.
        if let Some(key) = pending_key {
            unread.push((pending_line, Some(key)));
        }

        Self { entries, used: Mutex::default(), unread, off }
    }

    /// The settings that are turned off, by their whole key.
    pub fn off(&self) -> &BTreeMap<String, TomlValue> {
        &self.off
    }

    /// The settings with what is under the former name of a section, also if it is turned off,
    /// under its name now as well: `(former, now)`. What is set there already counts. `None` if
    /// there is nothing of the kind.
    pub fn with_former_names(&self, renamed: &[(String, String)]) -> Option<Self> {
        let mut added = BTreeMap::new();
        for (former, now) in renamed {
            for (key, value) in self.entries.iter().chain(&self.off) {
                let Some(rest) = key.strip_prefix(former.as_str()) else { continue };
                let key = format!("{now}{rest}");
                if rest.starts_with('.') && !self.entries.contains_key(&key) {
                    added.entry(key).or_insert_with(|| value.clone());
                }
            }
        }
        if added.is_empty() {
            return None;
        }
        let mut entries = self.entries.clone();
        entries.extend(added);
        Some(Self {
            entries,
            used: Mutex::new(self.used.lock().unwrap().clone()),
            unread: self.unread.clone(),
            off: self.off.clone(),
        })
    }

    /// What is wrong with each line that could not be read, which is left out of the settings.
    pub fn unread(&self) -> Vec<String> {
        let say = |(line, key): &(usize, Option<String>)| {
            match key {
            Some(key) => format!(
                "line {line}: the value of '{key}' cannot be read, so it is not set (text goes in quotes: key = \"text\")"
            ),
            None => format!("line {line} cannot be read: it is neither '[section]' nor 'key = value'"),
        }
        };
        self.unread.iter().map(say).collect()
    }

    /// What is in `[table]`, with keys relative to it.
    pub fn table(&self, table: &str) -> Self {
        let prefix = format!("{table}.");
        let entries = self.entries.iter().filter_map(|(key, value)| {
            Some((key.strip_prefix(&prefix)?.to_string(), value.clone()))
        });
        Self::from_entries(entries)
    }

    pub fn keys_with_prefix(&self, prefix: &str) -> Vec<&str> {
        self.entries.keys().filter(|k| k.starts_with(prefix)).map(String::as_str).collect()
    }

    pub fn get(&self, key: &str) -> Option<&TomlValue> {
        self.used.lock().unwrap().insert(key.to_string());
        self.entries.get(key)
    }

    /// Same, but this does not count as asking for it.
    pub fn peek(&self, key: &str) -> Option<&TomlValue> {
        self.entries.get(key)
    }

    /// Keys in the file that nothing has asked for.
    pub fn unused_keys(&self) -> Vec<&str> {
        let used = self.used.lock().unwrap();
        self.entries.keys().filter(|k| !used.contains(*k)).map(String::as_str).collect()
    }

    /// Keys that something asked for.
    pub fn used_keys(&self) -> Vec<String> {
        self.used.lock().unwrap().iter().cloned().collect()
    }

    /// Marks `key` as used (e.g. read by a connected game process).
    pub fn mark_used(&self, key: &str) {
        self.used.lock().unwrap().insert(key.to_string());
    }

    pub fn get_str(&self, key: &str, default: &str) -> String {
        match self.get(key) {
            Some(TomlValue::Str(s)) => s.clone(),
            _ => default.to_string(),
        }
    }

    pub fn get_bool(&self, key: &str, default: bool) -> bool {
        match self.get(key) {
            Some(TomlValue::Bool(b)) => *b,
            Some(TomlValue::Int(n)) => *n != 0,
            _ => default,
        }
    }

    pub fn get_int(&self, key: &str, default: i64) -> i64 {
        match self.get(key) {
            Some(TomlValue::Int(n)) => *n,
            _ => default,
        }
    }

    pub fn get_u32(&self, key: &str, default: u32) -> u32 {
        match self.get(key) {
            Some(TomlValue::Int(n)) if *n >= 0 => *n as u32,
            _ => default,
        }
    }

    pub fn get_u16(&self, key: &str, default: u16) -> u16 {
        match self.get(key) {
            Some(TomlValue::Int(n)) if *n >= 0 => *n as u16,
            _ => default,
        }
    }

    pub fn get_string_list(&self, key: &str) -> Vec<String> {
        match self.get(key) {
            Some(TomlValue::Array(items)) => items
                .iter()
                .filter_map(|v| match v {
                    TomlValue::Str(s) => Some(s.clone()),
                    _ => None,
                })
                .collect(),
            _ => Vec::new(),
        }
    }

    pub fn get_u32_list(&self, key: &str, default: &[u32]) -> Vec<u32> {
        match self.get(key) {
            Some(TomlValue::Array(items)) => items
                .iter()
                .filter_map(|v| match v {
                    TomlValue::Int(n) if *n >= 0 => Some(*n as u32),
                    _ => None,
                })
                .collect(),
            _ => default.to_vec(),
        }
    }
}

/// A string of TOML. Paths and commands are easier to read in single quotes, which leave `\` alone.
fn quote(s: &str) -> String {
    if !s.contains(['\'', '\n', '\r', '\t']) && (s.contains('\\') || s.contains('"')) {
        return format!("'{s}'");
    }
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// The text of a config with `key` (the whole one, such as `http.listen`) set to `value`, or no
/// longer set with `None`. Everything else stays as it is, comments and all. A setting that is not
/// there yet takes the place of its default (`# listen = ...`) if that is there as a comment, else
/// it goes to the end of the table that it fits best, at least `table`, which is made if need be.
pub fn edit(src: &str, key: &str, table: &str, value: Option<&TomlValue>) -> String {
    let newline = if src.contains("\r\n") { "\r\n" } else { "\n" };
    let mut lines: Vec<String> = src.lines().map(String::from).collect();
    // Where the setting is, each time with how many lines, and where its default is.
    let (mut found, mut default) = (Vec::<(usize, usize)>::new(), None);
    // The tables with the last line that is theirs.
    let mut tables: Vec<(String, usize)> = Vec::new();
    let mut section = String::new();
    let mut at = 0;
    while at < lines.len() {
        let line = lines[at].trim();
        let full = |name: &str| match section.is_empty() {
            true => name.trim().to_string(),
            false => format!("{section}.{}", name.trim()),
        };
        let mut count = 1;
        let mut counts = false;
        if let Some((name, _)) = line.strip_prefix(OFF_MARK).and_then(|l| l.split_once('=')) {
            if name.trim() == key {
                found.push((at, 1));
            }
        } else if let Some(comment) = line.strip_prefix('#') {
            if let Some((name, _)) = comment.trim_start_matches('#').split_once('=') {
                counts = !name.trim().is_empty() && !name.trim().contains(char::is_whitespace);
                if full(name) == key {
                    default = Some(at);
                }
            }
        } else {
            let line = strip_comment(line).trim();
            if line.starts_with('[') && line.ends_with(']') {
                section = line[1..line.len() - 1].trim().to_string();
                tables.push((section.clone(), at));
            } else if let Some((name, text)) = line.split_once('=') {
                counts = true;
                let mut depth = count_brackets(text);
                while depth > 0 && at + count < lines.len() {
                    depth += count_brackets(strip_comment(&lines[at + count]));
                    count += 1;
                }
                if full(name) == key {
                    found.push((at, count));
                }
            }
        }
        if counts {
            if let Some(last) = tables.last_mut() {
                last.1 = at + count - 1;
            }
        }
        at += count;
    }

    // The one that counts is the last one. The others go, and so do those that are turned off.
    let place = found.iter().rposition(|&(at, _)| !lines[at].trim().starts_with(OFF_MARK));
    let place = place.map(|n| found[n]);
    let fits = |t: &&(String, usize)| {
        t.0.len() >= table.len()
            && key.strip_prefix(t.0.as_str()).is_some_and(|k| k.starts_with('.'))
    };
    let end = tables.iter().filter(fits).max_by_key(|t| t.0.len()).cloned();
    if let Some(value) = value.map(TomlValue::to_toml) {
        // What the line calls it: without the table that it is in.
        let named = |line: &str| {
            let name = line.trim().trim_start_matches('#').split_once('=').map_or("", |l| l.0);
            format!("{} = {value}", name.trim())
        };
        match (place, default, end) {
            (Some((at, count)), ..) => {
                let old = &lines[at];
                let indent = &old[..old.len() - old.trim_start().len()];
                let comment = if count == 1 { &old[strip_comment(old).len()..] } else { "" };
                let gap = if comment.is_empty() { "" } else { " " };
                let new = format!("{indent}{}{gap}{comment}", named(old));
                lines[at] = new;
                // The rest of a list that had several lines.
                for line in &mut lines[at + 1..at + count] {
                    line.clear();
                    line.push('\0');
                }
            }
            (None, Some(at), _) => lines[at] = named(&lines[at]),
            (None, None, Some((name, at))) => {
                let line = format!("{} = {value}", &key[name.len() + 1..]);
                // With what comes after it on the same line for now, so that the places stay.
                lines[at] = format!("{}{newline}{line}", lines[at]);
            }
            (None, None, None) => {
                let name = key.strip_prefix(table).map_or(key, |k| k.trim_start_matches('.'));
                if lines.last().is_some_and(|l| !l.trim().is_empty()) {
                    lines.push(String::new());
                }
                if !table.is_empty() {
                    lines.push(format!("[{table}]"));
                }
                lines.push(format!("{name} = {value}"));
            }
        }
    }
    let gone = |n: usize| {
        found.iter().any(|&(at, count)| {
            (at..at + count).contains(&n) && (value.is_none() || Some((at, count)) != place)
        })
    };
    let mut out = String::with_capacity(src.len() + 64);
    for (n, line) in lines.iter().enumerate() {
        if line != "\0" && !gone(n) {
            out.push_str(line);
            out.push_str(newline);
        }
    }
    out
}

fn strip_comment(line: &str) -> &str {
    let mut in_double = false;
    let mut in_single = false;
    let mut escaped = false;
    for (idx, ch) in line.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if in_double {
            if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_double = false;
            }
        } else if in_single {
            if ch == '\'' {
                in_single = false;
            }
        } else {
            match ch {
                '"' => in_double = true,
                '\'' => in_single = true,
                '#' => return &line[..idx],
                _ => {}
            }
        }
    }
    line
}

fn count_brackets(s: &str) -> i32 {
    let mut depth = 0i32;
    let mut in_double = false;
    let mut in_single = false;
    let mut escaped = false;
    for ch in s.chars() {
        if escaped {
            escaped = false;
            continue;
        }
        if in_double {
            if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_double = false;
            }
        } else if in_single {
            if ch == '\'' {
                in_single = false;
            }
        } else {
            match ch {
                '"' => in_double = true,
                '\'' => in_single = true,
                '[' => depth += 1,
                ']' => depth -= 1,
                _ => {}
            }
        }
    }
    depth
}

fn parse_value(s: &str) -> Option<TomlValue> {
    let s = s.trim();
    if s.is_empty() {
        return None;
    }
    if s.starts_with('"') && s.ends_with('"') && s.len() >= 2 {
        return Some(TomlValue::Str(unescape_double(&s[1..s.len() - 1])));
    }
    if s.starts_with('\'') && s.ends_with('\'') && s.len() >= 2 {
        return Some(TomlValue::Str(s[1..s.len() - 1].to_string()));
    }
    if s == "true" {
        return Some(TomlValue::Bool(true));
    }
    if s == "false" {
        return Some(TomlValue::Bool(false));
    }
    if s.starts_with('[') && s.ends_with(']') {
        let inner = &s[1..s.len() - 1];
        let mut items = Vec::new();
        for part in split_array_items(inner) {
            let trimmed = part.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Some(v) = parse_value(trimmed) {
                items.push(v);
            }
        }
        return Some(TomlValue::Array(items));
    }
    let clean = s.replace('_', "");
    if let Some(hex) = clean.strip_prefix("0x").or_else(|| clean.strip_prefix("0X")) {
        return i64::from_str_radix(hex, 16).ok().map(TomlValue::Int);
    }
    clean.parse::<i64>().ok().map(TomlValue::Int)
}

fn unescape_double(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            match chars.next() {
                Some('\\') => out.push('\\'),
                Some('"') => out.push('"'),
                Some('n') => out.push('\n'),
                Some('r') => out.push('\r'),
                Some('t') => out.push('\t'),
                Some(other) => {
                    out.push('\\');
                    out.push(other);
                }
                None => out.push('\\'),
            }
        } else {
            out.push(ch);
        }
    }
    out
}

fn split_array_items(s: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut start = 0usize;
    let mut in_double = false;
    let mut in_single = false;
    let mut escaped = false;
    let mut depth = 0i32;

    for (idx, ch) in s.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if in_double {
            if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_double = false;
            }
        } else if in_single {
            if ch == '\'' {
                in_single = false;
            }
        } else {
            match ch {
                '"' => in_double = true,
                '\'' => in_single = true,
                '[' => depth += 1,
                ']' => depth -= 1,
                ',' if depth == 0 => {
                    parts.push(&s[start..idx]);
                    start = idx + 1;
                }
                _ => {}
            }
        }
    }
    if start < s.len() {
        parts.push(&s[start..]);
    }
    parts
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_setting_is_changed_in_place_and_all_else_stays() {
        let src = "# mine\n[a]\n# About x\n# x = 1\n\n# About y\ny = 2 # why\nlist = [\n  1, # one\n  2,\n]\n\n# About b\n[a.b]\nz = 'q'\n#~ a.gone = 5\n";
        let set = |key: &str, table: &str, value: Option<TomlValue>| {
            let text = edit(src, key, table, value.as_ref());
            let doc = TomlDoc::parse(&text);
            assert_eq!(doc.peek(key), value.as_ref(), "{text}");
            assert_eq!(doc.unread(), Vec::<String>::new(), "{text}");
            text
        };
        let int = |n| Some(TomlValue::Int(n));
        assert_eq!(set("a.x", "a", int(7)), src.replace("# x = 1", "x = 7"));
        assert_eq!(set("a.y", "a", int(7)), src.replace("y = 2 #", "y = 7 #"));
        assert_eq!(set("a.y", "a", None), src.replace("y = 2 # why\n", ""));
        assert_eq!(
            set("a.list", "a", Some(TomlValue::Array(vec![TomlValue::Int(3)]))),
            src.replace("[\n  1, # one\n  2,\n]", "[3]")
        );
        assert_eq!(set("a.list", "a", None), src.replace("list = [\n  1, # one\n  2,\n]\n", ""));
        // New ones go to their table, not between the next one and its comment.
        assert_eq!(set("a.new", "a", int(1)), src.replace("  2,\n]\n", "  2,\n]\nnew = 1\n"));
        assert_eq!(set("a.b.c.d", "a.b", int(1)), src.replace("'q'\n", "'q'\nc.d = 1\n"));
        assert_eq!(set("a.c.d", "a.c", int(1)), format!("{src}\n[a.c]\nd = 1\n"));
        // One that was turned off is set again.
        let text = set("a.gone", "a", int(6));
        assert!(!text.contains(OFF_MARK));
        let text = edit("[a]\r\nx = 1\r\n", "a.x", "a", Some(&TomlValue::Str(r"C:\a".into())));
        assert_eq!(text, "[a]\r\nx = 'C:\\a'\r\n");
        assert_eq!(edit("", "a.x", "a", int(1).as_ref()), "[a]\nx = 1\n");
    }

    #[test]
    fn lines_that_cannot_be_read_are_told_without_their_values() {
        let doc =
            TomlDoc::parse("[hinata]\nserverUrl=https://x/ws\nok = \"yes\"\nwhat\nlist = [1,\n2\n");
        assert_eq!(doc.get_str("hinata.ok", ""), "yes");
        let unread = doc.unread();
        assert_eq!(unread.len(), 3, "{unread:?}");
        assert!(unread[0].starts_with("line 2: the value of 'hinata.serverUrl'"), "{unread:?}");
        assert!(unread[1].starts_with("line 4 cannot be read"), "{unread:?}");
        assert!(unread[2].starts_with("line 5: the value of 'hinata.list'"), "{unread:?}");
        assert!(!unread.concat().contains("https"), "{unread:?}");
        assert!(TomlDoc::parse("# all\n[a]\nb = 1\nc = [\n 1,\n 2,\n]\n").unread().is_empty());
    }

    #[test]
    fn parses_tables_arrays_hex_and_comments() {
        let doc = TomlDoc::parse(
            r#"
            # Top-level plugin list
            plugins = [
                "my_handcon.dll",
                'legacy\aimeio.dll', # inline comment
            ]

            [platform]
            game_id = "SDEZ"
            enable = true

            [device.led15070]
            ports = [21, 23]

            [plugin.example]
            test = 0x70
            active_low = [0xF80D, 0xF80D]
            "#,
        );

        assert_eq!(doc.get_string_list("plugins"), vec!["my_handcon.dll", r"legacy\aimeio.dll"]);
        assert_eq!(doc.get_str("platform.game_id", ""), "SDEZ");
        assert!(doc.get_bool("platform.enable", false));
        assert_eq!(doc.get_u32_list("device.led15070.ports", &[]), vec![21, 23]);
        assert_eq!(doc.get_u32("plugin.example.test", 0), 0x70);
        assert_eq!(doc.get_u32_list("plugin.example.active_low", &[]), vec![0xF80D, 0xF80D]);
        assert_eq!(doc.unused_keys(), [] as [&str; 0]);
        assert_eq!(TomlDoc::parse("[a]\nb = 1").unused_keys(), ["a.b"]);

        // Sections that have another name now.
        let doc =
            TomlDoc::parse("[old]\na = 1\nb = 2\n[older]\na = 5\n[new]\nb = 3\n#~ old.c = 4\n");
        let renamed = [("old".to_string(), "new".to_string())];
        let both = doc.with_former_names(&renamed).unwrap();
        for (key, value) in [("new.a", 1), ("new.b", 3), ("new.c", 4), ("old.a", 1)] {
            assert_eq!(both.peek(key), Some(&TomlValue::Int(value)), "{key}");
        }
        assert_eq!(both.keys_with_prefix("new").len(), 3);
        assert!(both.with_former_names(&renamed).is_none());
    }

    #[test]
    fn documents_survive_the_trip_to_another_process() {
        let doc =
            TomlDoc::parse("a = -5\nb = true\nc = 'x=1'\n[d]\ne = ['p', 'q']\nf = []\ng = ''");
        let bytes = doc.to_bytes();
        let copy = TomlDoc::from_bytes(&bytes).unwrap();
        assert_eq!(copy.entries, doc.entries);
        assert_eq!(TomlDoc::from_bytes(&[]).unwrap().entries.len(), 0);
        for len in 1..bytes.len() {
            TomlDoc::from_bytes(&bytes[..len]); // Must not panic
        }
        assert_eq!(TomlValue::decode(&[2, 0]), None);
        assert_eq!(TomlValue::decode(&[9, 0]), None);
    }
}
