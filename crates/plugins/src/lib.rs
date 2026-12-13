//! Plugins: how they are loaded, and the built-in plugins. They all use the same plugin interface
//! as any other plugin.

mod amdaemon;
mod auto;
mod config;
mod data;
mod devices;
mod duolinguo;
mod emulate;
mod exports;
mod frame;
mod games;
mod host;
mod icf;
mod instances;
pub mod kernel;
mod keyboard;
mod launch;
mod legacy;
mod loader;
mod mux;
mod segatools;

pub use host::test::TestBus;
pub use kernel::Kernel;
pub use loader::Host;
