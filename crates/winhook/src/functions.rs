//! Functions of DLLs that answer what plugins say (the state `functions` of `srs`), for whoever asks
//! for them with `GetProcAddress`. The DLL may be one that is not there: a name that starts with
//! `$` is loaded all the same, and has what is said of it and nothing else.

use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::OnceLock;

use windows_sys::Win32::Foundation::HMODULE;

use crate::dll::dll_hook_push;
use crate::dprintf;
use crate::path::path_transform;
use crate::procaddr::{module_basename_lower, proc_addr_insert_hooks, proc_addr_push};

/// A line, see [`parse_line`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Function {
    pub dll: String,
    pub name: String,
    /// 0 if it is only asked for by name.
    pub ordinal: u16,
    pub answer: Answer,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Answer {
    Number(u32),
    /// Where the game finds this path, as a wide string.
    Path(String),
    /// 0, with this text where the second argument points, if the third says that there is room.
    Fill(String),
}

/// `<DLL>!<function>[@<ordinal>] number <n>`, `... path <path>` or `... fill <text>`.
pub fn parse_line(line: &str) -> Result<Function, String> {
    let (what, answer) = line.trim().split_once(' ').ok_or("needs an answer")?;
    let (dll, name) = what.split_once('!').ok_or("needs a DLL and a function")?;
    let (name, ordinal) = match name.split_once('@') {
        Some((name, n)) => {
            (name, n.parse().map_err(|_| format!("'{n}' is not the number of a function"))?)
        }
        None => (name, 0),
    };
    if dll.is_empty() || name.is_empty() {
        return Err("needs a DLL and a function".into());
    }
    let (kind, value) = answer.trim().split_once(' ').unwrap_or((answer.trim(), ""));
    let answer = match kind {
        "number" => {
            Answer::Number(value.trim().parse().map_err(|_| format!("'{value}' is not a number"))?)
        }
        "path" => Answer::Path(value.trim().to_string()),
        "fill" => Answer::Fill(value.to_string()),
        _ => return Err(format!("'{kind}' is no kind of answer")),
    };
    Ok(Function { dll: dll.to_string(), name: name.to_string(), ordinal, answer })
}

enum Ready {
    Number(u32),
    Wide(Vec<u16>),
    Fill(Vec<u8>),
}

struct Slot {
    name: String,
    answer: Ready,
    asked: AtomicBool,
}

/// How many functions there can be: each needs code of its own, to know which one it is.
const SLOTS: usize = 32;
static SLOT: [OnceLock<Slot>; SLOTS] = [const { OnceLock::new() }; SLOTS];
static USED: AtomicUsize = AtomicUsize::new(0);

/// What the game calls. It takes whatever it is called with, as the caller of a C function cleans
/// up; only [`Answer::Fill`] looks at the arguments.
unsafe extern "C" fn answer<const N: usize>(_: usize, dest: *mut u8, size: usize) -> usize {
    let Some(slot) = SLOT[N].get() else { return 0 };
    if !slot.asked.swap(true, Ordering::Relaxed) {
        dprintf!("Functions: the game called {}\n", slot.name);
    }
    match &slot.answer {
        Ready::Number(n) => *n as usize,
        Ready::Wide(text) => text.as_ptr() as usize,
        Ready::Fill(text) => {
            if !dest.is_null() && size >= text.len() {
                std::ptr::copy_nonoverlapping(text.as_ptr(), dest, text.len());
            }
            0
        }
    }
}

type Code = unsafe extern "C" fn(usize, *mut u8, usize) -> usize;

macro_rules! codes {
    ($($n:literal)*) => { [$(answer::<$n>),*] };
}

static CODES: [Code; SLOTS] = codes!(
    0 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20 21 22 23 24 25 26 27 28 29 30 31
);

/// Code that answers `answer`.
fn code(name: String, answer: Ready) -> Result<Code, String> {
    let n = USED.fetch_add(1, Ordering::Relaxed);
    let slot = SLOT.get(n).ok_or_else(|| format!("there can only be {SLOTS} functions"))?;
    let _ = slot.set(Slot { name, answer, asked: AtomicBool::new(false) });
    Ok(CODES[n])
}

/// Makes the functions of `lines` answer what they say, and says which lines are wrong. `own` is
/// the module of the hook, which DLLs that are not there lead to. Paths must be known by now: one
/// that leads nowhere else leaves the function as it is.
pub fn functions_hook_push_lines<'a>(
    own: HMODULE,
    lines: impl IntoIterator<Item = &'a str>,
) -> Vec<String> {
    let mut wrong = Vec::new();
    let mut stand_ins: Vec<String> = Vec::new();
    for line in lines {
        let pushed = parse_line(line).and_then(|function| {
            let Function { dll, name, ordinal, answer } = function;
            let answer = match answer {
                Answer::Number(n) => Ready::Number(n),
                Answer::Fill(text) => Ready::Fill(text.bytes().chain([0]).collect()),
                Answer::Path(path) => {
                    let path = match path.is_empty() {
                        true => Some(path),
                        false => path_transform(&path),
                    };
                    let Some(path) = path else { return Ok(()) };
                    Ready::Wide(path.encode_utf16().chain([0]).collect())
                }
            };
            let code = code(format!("{dll}!{name}"), answer)? as *const c_void;
            let module = match dll.starts_with('$') {
                true => module_basename_lower(own).ok_or("the hook has no name")?,
                false => dll.to_ascii_lowercase(),
            };
            proc_addr_push(module, name, ordinal, code as usize);
            if dll.starts_with('$') && !stand_ins.contains(&dll) {
                dll_hook_push(own, &dll);
                stand_ins.push(dll);
            }
            Ok(())
        });
        if let Err(why) = pushed {
            wrong.push(format!("'{line}': {why}"));
        }
    }
    if USED.load(Ordering::Relaxed) > 0 {
        proc_addr_insert_hooks(std::ptr::null_mut());
    }
    wrong
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lines_say_what_a_function_answers() {
        let function = |dll: &str, name: &str, ordinal, answer| {
            Ok(Function { dll: dll.into(), name: name.into(), ordinal, answer })
        };
        assert_eq!(parse_line("$a!Open@1 number 0"), function("$a", "Open", 1, Answer::Number(0)));
        assert_eq!(
            parse_line(r"b.dll!Root path Y:\my files\"),
            function("b.dll", "Root", 0, Answer::Path(r"Y:\my files\".into()))
        );
        assert_eq!(
            parse_line("b.dll!Root path"),
            function("b.dll", "Root", 0, Answer::Path("".into()))
        );
        assert_eq!(parse_line("$a!V fill 1.2"), function("$a", "V", 0, Answer::Fill("1.2".into())));
        for line in
            ["a!b", "a number 1", "!b number 1", "a!b@x number 1", "a!b number x", "a!b sz 1"]
        {
            assert!(parse_line(line).is_err(), "{line}");
        }
    }

    #[test]
    fn each_function_has_an_answer_of_its_own() {
        let number = code("a".into(), Ready::Number(7)).unwrap();
        let wide = code("b".into(), Ready::Wide(vec![65, 0])).unwrap();
        let fill = code("c".into(), Ready::Fill(b"1.2\0".to_vec())).unwrap();
        let mut buf = [9u8; 5];
        unsafe {
            assert_eq!(number(0, std::ptr::null_mut(), 0), 7);
            assert_eq!(*(wide(0, std::ptr::null_mut(), 0) as *const [u16; 2]), [65, 0]);
            assert_eq!(fill(0, buf.as_mut_ptr(), 3), 0);
            assert_eq!(buf, [9; 5]);
            assert_eq!(fill(0, buf.as_mut_ptr(), 4), 0);
        }
        assert_eq!(&buf, b"1.2\0\x09");
    }
}
