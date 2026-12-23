//! Tells when the process writes to a file that somebody wants to know of: the files and folders
//! of [`watch_push_lines`], by where they really are. Whoever was given to [`watch_set_sink`]
//! hears the path, once for each write; it is called on the thread that writes, so it has to be
//! quick.

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock, RwLock};

use windows_sys::Win32::Foundation::{GENERIC_ALL, GENERIC_WRITE, HANDLE};

type Sink = Box<dyn Fn(&str) + Send + Sync>;

/// What to tell of, as [`normal`] has it.
static WATCHED: RwLock<Vec<String>> = RwLock::new(Vec::new());
static SINK: OnceLock<Sink> = OnceLock::new();
/// The open handles of files that are told of, with their paths.
static OPEN: Mutex<Option<HashMap<usize, String>>> = Mutex::new(None);
/// How many there are in `OPEN`, so that a write to any other file costs one load.
static COUNT: AtomicUsize = AtomicUsize::new(0);

/// A path as paths are compared: whatever the case and the kind of slash.
fn normal(path: &str) -> String {
    path.trim().replace('/', "\\").to_lowercase()
}

/// Takes the files and folders to tell of, one per line, with `%20` for a space and `%25` for a
/// `%`: absolute paths, as they are on this PC. A folder stands for all that is in it. Returns
/// what is wrong with lines that are not taken.
pub fn watch_push_lines<'a>(lines: impl Iterator<Item = &'a str>) -> Vec<String> {
    let mut wrong = Vec::new();
    let mut watched = WATCHED.write().unwrap();
    for line in lines.map(str::trim).filter(|line| !line.is_empty()) {
        let path = normal(&line.replace("%20", " ").replace("%25", "%"));
        let path = path.trim_end_matches('\\').to_string();
        if path.len() < 3 || !path.contains('\\') {
            wrong.push(format!("'{line}' is not an absolute path"));
        } else if !watched.contains(&path) {
            watched.push(path);
        }
    }
    wrong
}

/// Whoever hears of writes. Only the first one is taken.
pub fn watch_set_sink(sink: impl Fn(&str) + Send + Sync + 'static) {
    let _ = SINK.set(Box::new(sink));
}

fn is_watched(path: &str) -> bool {
    let path = normal(path);
    let fits = |watched: &String| {
        path.strip_prefix(watched.as_str())
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('\\'))
    };
    WATCHED.read().unwrap().iter().any(fits)
}

/// A file has been opened as `fd`, to do what `access` says.
pub fn opened(path: &str, access: u32, fd: HANDLE) {
    if access & (GENERIC_WRITE | GENERIC_ALL) == 0 || WATCHED.read().unwrap().is_empty() {
        return;
    }
    if is_watched(path) {
        let mut open = OPEN.lock().unwrap();
        let open = open.get_or_insert_with(HashMap::new);
        open.insert(fd as usize, path.to_string());
        COUNT.store(open.len(), Ordering::Release);
    }
}

/// `fd` has been written to.
pub fn written(fd: HANDLE) {
    if COUNT.load(Ordering::Acquire) == 0 {
        return;
    }
    let path = OPEN.lock().unwrap().as_ref().and_then(|open| open.get(&(fd as usize)).cloned());
    if let (Some(path), Some(sink)) = (path, SINK.get()) {
        sink(&path);
    }
}

/// `fd` is closed.
pub fn closed(fd: HANDLE) {
    if COUNT.load(Ordering::Acquire) == 0 {
        return;
    }
    let mut open = OPEN.lock().unwrap();
    if let Some(open) = open.as_mut() {
        open.remove(&(fd as usize));
        COUNT.store(open.len(), Ordering::Release);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_to_watched_files_are_told_and_no_others() {
        static TOLD: Mutex<Vec<String>> = Mutex::new(Vec::new());
        watch_set_sink(|path| TOLD.lock().unwrap().push(path.to_string()));
        let wrong = watch_push_lines(
            ["D:\\Game\\amfs\\sysfile.dat", "d:/my%20data/", "nowhere"].into_iter(),
        );
        assert_eq!(wrong, ["'nowhere' is not an absolute path"]);
        let fd = |n: usize| n as HANDLE;
        opened("d:/game/AMFS/sysfile.dat", GENERIC_WRITE, fd(1));
        opened(r"D:\My Data\deep\save", GENERIC_WRITE, fd(2));
        // Read only, next to a watched file, and one whose name only starts like a watched folder.
        opened(r"D:\Game\amfs\sysfile.dat", 0x8000_0000, fd(3));
        opened(r"D:\Game\amfs\ICF1", GENERIC_WRITE, fd(4));
        opened(r"D:\My Data2\save", GENERIC_WRITE, fd(5));
        for n in 1..=5 {
            written(fd(n));
        }
        closed(fd(1));
        written(fd(1));
        assert_eq!(*TOLD.lock().unwrap(), ["d:/game/AMFS/sysfile.dat", r"D:\My Data\deep\save"]);
    }
}
