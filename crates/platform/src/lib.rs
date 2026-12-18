#![allow(non_snake_case, non_camel_case_types)]
// Functions that install hooks take an `HMODULE`: a loaded module, or null for all of them.
#![allow(clippy::not_unsafe_ptr_arg_deref)]

pub mod amvideo;
pub mod clock;
pub mod config;
pub mod dvd;
pub mod gfx;
pub mod misc;
pub mod netenv;
pub mod openssl;
pub mod pcbid;
pub mod system;
pub mod vfs;

use windows_sys::core::HRESULT;
use windows_sys::Win32::Foundation::{HMODULE, S_OK};

use winhook::iobuf::failed;

pub use config::PlatformConfig;

pub fn platform_hook_init(cfg: &PlatformConfig, game_id: &str, redir_mod: HMODULE) -> HRESULT {
    macro_rules! check {
        ($expr:expr) => {{
            let hr = $expr;
            if failed(hr) {
                return hr;
            }
        }};
    }

    check!(amvideo::init(&cfg.amvideo, redir_mod));
    check!(gfx::init(&cfg.gfx));
    check!(clock::init(&cfg.clock));
    check!(dvd::init(&cfg.dvd));
    check!(misc::init(&cfg.misc));
    check!(pcbid::init(&cfg.pcbid));
    check!(vfs::init(&cfg.vfs, game_id));
    check!(system::init(&cfg.system, &cfg.vfs));
    check!(openssl::init(&cfg.openssl));

    S_OK
}
