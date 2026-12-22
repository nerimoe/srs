//! Built-in plugins for real boards that are plugged into this PC (`real.*`): each is one more
//! source of the device that the game sees, next to the keyboard and other plugins.

use srs_plugin::Registrar;

mod hid;
mod io4;

pub const ALL: [fn(&mut Registrar<'_>); 1] = [io4::register];
