//! Turns old `aimeio` / `mai2io` DLLs into plugins. A DLL that also is a real plugin never gets
//! here, so it can support both srs and segatools. Every symbol is optional.

mod aime;
mod mai2;

use std::sync::{mpsc, Arc, Mutex};

use srs_plugin::abi::HResult;
use srs_plugin::{Error, Host, Plugin, Result};

use crate::loader::Library;

pub fn init(host: Host) -> Result<()> {
    host.add_loader(|file| {
        if !file.has_export("aime_io_nfc_poll") && !file.has_export("mai2_io_poll") {
            return None;
        }
        let path = file.path().to_path_buf();
        Some(Plugin::new(file.stem(), move |host| {
            let lib = Library::load(&path).map_err(Error)?;
            attach(lib, host).map(|_| ())
        }))
    })
}

fn attach(lib: Library, host: Host) -> Result<bool> {
    // A DLL may implement both, and only one of them may work here.
    match (aime::attach(&lib, host), mai2::attach(&lib, host)) {
        (Err(Error(why)), Ok(true)) | (Ok(true), Err(Error(why))) => {
            host.log(why);
            Ok(true)
        }
        (Err(e), _) | (_, Err(e)) => Err(e),
        (Ok(aime), Ok(mai2)) => Ok(aime || mai2),
    }
}

fn check_version(api: &str, version: u16) -> Result<()> {
    match version {
        0..0x0200 => Ok(()),
        _ => Err(Error(format!("unsupported {api} API version 0x{version:04x}"))),
    }
}

fn check_init(function: &str, hr: HResult) -> Result<()> {
    match hr {
        0.. => Ok(()),
        _ => Err(Error(format!("{function} failed: 0x{:08x}", hr as u32))),
    }
}

struct Pending<T> {
    busy: bool,
    result: Option<T>,
}

/// Legacy DLLs only answer when asked, and expect to be asked once per poll of the game. This
/// does it on a separate thread, so the game gets the answer one poll later but never waits.
struct Poller<T> {
    pending: Arc<Mutex<Pending<T>>>,
    request: mpsc::Sender<()>,
}

impl<T: Send + 'static> Poller<T> {
    fn new(poll: impl Fn() -> T + Send + 'static) -> Self {
        let pending = Arc::new(Mutex::new(Pending { busy: false, result: None }));
        let (request, requests) = mpsc::channel();
        let shared = pending.clone();
        std::thread::spawn(move || {
            for () in requests {
                let result = poll();
                *shared.lock().unwrap() = Pending { busy: false, result: Some(result) };
            }
        });
        Self { pending, request }
    }

    /// Takes the last answer and asks again. `None` while the DLL is still at it.
    fn next(&self) -> Option<T> {
        let mut pending = self.pending.lock().unwrap();
        if pending.busy {
            return None;
        }
        pending.busy = self.request.send(()).is_ok();
        pending.result.take()
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[test]
    fn every_answer_is_seen_once_and_nobody_waits() {
        let (answers, next_answer) = mpsc::channel();
        let poller = Poller::new(move || next_answer.recv().unwrap_or(0));
        let wait = || loop {
            match poller.next() {
                Some(answer) => break answer,
                None => std::thread::sleep(Duration::from_millis(1)),
            }
        };
        assert_eq!(poller.next(), None);
        assert_eq!(poller.next(), None);
        for i in 1..5 {
            answers.send(i).unwrap();
        }
        assert_eq!([wait(), wait(), wait(), wait()], [1, 2, 3, 4]);
    }
}
