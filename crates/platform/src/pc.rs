//! What the PC says of itself to the game, and what the game may do to it, as plugins have it (the
//! state `pc` of `srs`). Nothing is different without them.

use std::ffi::c_void;
use std::ptr;
use std::sync::OnceLock;

use windows_sys::Win32::Foundation::{
    SetLastError, BOOL, ERROR_INSUFFICIENT_BUFFER, ERROR_INVALID_PARAMETER, ERROR_SUCCESS,
};
use windows_sys::Win32::Storage::FileSystem::QueryDosDeviceW;

use winhook::dprintf;
use winhook::pe::{hook_table_apply, HookSymbol};

use crate::clock::{self, Day};

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Pc {
    name: Option<String>,
    /// In minutes east of UTC.
    timezone: Option<i32>,
    day: Option<Day>,
    keeps_clock: bool,
    keeps_running: bool,
    /// Drives whose device has one of these in its name are not there.
    hidden: Vec<String>,
}

impl Pc {
    /// Takes in `<what> <value>`, see "Formats" in docs/plugins.md.
    fn take(&mut self, line: &str) -> Result<(), String> {
        let (what, value) = line.trim().split_once(' ').ok_or("needs a value")?;
        let value = value.trim();
        let wrong = |_| format!("'{value}' is not a number");
        let may = || match value {
            "yes" => Ok(true),
            "no" => Ok(false),
            _ => Err(format!("'{value}' is neither yes nor no")),
        };
        match what {
            "name" => self.name = Some(value.to_string()),
            "timezone" => self.timezone = Some(value.parse().map_err(wrong)?),
            "day" => {
                let (starts, lasts) = value.split_once(' ').ok_or("a day needs two numbers")?;
                let (starts, lasts) =
                    (starts.parse().map_err(wrong)?, lasts.trim().parse().map_err(wrong)?);
                self.day = Some(Day::new(starts, lasts).ok_or("a day has 1440 minutes")?);
            }
            "set_clock" => self.keeps_clock = !may()?,
            "restart" => self.keeps_running = !may()?,
            "hidden" => self.hidden = value.split_whitespace().map(str::to_string).collect(),
            _ => return Err(format!("'{what}' is nothing that a PC has")),
        }
        Ok(())
    }
}

static NAME: OnceLock<String> = OnceLock::new();
static HIDDEN: OnceLock<Vec<String>> = OnceLock::new();
static mut NEXT_QUERY_DOS_DEVICE_W: *const c_void = ptr::null();

unsafe extern "system" fn hook_get_computer_name_a(dest: *mut u8, len: *mut u32) -> BOOL {
    if dest.is_null() || len.is_null() {
        SetLastError(ERROR_INVALID_PARAMETER);
        return 0;
    }
    let name = NAME.get().map_or("", String::as_str);
    let required = (name.len() + 1) as u32;
    if *len < required {
        *len = required;
        SetLastError(ERROR_INSUFFICIENT_BUFFER);
        return 0;
    }
    dprintf!("PC: its name is {name}\n");
    ptr::copy_nonoverlapping(name.as_ptr(), dest, name.len());
    *dest.add(name.len()) = 0;
    *len = name.len() as u32;
    SetLastError(ERROR_SUCCESS);
    1
}

unsafe extern "system" fn hook_exit_windows_ex(_flags: u32, _reason: u32) -> BOOL {
    dprintf!("PC: the game may not restart it\n");
    1
}

unsafe extern "system" fn hook_query_dos_device_w(
    dev_name: *const u16,
    target_path: *mut u16,
    max_chars: u32,
) -> u32 {
    type Query = unsafe extern "system" fn(*const u16, *mut u16, u32) -> u32;
    let next: Query = match NEXT_QUERY_DOS_DEVICE_W.is_null() {
        true => QueryDosDeviceW,
        false => std::mem::transmute::<*const c_void, Query>(NEXT_QUERY_DOS_DEVICE_W),
    };

    let n = next(dev_name, target_path, max_chars);
    if n > 0 && !target_path.is_null() {
        let text = String::from_utf16_lossy(std::slice::from_raw_parts(target_path, n as usize));
        if HIDDEN.get().is_some_and(|all| all.iter().any(|hidden| text.contains(hidden.as_str()))) {
            dprintf!("PC: hiding a drive\n");
            return 0;
        }
    }
    n
}

/// Makes the game see the PC that `lines` tell of, and says which lines are wrong. Once.
pub fn install_lines<'a>(lines: impl IntoIterator<Item = &'a str>) -> Vec<String> {
    let mut pc = Pc::default();
    let wrong = lines
        .into_iter()
        .filter_map(|line| pc.take(line).err().map(|why| format!("'{line}': {why}")))
        .collect();

    clock::init(pc.timezone, pc.day, pc.keeps_clock);
    let hook = |dll, symbol| unsafe { hook_table_apply(ptr::null_mut(), dll, &[symbol]) };
    if let Some(name) = pc.name {
        let _ = NAME.set(name);
        let patch = hook_get_computer_name_a as *const c_void;
        hook("kernel32.dll", HookSymbol::new("GetComputerNameA", patch, None));
    }
    if pc.keeps_running {
        let patch = hook_exit_windows_ex as *const c_void;
        hook("user32.dll", HookSymbol::new("ExitWindowsEx", patch, None));
    }
    if !pc.hidden.is_empty() {
        let _ = HIDDEN.set(pc.hidden);
        let patch = hook_query_dos_device_w as *const c_void;
        let next = std::ptr::addr_of_mut!(NEXT_QUERY_DOS_DEVICE_W);
        hook("kernel32.dll", HookSymbol::new("QueryDosDeviceW", patch, Some(next)));
    }
    wrong
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lines_make_a_pc_and_wrong_ones_change_nothing() {
        let mut pc = Pc::default();
        for line in [
            "name ACAE01A99999999",
            "timezone -90",
            "day 1320 1140",
            "set_clock no",
            "restart no",
            "hidden CdRom  Floppy",
        ] {
            pc.take(line).unwrap();
        }
        let whole = Pc {
            name: Some("ACAE01A99999999".into()),
            timezone: Some(-90),
            day: Day::new(1320, 1140),
            keeps_clock: true,
            keeps_running: true,
            hidden: vec!["CdRom".into(), "Floppy".into()],
        };
        assert_eq!(pc, whole);
        for line in
            ["name", "timezone x", "day 5", "day 1440 1", "day 0 0", "restart maybe", "color red"]
        {
            assert!(pc.take(line).is_err(), "{line}");
        }
        assert_eq!(pc, whole);
        pc.take("restart yes").unwrap();
        assert!(!pc.keeps_running);
    }
}
