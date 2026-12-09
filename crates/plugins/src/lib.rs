//! Plugins: how they are loaded, and the built-in ones that come with srs (`builtin` for
//! hardware devices, `launch` and `auto` for startup/config resolution, game plugins like
//! `maimai`/`ongeki`/`chunithm`, and `legacy` for old IO DLLs). They all use the same plugin
//! interface.

pub mod auto;
mod builtin;
mod exports;
mod games;
mod host;
pub mod launch;
mod legacy;
mod loader;

pub use builtin::init as builtin_init;
pub use host::test::TestBus;
pub use loader::{bootstrap_launch, load_plugins, LaunchSession};
