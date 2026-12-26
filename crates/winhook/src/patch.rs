//! Changes to the code of this process, as plugins have them for the game, see `Srs::set_patches`
//! of the SDK. They are made in memory, before the game runs: its files stay as they are.
//!
//! One place per line, `<module>+<at> <patch> <bytes> <before>[,<before>...]`:
//! - the file name of an EXE or DLL of this process, with `%20` for a space and `%25` for a `%`,
//! - where in it as it is loaded, from its start, in hex,
//! - the patch that the place belongs to, a name without spaces,
//! - the bytes to put there, in hex,
//! - and what may be there before, in hex: the place is changed only if it has one of these, and
//!   is left as it is if it has the bytes already.
//!
//! A place that has anything else is not for this build of the game. The places of a patch are
//! changed together or not at all, and the log says which patch was left out and where. A module
//! that is not loaded when the process starts is not changed.

use std::collections::BTreeMap;

use windows_sys::Win32::Foundation::HMODULE;
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;

use crate::pe::{get_nt_headers, pe_patch};

/// A place in a module where bytes are to be others.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Place {
    pub module: String,
    pub at: u32,
    pub patch: String,
    pub bytes: Vec<u8>,
    pub before: Vec<Vec<u8>>,
}

fn hex(text: &str) -> Option<Vec<u8>> {
    let digits = text.as_bytes();
    if digits.is_empty() || digits.len() % 2 != 0 {
        return None;
    }
    let pairs = digits.chunks(2).map(|pair| std::str::from_utf8(pair).ok());
    pairs.map(|pair| u8::from_str_radix(pair?, 16).ok()).collect()
}

/// Reads a line as the top of this file has it.
pub fn parse_line(line: &str) -> Result<Place, String> {
    let mut parts = line.split_whitespace();
    let mut next = |what: &str| parts.next().ok_or(format!("no {what}"));
    let (module, at) = next("place")?.rsplit_once('+').ok_or("a place is <module>+<at>")?;
    let at = u32::from_str_radix(at, 16).map_err(|_| format!("'{at}' is no place in hex"))?;
    let patch = next("patch")?.to_string();
    let bytes = hex(next("bytes")?).ok_or("the bytes are not in hex")?;
    let before = next("bytes that may be there before")?.split(',').map(hex);
    let before: Vec<Vec<u8>> =
        before.collect::<Option<_>>().ok_or("what is before is not in hex")?;
    if before.iter().any(|old| old.len() != bytes.len()) {
        return Err("what is before is not as long as what comes".to_string());
    }
    let module = module.replace("%20", " ").replace("%25", "%");
    Ok(Place { module, at, patch, bytes, before })
}

/// Which of `places`, all of one patch, are to be written, given what `current` finds at each:
/// those that do not have their bytes yet. `Err` says which place has something that the patch
/// is not for, and then none is to be written.
pub fn due<'a>(
    places: &[&'a Place],
    current: impl Fn(&Place) -> Option<Vec<u8>>,
) -> Result<Vec<&'a Place>, String> {
    let mut write = Vec::new();
    for &place in places {
        let at = format!("{}+{:x}", place.module, place.at);
        let found = current(place).ok_or(format!("{at} is not in the module"))?;
        if found == place.bytes {
            continue;
        }
        if !place.before.contains(&found) {
            let found: String = found.iter().map(|b| format!("{b:02x}")).collect();
            return Err(format!("{at} has {found}, which it is not for"));
        }
        write.push(place);
    }
    Ok(write)
}

/// A module of this process by its file name, with how long it is in memory.
fn module(name: &str) -> Option<(HMODULE, usize)> {
    let wide: Vec<u16> = name.encode_utf16().chain([0]).collect();
    let handle = unsafe { GetModuleHandleW(wide.as_ptr()) };
    if handle.is_null() {
        return None;
    }
    let (_, nt) = unsafe { get_nt_headers(handle) }?;
    Some((handle, unsafe { (*nt).OptionalHeader.SizeOfImage } as usize))
}

/// Makes the changes of `lines` to the modules of this process. Returns what there is to say:
/// lines that cannot be read, patches that are not for this build, and what was changed.
pub fn patch_apply_lines<'a>(lines: impl Iterator<Item = &'a str>) -> Vec<String> {
    let mut said = Vec::new();
    let mut places = Vec::new();
    for line in lines.filter(|line| !line.trim().is_empty()) {
        match parse_line(line) {
            Ok(place) => places.push(place),
            Err(why) => said.push(format!("'{line}': {why}")),
        }
    }
    // By module and patch, in the order of the lines.
    let mut patches: BTreeMap<(String, String), Vec<&Place>> = BTreeMap::new();
    for place in &places {
        let key = (place.module.to_ascii_lowercase(), place.patch.clone());
        patches.entry(key).or_default().push(place);
    }
    for ((name, patch), places) in patches {
        // A module of another process of the game, or one that comes later.
        let Some((base, size)) = module(&name) else { continue };
        let base = base as *mut u8;
        let current = |place: &Place| {
            let end = (place.at as usize).checked_add(place.bytes.len())?;
            (end <= size).then(|| {
                let at = unsafe { base.add(place.at as usize) };
                unsafe { std::slice::from_raw_parts(at, place.bytes.len()) }.to_vec()
            })
        };
        match due(&places, current) {
            Ok(write) => {
                let failed = write.iter().find(|place| {
                    let at = unsafe { base.add(place.at as usize) };
                    (unsafe { pe_patch(at, &place.bytes) }) < 0
                });
                match failed {
                    Some(place) => {
                        let module = &place.module;
                        said.push(format!("{patch}: {module}+{:x} cannot be written", place.at))
                    }
                    None if write.is_empty() => {}
                    None => {
                        let module = &places[0].module;
                        said.push(format!("{patch}: {} places of {module}", write.len()))
                    }
                }
            }
            Err(why) => said.push(format!("{patch} is left out: {why}")),
        }
    }
    said
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_line_is_a_place_with_what_comes_and_what_may_be_there() {
        let place = parse_line("my%20game.exe+e9bec3 app.audio 00 01").unwrap();
        assert_eq!(
            place,
            Place {
                module: "my game.exe".into(),
                at: 0xe9bec3,
                patch: "app.audio".into(),
                bytes: vec![0],
                before: vec![vec![1]],
            }
        );
        let choice = parse_line("a.dll+10 p 9090 753f,eb3f").unwrap();
        assert_eq!(choice.before, [vec![0x75, 0x3f], vec![0xeb, 0x3f]]);
        for wrong in ["a.exe 1 p 00 01", "a.exe+zz p 00 01", "a.exe+1 p 0 01", "a.exe+1 p 00 0102"]
        {
            assert!(parse_line(wrong).is_err(), "{wrong}");
        }
        assert!(parse_line("a.exe+1 p 00").is_err());
    }

    #[test]
    fn the_places_of_a_patch_are_changed_together_or_not_at_all() {
        let image = [0x75u8, 0x3f, 0x01, 0x90, 0x90];
        let current = |place: &Place| {
            let end = place.at as usize + place.bytes.len();
            image.get(place.at as usize..end).map(<[u8]>::to_vec)
        };
        let place = |at, bytes: &[u8], before: &[u8]| Place {
            module: "a.exe".into(),
            at,
            patch: "p".into(),
            bytes: bytes.to_vec(),
            before: vec![before.to_vec()],
        };
        // One that is as the patch finds it, and one that has what the patch brings already.
        let (first, done) = (place(0, &[0x90, 0x90], &[0x75, 0x3f]), place(3, &[0x90, 0x90], &[0]));
        assert_eq!(due(&[&first, &done], current), Ok(vec![&first]));
        // A place of another build: nothing of the patch is written.
        let other = place(2, &[0x00], &[0x02]);
        let said = due(&[&first, &other], current).unwrap_err();
        assert_eq!(said, "a.exe+2 has 01, which it is not for");
        let outside = place(4, &[0, 0], &[1, 1]);
        assert_eq!(due(&[&outside], current).unwrap_err(), "a.exe+4 is not in the module");
    }

    /// Writes to code of this very process, which is what the hook does in a game.
    #[test]
    fn a_module_of_the_process_is_changed_in_memory() {
        #[inline(never)]
        extern "C" fn marker() -> u32 {
            std::hint::black_box(0x5eed_1234)
        }
        let name = std::env::current_exe().unwrap();
        let name = name.file_name().unwrap().to_string_lossy().replace(' ', "%20");
        let (base, size) = module(&name.replace("%20", " ")).expect("the test itself");
        // The number is in the code of `marker` as it is, in a build without optimization too.
        let code = unsafe { std::slice::from_raw_parts(marker as *const u8, 64) };
        let needle = 0x5eed_1234u32.to_le_bytes();
        let found = code.windows(4).position(|w| w == needle).expect("the number in the code");
        let at = marker as usize + found - base as usize;
        assert!(at < size);
        assert_eq!(marker(), 0x5eed_1234);

        let other = patch_apply_lines(
            [format!("{name}+{at:x} t.other 00000000 11111111")].iter().map(String::as_str),
        );
        assert_eq!(other.len(), 1, "{other:?}");
        assert!(other[0].starts_with("t.other is left out: "), "{other:?}");
        assert_eq!(marker(), 0x5eed_1234);

        let line = format!("{name}+{at:x} t.marker 78563412 34125e5e,3412ed5e");
        let said = patch_apply_lines([line.as_str()].into_iter());
        assert_eq!(said, [format!("t.marker: 1 places of {}", name.replace("%20", " "))]);
        assert_eq!(marker(), 0x1234_5678);
        // Again, it is as it is to be already, and there is nothing to say.
        assert_eq!(patch_apply_lines([line.as_str()].into_iter()), [""; 0]);
        // A module that is not loaded is none of this process.
        assert_eq!(patch_apply_lines(["nowhere.dll+10 p 00 01"].into_iter()), [""; 0]);
    }
}
