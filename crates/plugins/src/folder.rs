//! Tells when something in a folder changes, as Windows says so: nobody has to keep looking.

use std::os::windows::ffi::OsStrExt;
use std::path::Path;
use std::time::Duration;

use windows_sys::Win32::Foundation::{HANDLE, INVALID_HANDLE_VALUE, WAIT_OBJECT_0};
use windows_sys::Win32::Storage::FileSystem::{
    FindCloseChangeNotification, FindFirstChangeNotificationW, FindNextChangeNotification,
    FILE_NOTIFY_CHANGE_FILE_NAME, FILE_NOTIFY_CHANGE_LAST_WRITE, FILE_NOTIFY_CHANGE_SIZE,
};
use windows_sys::Win32::System::Threading::{WaitForSingleObject, INFINITE};

/// The changes of the files in one folder, not of those in its folders: files that come, go, get
/// another name or are written.
pub struct Changes(HANDLE);

// A handle of Windows, which any thread may wait for.
unsafe impl Send for Changes {}

impl Changes {
    /// `None` if `dir` cannot be watched, such as when it is not there.
    pub fn of(dir: &Path) -> Option<Self> {
        let dir: Vec<u16> = dir.as_os_str().encode_wide().chain([0]).collect();
        let what =
            FILE_NOTIFY_CHANGE_FILE_NAME | FILE_NOTIFY_CHANGE_LAST_WRITE | FILE_NOTIFY_CHANGE_SIZE;
        let handle = unsafe { FindFirstChangeNotificationW(dir.as_ptr(), 0, what) };
        (!handle.is_null() && handle != INVALID_HANDLE_VALUE).then_some(Self(handle))
    }

    /// Waits until something has changed since [`Self::of`] or the last time this returned
    /// `Some(true)`: Windows remembers what happens in between. `Some(false)` if `timeout` is
    /// over first, `None` if the folder can no longer be watched.
    pub fn wait(&self, timeout: Option<Duration>) -> Option<bool> {
        let ms = timeout.map_or(INFINITE, |t| t.as_millis().min(u128::from(INFINITE - 1)) as u32);
        if unsafe { WaitForSingleObject(self.0, ms) } != WAIT_OBJECT_0 {
            return timeout.map(|_| false);
        }
        (unsafe { FindNextChangeNotification(self.0) } != 0).then_some(true)
    }
}

impl Drop for Changes {
    fn drop(&mut self) {
        unsafe { FindCloseChangeNotification(self.0) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_file_that_comes_or_is_written_is_told_and_nothing_else() {
        let dir = std::env::temp_dir().join(format!("srs-folder-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        assert!(Changes::of(&dir).is_none());
        std::fs::create_dir_all(dir.join("inner")).unwrap();
        let changes = Changes::of(&dir).unwrap();
        let soon = Some(Duration::from_millis(100));
        assert_eq!(changes.wait(soon), Some(false));
        std::fs::write(dir.join("a.dll"), b"1").unwrap();
        assert_eq!(changes.wait(Some(Duration::from_secs(5))), Some(true));
        // One write may be told in several steps.
        while changes.wait(soon) == Some(true) {}
        std::fs::write(dir.join("a.dll"), b"12").unwrap();
        assert_eq!(changes.wait(Some(Duration::from_secs(5))), Some(true));
        while changes.wait(soon) == Some(true) {}
        std::fs::write(dir.join("inner").join("b.dll"), b"1").unwrap();
        assert_eq!(changes.wait(soon), Some(false));
        drop(changes);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
