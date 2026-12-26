//! Which interface of srs a plugin was made for, told before any of its code runs.
//!
//! The interface is what `abi.rs` declares. Two of its structs are tables of functions that srs
//! gives a plugin, [`Api`](crate::abi::Api) and [`CRegistrar`](crate::abi::CRegistrar). A plugin
//! only calls the entries that it knew when it was built, so an srs with more entries at the end
//! of a table is as good to it as the one it was built for, and one whose entries before that are
//! others is not. Everything else that `abi.rs` declares, the structs and function types that go
//! between the two, has to be the same on both sides.
//!
//! So a plugin says how many entries of each table it knows and what they are, as a number made
//! of their names and types, and what the rest is, in the same way: [`CInterface`], which its DLL
//! exports as `srs_plugin_interface`. srs reads that from the file and compares it with as many
//! entries of its own ([`Shape`]). A DLL that does not fit is not loaded, and srs says so.
//!
//! The numbers of this SDK are the constants below. They are written out, as a plugin has them
//! in what it exports; a test keeps them, and those of the C header, at what `abi.rs` says.
//! Comments, attributes and line breaks do not count. [`ABI_VERSION`](crate::abi::ABI_VERSION) is
//! part of every number: it only changes when something means another thing while it looks the
//! same.

use std::sync::OnceLock;

/// The name under which a plugin DLL exports its [`CInterface`].
pub const EXPORT: &str = "srs_plugin_interface";

/// What a [`CInterface`] starts with.
pub const MAGIC: [u8; 8] = *b"srs-plug";

/// How many entries [`Api`](crate::abi::Api) has, and what they are.
pub const API_COUNT: u32 = 54;
pub const API: u64 = 0x11d8b39b1fb9d9dc;
/// The same for [`CRegistrar`](crate::abi::CRegistrar).
pub const REGISTRAR_COUNT: u32 = 16;
pub const REGISTRAR: u64 = 0x3b3b34e4d73a01ed;
/// What everything else in `abi.rs` is.
pub const REST: u64 = 0xce776a125747ffed;

/// What a plugin DLL says of itself to whoever reads the file. Text ends with a zero byte, and
/// what does not fit is cut off.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct CInterface {
    /// [`MAGIC`]
    pub magic: [u8; 8],
    pub struct_size: u32,
    pub api_count: u32,
    pub registrar_count: u32,
    pub reserved: u32,
    pub api: u64,
    pub registrar: u64,
    pub rest: u64,
    /// The name of the plugin, if the DLL is one plugin, for what srs says about the file.
    pub name: [u8; 64],
    pub version: [u8; 32],
    /// Where new versions of the DLL are, as `Plugin::UPDATE_URL`.
    pub update_url: [u8; 256],
}

const fn text<const N: usize>(from: &str) -> [u8; N] {
    let (from, mut to, mut at) = (from.as_bytes(), [0; N], 0);
    while at < from.len() && at + 1 < N {
        to[at] = from[at];
        at += 1;
    }
    to
}

impl CInterface {
    /// That of a plugin built with this SDK.
    pub const fn of(name: &str, version: &str, update_url: &str) -> Self {
        Self {
            magic: MAGIC,
            struct_size: size_of::<Self>() as u32,
            api_count: API_COUNT,
            registrar_count: REGISTRAR_COUNT,
            reserved: 0,
            api: API,
            registrar: REGISTRAR,
            rest: REST,
            name: text(name),
            version: text(version),
            update_url: text(update_url),
        }
    }

    /// The first of the two that says anything, for a plugin that may leave its version to its
    /// crate.
    pub const fn either<'a>(first: &'a str, second: &'a str) -> &'a str {
        if first.is_empty() {
            second
        } else {
            first
        }
    }

    /// What is at `bytes`, where a DLL has what it exports as [`EXPORT`]. A later SDK may say
    /// more: what this one does not know is left out, and what an earlier one did not say is
    /// empty.
    pub fn read(bytes: &[u8]) -> Option<Self> {
        let size = u32::from_le_bytes(bytes.get(8..12)?.try_into().ok()?) as usize;
        if bytes.get(..8)? != MAGIC.as_slice() || size < 48 || bytes.len() < size {
            return None;
        }
        let mut read = Self::of("", "", "");
        (read.api_count, read.registrar_count) = (0, 0);
        let len = size.min(size_of::<Self>());
        // Plain numbers and bytes, whatever they are.
        unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), (&raw mut read).cast::<u8>(), len) };
        Some(read)
    }

    fn words(bytes: &[u8]) -> &str {
        let end = bytes.iter().position(|b| *b == 0).unwrap_or(bytes.len());
        std::str::from_utf8(&bytes[..end]).unwrap_or_default()
    }

    pub fn name(&self) -> &str {
        Self::words(&self.name)
    }

    pub fn version(&self) -> &str {
        Self::words(&self.version)
    }

    pub fn update_url(&self) -> &str {
        Self::words(&self.update_url)
    }
}

/// An interface as srs has it: what each number of entries of a table is.
#[derive(Debug, PartialEq, Eq)]
pub struct Shape {
    /// `api[n]` is what the first `n` entries of `Api` are.
    pub api: Vec<u64>,
    pub registrar: Vec<u64>,
    pub rest: u64,
}

fn mix(mut number: u64, text: &str) -> u64 {
    // FNV-1a, with an end to each text so that two texts are not one longer text.
    for byte in text.bytes().chain([0xff]) {
        number = (number ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01b3);
    }
    number
}

/// The declarations in `source`, each as one text without what does not count.
fn items(source: &str) -> Vec<String> {
    let code = source.split("#[cfg(test)]").next().unwrap_or_default();
    let lines = code.lines().map(|line| line.split("//").next().unwrap_or_default().trim());
    let words = lines.filter(|line| !line.starts_with("#[")).flat_map(str::split_whitespace);
    let glue = |c: char| c.is_alphanumeric() || c == '_' || c == '"';
    let mut text = String::new();
    for word in words {
        if text.ends_with(glue) && word.starts_with(glue) {
            text.push(' ');
        }
        text.push_str(word);
    }
    let text = text.replace(",)", ")").replace(",}", "}");
    let (mut items, mut item, mut depth) = (Vec::new(), String::new(), 0);
    for c in text.chars() {
        item.push(c);
        match c {
            '{' | '(' | '[' => depth += 1,
            '}' | ')' | ']' => depth -= 1,
            _ => {}
        }
        if depth == 0 && (c == ';' || c == '}') {
            let item = std::mem::take(&mut item);
            items.push(item.strip_prefix("pub ").unwrap_or(&item).to_string());
        }
    }
    items
}

/// The name of the struct that `item` declares, and its fields.
fn fields(item: &str) -> Option<(&str, Vec<&str>)> {
    let (name, body) = item.strip_prefix("struct ")?.strip_suffix('}')?.split_once('{')?;
    let (mut fields, mut depth, mut start) = (Vec::new(), 0, 0);
    for (at, c) in body.char_indices() {
        match c {
            '(' | '[' | '<' => depth += 1,
            ')' | ']' => depth -= 1,
            '>' if !body[..at].ends_with('-') => depth -= 1,
            ',' if depth == 0 => {
                fields.push(&body[start..at]);
                start = at + 1;
            }
            _ => {}
        }
    }
    fields.push(&body[start..]);
    let fields = fields.into_iter().filter(|field| !field.is_empty());
    Some((name, fields.map(|field| field.strip_prefix("pub ").unwrap_or(field)).collect()))
}

impl Shape {
    /// What `source`, the text of an `abi.rs`, declares.
    pub fn of(source: &str) -> Self {
        let items = items(source);
        let version = items.iter().find_map(|item| {
            item.strip_prefix("const ABI_VERSION:u32=")?.strip_suffix(';')?.parse::<u32>().ok()
        });
        let start = mix(0xcbf2_9ce4_8422_2325, &version.unwrap_or_default().to_string());
        let table = |of: &str| {
            let entries =
                items.iter().filter_map(|item| fields(item)).find(|(name, _)| *name == of);
            let entries = entries.map(|(_, entries)| entries).unwrap_or_default();
            let mut numbers = vec![mix(start, of)];
            for entry in entries {
                numbers.push(mix(numbers[numbers.len() - 1], entry));
            }
            numbers
        };
        let tables = ["struct Api{", "struct CRegistrar{"];
        let declares = |item: &&String| item.starts_with("struct ") || item.starts_with("type ");
        let mut rest: Vec<&String> = items.iter().filter(declares).collect();
        rest.retain(|item| !tables.iter().any(|table| item.starts_with(table)));
        rest.sort();
        Self {
            api: table("Api"),
            registrar: table("CRegistrar"),
            rest: rest.into_iter().fold(start, |number, item| mix(number, item)),
        }
    }

    /// That of this srs.
    pub fn own() -> &'static Self {
        static OWN: OnceLock<Shape> = OnceLock::new();
        OWN.get_or_init(|| Self::of(include_str!("abi.rs")))
    }

    /// Whether a plugin that says `said` of itself can run with the srs that this is of: srs has
    /// every entry that the plugin knows, where the plugin knows it, and the rest is the same.
    /// If not, it does not tell which of the two is the later one: an srs that has fewer entries
    /// may be an earlier one, or one that has lost some.
    pub fn takes(&self, said: &CInterface) -> bool {
        let known = |table: &[u64], count: u32| table.get(count as usize).copied();
        known(&self.api, said.api_count) == Some(said.api)
            && known(&self.registrar, said.registrar_count) == Some(said.registrar)
            && self.rest == said.rest
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// If this fails, the interface has changed: write the numbers that it says here and into
    /// the C header. Plugins built before may or may not fit the new one, which is for
    /// `Shape::takes` to say, see the tests below.
    #[test]
    fn the_numbers_are_what_abi_rs_says() {
        let own = Shape::own();
        let said = [
            format!("pub const API_COUNT: u32 = {};", own.api.len() - 1),
            format!("pub const API: u64 = {:#018x};", own.api[own.api.len() - 1]),
            format!("pub const REGISTRAR_COUNT: u32 = {};", own.registrar.len() - 1),
            format!("pub const REGISTRAR: u64 = {:#018x};", own.registrar[own.registrar.len() - 1]),
            format!("pub const REST: u64 = {:#018x};", own.rest),
        ];
        let rust = include_str!("interface.rs").replace('_', "");
        let header = include_str!("../../../include/srs_plugin.h");
        for line in &said {
            assert!(
                rust.contains(&line.replace('_', "")),
                "interface.rs is to have:\n{}",
                said.join("\n")
            );
            let define = line.replace("pub const ", "#define SRS_INTERFACE_").replace(';', "");
            let define = define.replace(": u32 =", "").replace(": u64 =", "");
            let define = match define.contains("0x") {
                true => format!("{define}ULL"),
                false => define,
            };
            assert!(header.contains(&define), "srs_plugin.h is to have:\n{define}");
        }
        assert!(Shape::own().takes(&CInterface::of("", "", "")));
    }

    /// Every field of the tables is an entry, and there are as many as the struct has room for.
    #[test]
    fn the_tables_are_read_whole() {
        let source = include_str!("abi.rs").replace("\r\n", "\n");
        let entries = |of: &str| {
            let from = source.split_once(&format!("pub struct {of} {{\n")).unwrap().1;
            let body = from.split_once("\n}\n").unwrap().0;
            body.lines().filter(|line| line.starts_with("    pub ")).count()
        };
        let own = Shape::own();
        assert_eq!(
            (own.api.len() - 1, own.registrar.len() - 1),
            (entries("Api"), entries("CRegistrar"))
        );
        assert!(own.api.len() > 40 && own.registrar.len() > 12, "{own:?}");
        let mut all = own.api.clone();
        all.sort_unstable();
        all.dedup();
        assert_eq!(all.len(), own.api.len());
    }

    const BEFORE: &str = "pub const ABI_VERSION: u32 = 1;
        /// What it is for.
        pub type Fn = unsafe extern \"C\" fn(
            data: *mut c_void,
        ) -> HResult;
        #[repr(C)]
        pub struct CThing { pub size: u32, pub name: Str }
        #[repr(C)]
        pub struct Api {
            pub struct_size: u32,
            /// Says something.
            pub log: unsafe extern \"C\" fn(handle: H, message: Str),
            pub ask: unsafe extern \"C\" fn(handle: H, cb: Option<Fn>) -> HResult,
        }
        pub struct CRegistrar { pub struct_size: u32, pub set_name: unsafe extern \"C\" fn(Str) }
        #[cfg(test)]
        mod tests { pub struct Other { pub a: u32 } }";

    /// What a plugin built for `source` says of itself.
    fn built_for(source: &str) -> CInterface {
        let shape = Shape::of(source);
        let mut said = CInterface::of("", "", "");
        (said.api_count, said.api) = (shape.api.len() as u32 - 1, shape.api[shape.api.len() - 1]);
        said.registrar_count = shape.registrar.len() as u32 - 1;
        said.registrar = shape.registrar[shape.registrar.len() - 1];
        said.rest = shape.rest;
        said
    }

    #[test]
    fn a_plugin_fits_an_srs_that_has_what_it_knows_where_it_knows_it() {
        let before = Shape::of(BEFORE);
        assert_eq!((before.api.len(), before.registrar.len()), (4, 3));
        let plugin = built_for(BEFORE);
        assert!(before.takes(&plugin));

        // Comments, attributes and how the lines are broken say nothing.
        let same = BEFORE.replace("/// Says something.", "/// Logs.\n#[allow(unused)]");
        let same = same.replace("handle: H, message: Str", "\n handle: H,\n message: Str,\n");
        assert_eq!(Shape::of(&same), before);

        // More at the end of a table: what was built before goes on, and what is built for it
        // needs an srs that has it.
        let more = BEFORE.replace("-> HResult,\n        }", "-> HResult,\n pub new: Fn,\n }");
        let after = Shape::of(&more);
        assert_eq!(after.api.len(), 5);
        assert!(after.takes(&plugin) && !before.takes(&built_for(&more)));

        // An entry less, another in its place, or two the other way round.
        let less = BEFORE.replace("pub log: unsafe extern \"C\" fn(handle: H, message: Str),", "");
        let other = BEFORE.replace("pub log:", "pub say:");
        let typed = BEFORE.replace("message: Str", "message: *const u8");
        for changed in [&less, &other, &typed] {
            assert_ne!(Shape::of(changed), before, "{changed}");
            assert!(!Shape::of(changed).takes(&plugin), "{changed}");
        }

        // What goes between the two is to be the same: a struct, a function type.
        let thing = BEFORE.replace("pub name: Str }", "pub name: Str, pub more: u32 }");
        let function = BEFORE.replace("data: *mut c_void,", "data: *mut c_void, more: u32,");
        let version = BEFORE.replace("ABI_VERSION: u32 = 1", "ABI_VERSION: u32 = 2");
        for changed in [&thing, &function, &version] {
            assert!(!Shape::of(changed).takes(&plugin), "{changed}");
        }
    }

    #[test]
    fn a_dll_says_what_it_is_in_what_it_exports() {
        let said = CInterface::of("hinata", "1.2.8", "https://example.com/update.json");
        let bytes: [u8; size_of::<CInterface>()] = unsafe { std::mem::transmute(said) };
        let read = CInterface::read(&bytes).unwrap();
        assert_eq!((read.name(), read.version()), ("hinata", "1.2.8"));
        assert_eq!(read.update_url(), "https://example.com/update.json");
        assert_eq!((read.api_count, read.api, read.rest), (API_COUNT, API, REST));
        assert_eq!(CInterface::of(&"n".repeat(99), "", "").name().len(), 63);
        // An earlier SDK that said less, and what is no such thing.
        let mut short = bytes[..48].to_vec();
        short[8..12].copy_from_slice(&48u32.to_le_bytes());
        let read = CInterface::read(&short).unwrap();
        assert_eq!((read.api, read.name()), (API, ""));
        assert!(CInterface::read(&bytes[..40]).is_none() && CInterface::read(&[0; 400]).is_none());
    }
}
