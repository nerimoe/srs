#![allow(non_snake_case, non_camel_case_types)]
// Functions that install hooks take an `HMODULE`: a loaded module, or null for all of them.
#![allow(clippy::not_unsafe_ptr_arg_deref)]

pub mod clock;
pub mod config;
pub mod gfx;
pub mod netenv;
pub mod openssl;
pub mod pc;

use windows_sys::core::HRESULT;
use windows_sys::Win32::Foundation::S_OK;

use winhook::iobuf::failed;

pub use config::PlatformConfig;

pub fn platform_hook_init(cfg: &PlatformConfig) -> HRESULT {
    for hr in [gfx::init(&cfg.gfx), openssl::init(&cfg.openssl)] {
        if failed(hr) {
            return hr;
        }
    }
    S_OK
}
