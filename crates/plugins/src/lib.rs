//! Plugins: how they are loaded, the ones that come with srs (`builtin`), and legacy IO DLLs.
//! `builtin` uses the same interface as everyone else's plugins.

mod builtin;
mod compat;
mod exports;
mod host;
mod loader;

pub use loader::load_plugins;
