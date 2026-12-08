//! Plugins: how they are loaded, and the two that come with srs. `builtin` handles all commands,
//! `legacy` loads old IO DLLs. They use the same interface as everyone else's plugins.

mod builtin;
mod exports;
mod host;
mod legacy;
mod loader;

pub use loader::load_plugins;
