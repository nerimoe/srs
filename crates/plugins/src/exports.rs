//! Looks into a DLL without loading it, since the plugins folder may hold other DLLs, too.

#[derive(Debug, PartialEq, Eq)]
pub enum Dll {
    /// Not a DLL at all.
    Invalid,
    /// A DLL and what it exports. `native` if it is of the kind of this process, so that it could
    /// be loaded here.
    Exports { names: Vec<String>, native: bool },
}

const MACHINE: u16 = if cfg!(target_pointer_width = "64") { 0x8664 } else { 0x014C };
const X86: u16 = 0x014C;
const X64: u16 = 0x8664;

struct Reader<'a>(&'a [u8]);

impl Reader<'_> {
    fn u16(&self, at: usize) -> Option<u16> {
        Some(u16::from_le_bytes(self.0.get(at..at.checked_add(2)?)?.try_into().ok()?))
    }

    fn u32(&self, at: usize) -> Option<usize> {
        Some(u32::from_le_bytes(self.0.get(at..at.checked_add(4)?)?.try_into().ok()?) as usize)
    }

    fn text(&self, at: usize) -> Option<String> {
        let rest = self.0.get(at..)?;
        let end = rest.iter().position(|b| *b == 0)?;
        Some(String::from_utf8_lossy(&rest[..end]).into_owned())
    }

    /// Where the sections are, how many, and where the directories are. `Err` for a file of a
    /// machine that srs does not know.
    fn layout(&self) -> Option<Result<Layout, ()>> {
        let pe = self.u32(0x3C)?;
        if self.0.get(..2)? != b"MZ" || self.u32(pe)? != 0x4550 {
            return None;
        }
        let machine = self.u16(pe + 4)?;
        let (section_count, optional) = (self.u16(pe + 6)? as usize, pe + 24);
        let sections = optional + self.u16(pe + 20)? as usize;
        let directories = optional
            + match machine {
                X64 => 112,
                X86 => 96,
                _ => return Some(Err(())),
            };
        Some(Ok(Layout { native: machine == MACHINE, sections, section_count, directories }))
    }

    /// Addresses are those in memory; sections say where that is in the file.
    fn offset(&self, layout: &Layout, address: usize) -> Option<usize> {
        (0..layout.section_count).map(|i| layout.sections + i * 40).find_map(|section| {
            let within = address.checked_sub(self.u32(section + 12)?)?;
            (within < self.u32(section + 16)?).then_some(self.u32(section + 20)? + within)
        })
    }

    /// Where the table of exports is, how many names it has, and where those are.
    fn names(&self, layout: &Layout) -> Option<(usize, usize, usize)> {
        let table = self.offset(layout, self.u32(layout.directories)?)?;
        Some((table, self.u32(table + 24)?, self.offset(layout, self.u32(table + 32)?)?))
    }

    fn name(&self, layout: &Layout, names: usize, i: usize) -> Option<String> {
        self.text(self.offset(layout, self.u32(names + i * 4)?)?)
    }

    fn dll(&self) -> Option<Dll> {
        let Ok(layout) = self.layout()? else { return Some(Dll::Invalid) };
        let native = layout.native;
        let Some((_, count, names)) = self.names(&layout) else {
            return Some(Dll::Exports { names: Vec::new(), native });
        };
        let name = |i: usize| self.name(&layout, names, i);
        Some(Dll::Exports { names: (0..count).map_while(name).collect(), native })
    }

    /// Where in the file what it exports as `name` is.
    fn exported(&self, name: &str) -> Option<usize> {
        let layout = self.layout()?.ok()?;
        let (table, count, names) = self.names(&layout)?;
        let i = (0..count).find(|i| self.name(&layout, names, *i).as_deref() == Some(name))?;
        let ordinals = self.offset(&layout, self.u32(table + 36)?)?;
        let addresses = self.offset(&layout, self.u32(table + 28)?)?;
        let address = self.u32(addresses + self.u16(ordinals + i * 2)? as usize * 4)?;
        self.offset(&layout, address)
    }
}

struct Layout {
    native: bool,
    sections: usize,
    section_count: usize,
    directories: usize,
}

pub fn inspect(file: &[u8]) -> Dll {
    Reader(file).dll().unwrap_or(Dll::Invalid)
}

/// What the DLL `file` has where it exports `name`, to the end of the file: for data that it
/// exports, which is read without loading it.
pub fn exported<'a>(file: &'a [u8], name: &str) -> Option<&'a [u8]> {
    file.get(Reader(file).exported(name)?..)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_exports_of_a_system_dll() {
        let root = std::env::var("SystemRoot").unwrap();
        let file = std::fs::read(format!(r"{root}\System32\version.dll")).unwrap();
        let Dll::Exports { names, native: true } = inspect(&file) else {
            panic!("not recognized");
        };
        assert!(names.iter().any(|n| n == "GetFileVersionInfoW"));
        // The x86 one, which loaders such as `legacy` may still host elsewhere.
        let file = std::fs::read(format!(r"{root}\SysWOW64\version.dll")).unwrap();
        let Dll::Exports { names, native: false } = inspect(&file) else {
            panic!("not recognized");
        };
        assert!(names.iter().any(|n| n == "GetFileVersionInfoW"));
    }

    #[test]
    fn broken_files_are_harmless() {
        let root = std::env::var("SystemRoot").unwrap();
        let file = std::fs::read(format!(r"{root}\System32\version.dll")).unwrap();
        for len in (0..file.len().min(8192)).step_by(7) {
            inspect(&file[..len]);
            exported(&file[..len], "GetFileVersionInfoW");
        }
        assert!(exported(&file, "GetFileVersionInfoW").is_some_and(|code| !code.is_empty()));
        assert!(exported(&file, "NoSuchThing").is_none() && exported(b"hello", "x").is_none());
        assert_eq!(inspect(b"hello"), Dll::Invalid);
    }
}
