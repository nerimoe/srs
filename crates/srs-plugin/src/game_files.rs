//! How the plugin of a game tells srs what the game looks like on disk, for srs to recognize it.

use std::fmt::Write;

/// The files of a game, see [`Plugin::GAME_FILES`](crate::Plugin::GAME_FILES). The IDs that the
/// game may have are those of [`Plugin::GAMES`](crate::Plugin::GAMES), the most common one first:
/// that is what it is if its files do not tell.
#[derive(Clone, Copy, Debug)]
pub struct GameFiles {
    /// The name of its exe, which tells it from other games. srs looks in the folder that it runs
    /// in, and in `bin` and `Package` there. All other files are named from where the exe is.
    pub exe: &'static str,
    /// What it is started with.
    pub args: &'static str,
    /// The kind of cabinet, such as `ACA1`.
    pub platform: &'static str,
    /// Where its ID is, for a game whose exe is the same for several. The first that says one
    /// counts.
    pub id: &'static [Place],
    /// Where its version is, as three numbers. The first that says one counts.
    pub version: &'static [Place],
}

/// Something that a file says.
#[derive(Clone, Copy, Debug)]
pub enum Place {
    /// The values of keys in a `.conf` or `.ini`, such as `project.gameid` for `gameid` in
    /// `[project]`, whatever the case.
    Conf { file: &'static str, keys: &'static [&'static str] },
    /// The text of elements of an XML file, such as `version/major`.
    Xml { file: &'static str, keys: &'static [&'static str] },
    /// The one of [`Plugin::GAMES`](crate::Plugin::GAMES) that is a string in .NET code.
    Literal { file: &'static str },
}

impl Place {
    fn line(&self) -> String {
        match self {
            Self::Conf { file, keys } => format!("conf {} {file}", keys.join(",")),
            Self::Xml { file, keys } => format!("xml {} {file}", keys.join(",")),
            Self::Literal { file } => format!("literal - {file}"),
        }
    }
}

impl GameFiles {
    /// As [`Registrar::game_files`](crate::Registrar::game_files) takes it.
    pub fn text(&self) -> String {
        let mut text = format!("exe {}\n", self.exe);
        let _ = writeln!(text, "args {}", self.args);
        let _ = writeln!(text, "platform {}", self.platform);
        for place in self.id {
            let _ = writeln!(text, "id {}", place.line());
        }
        for place in self.version {
            let _ = writeln!(text, "version {}", place.line());
        }
        text
    }
}
