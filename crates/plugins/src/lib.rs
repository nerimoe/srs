//! Plugins: how they are loaded, and the built-in plugins (`auto`, `config`, `emulate`, `launch`,
//! hardware device plugins, game plugins `maimai`/`ongeki`/`chunithm`, and `legacy` for old IO
//! DLLs). They all use the same ABI v4 plugin interface.

pub mod auto;
mod builtin;
pub mod config;
mod exports;
mod games;
mod host;
pub mod launch;
mod legacy;
mod loader;

pub use host::test::TestBus;
pub use loader::{load_plugins, LoadedPlugins};
