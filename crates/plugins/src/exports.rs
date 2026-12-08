//! Looks into a DLL without loading it, since the plugins folder may hold other DLLs, too.

#[derive(Debug, PartialEq, Eq)]
pub enum Dll {
    /// Not a DLL at all.
    Invalid,
    /// For another kind of process, so it cannot be loaded.
    WrongArchitecture,
    Exports(Vec<String>),
}

const MACHINE: u16 = if cfg!(target_pointer_width = "64") { 0x8664 } else { 0x014C };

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

    fn dll(&self) -> Option<Dll> {
        let pe = self.u32(0x3C)?;
        if self.0.get(..2)? != b"MZ" || self.u32(pe)? != 0x4550 {
            return None;
        }
        if self.u16(pe + 4)? != MACHINE {
            return Some(Dll::WrongArchitecture);
        }
        let (section_count, optional) = (self.u16(pe + 6)? as usize, pe + 24);
        let sections = optional + self.u16(pe + 20)? as usize;
        let directories = optional + if MACHINE == 0x8664 { 112 } else { 96 };

        // Addresses are those in memory; sections say where that is in the file.
        let offset = |address: usize| {
            (0..section_count).map(|i| sections + i * 40).find_map(|section| {
                let within = address.checked_sub(self.u32(section + 12)?)?;
                (within < self.u32(section + 16)?).then_some(self.u32(section + 20)? + within)
            })
        };
        let Some(table) = offset(self.u32(directories)?) else {
            return Some(Dll::Exports(Vec::new()));
        };
        let (count, names) = (self.u32(table + 24)?, offset(self.u32(table + 32)?));
        let Some(names) = names else {
            return Some(Dll::Exports(Vec::new()));
        };
        let name = |i: usize| self.text(offset(self.u32(names + i * 4)?)?);
        Some(Dll::Exports((0..count).map_while(name).collect()))
    }
}

pub fn inspect(file: &[u8]) -> Dll {
    Reader(file).dll().unwrap_or(Dll::Invalid)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_exports_of_a_system_dll() {
        let root = std::env::var("SystemRoot").unwrap();
        let file = std::fs::read(format!(r"{root}\System32\version.dll")).unwrap();
        let Dll::Exports(names) = inspect(&file) else {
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
        }
        assert_eq!(inspect(b"hello"), Dll::Invalid);
    }
}
