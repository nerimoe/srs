//! Plugins: how they are loaded, and the built-in plugins. They all use the same plugin interface
//! as any other plugin.

mod allnet;
mod amdaemon;
mod amvideo;
mod auto;
mod clock;
mod config;
pub mod core;
mod data;
mod devices;
mod dns;
mod dump;
mod duolinguo;
mod dvd;
mod emulate;
mod exports;
mod folder;
mod frame;
mod games;
mod host;
mod http;
mod icf;
mod instances;
mod keyboard;
mod keychip;
mod keys;
mod launch;
mod legacy;
mod loader;
mod mux;
mod netenv;
mod pcbid;
mod real;
mod relay;
mod segatools;
mod system;
mod system_info;
mod update;
mod vfs;
mod webui;
mod windows;

pub use core::Core;
pub use host::test::TestBus;
pub use loader::Host;
pub use update::{describe_plugin, CHECK_PLUGIN_ARG};
