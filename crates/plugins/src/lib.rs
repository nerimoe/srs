//! Plugins: how they are loaded, and the built-in plugins (`auto`, `config`, `emulate`, `launch`,
//! hardware device plugins, game plugins `mai2`/`mu3`/`chusan`/`chuni`, and `legacy` for old IO
//! DLLs). They all use the same plugin interface.

pub mod auto;
pub mod config;
mod devices;
mod emulate;
mod exports;
mod games;
mod host;
mod icf;
mod instances;
pub mod launch;
mod legacy;
mod loader;

pub use host::test::TestBus;
pub use loader::{load_plugins, LoadedPlugins};
