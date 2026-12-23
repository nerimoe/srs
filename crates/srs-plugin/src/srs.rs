//! Typed wrapper for the core `"srs"` service.

use std::collections::BTreeMap;
use std::net::Ipv4Addr;
use std::ops::Deref;

use crate::{Flow, Import, Interface, Result, State, Subscription};

/// The plugin that is srs itself, and offers [`Srs`]. Other plugins cannot have its name.
const SRS: &str = "srs";

/// What srs itself offers (`"srs"`): what it was started with, and a way to end it.
#[derive(Clone, Copy)]
pub struct Srs {
    pub interface: Interface,
}

impl Deref for Srs {
    type Target = Interface;
    fn deref(&self) -> &Interface {
        &self.interface
    }
}

impl Import for Srs {
    const INTERFACE: &'static str = "srs";
    fn new(interface: Interface) -> Result<Self> {
        Ok(Self { interface })
    }
}

impl Srs {
    fn text(&self, state: &str) -> Result<String> {
        Ok(self.interface.state(state)?.value(|data| {
            data.map(|d| String::from_utf8_lossy(d).into_owned()).unwrap_or_default()
        }))
    }

    /// The path of `srs.toml`.
    pub fn config(&self) -> Result<String> {
        self.text("config")
    }

    /// The path of the plugins folder.
    pub fn plugins(&self) -> Result<String> {
        self.text("plugins")
    }

    /// The version of srs, e.g. `0.1.0`.
    pub fn version(&self) -> Result<String> {
        self.text("version")
    }

    /// The git commit srs was built from, if known.
    pub fn commit(&self) -> Result<String> {
        self.text("commit")
    }

    /// What to start, if it was given on the command line of srs. Empty otherwise.
    pub fn command(&self) -> Result<String> {
        self.text("command")
    }

    /// The DLLs that connect a process to srs, one for each kind of process (x64 and x86).
    pub fn hooks(&self) -> Result<Vec<String>> {
        Ok(self.text("hooks")?.lines().map(String::from).collect())
    }

    /// More DLLs for every process, from the command line of srs.
    pub fn dlls(&self) -> Result<Vec<String>> {
        Ok(self.text("dlls")?.lines().map(String::from).collect())
    }

    /// The language of what srs writes to the config, e.g. `zh`.
    pub fn language(&self) -> Result<String> {
        self.text("language")
    }

    /// Whether srs was asked for debug output.
    pub fn debug(&self) -> Result<bool> {
        Ok(self.text("debug")? == "1")
    }

    /// The plugins from DLLs that say where their updates are ([`Plugin::UPDATE_URL`]), each DLL
    /// once, whether they run or not.
    ///
    /// Only what srs itself says counts: an updater replaces the DLLs named here, and any plugin
    /// may set a state of a service, also one written by a `.toml` in the plugins folder or over
    /// the `http` API. No other plugin can be called `srs`.
    ///
    /// [`Plugin::UPDATE_URL`]: crate::Plugin::UPDATE_URL
    pub fn updatable(&self) -> Result<Vec<Updatable>> {
        let mut text = String::new();
        self.interface.state("srs.plugins.updatable")?.sources(|source| {
            if source.plugin_name == SRS {
                text = String::from_utf8_lossy(source.data).into_owned();
            }
        });
        let plugin = |line: &str| {
            let mut fields = line.split('\t').map(String::from);
            let mut next = || fields.next();
            Some(Updatable { name: next()?, version: next()?, url: next()?, path: next()? })
        };
        Ok(text.lines().filter_map(plugin).collect())
    }

    /// Whether srs only says what plugins say (`srs.exe --describe`), so that nothing is to start.
    pub fn describing(&self) -> Result<bool> {
        Ok(self.text("describe")? == "1")
    }

    /// Whether srs was started to set it up and not to play (`srs.exe --setup`), so that no game is
    /// to start.
    pub fn setting_up(&self) -> Result<bool> {
        Ok(self.text("setup")? == "1")
    }

    /// Ends srs, with `code` for whoever started it.
    pub fn exit(&self, code: u32) -> Result<()> {
        self.interface.state("exit")?.set(&code.to_le_bytes());
        Ok(())
    }

    /// Fired when a process with the hook has read its settings.
    pub fn on_hook_ready(&self, f: impl Fn() + Send + Sync + 'static) -> Result<Subscription> {
        self.interface.state("srs.hook.ready")?.subscribe(false, move |u| {
            if u.data.is_some() {
                f();
            }
        })
    }

    /// Runs when a process with the hook connects, before it learns its devices and settings.
    pub fn on_handshake(&self, f: impl Fn() + Send + Sync + 'static) -> Result<()> {
        self.interface.hook("handshake")?.attach(move |_| {
            f();
            Flow::Continue
        })
    }

    /// Changes what a game is told as it starts: `registry`, `paths`, `names`, `addresses`,
    /// `network`, `pc` and `functions`, as all plugins together have them. Runs whenever a process with the hook asks.
    /// This is for what applies to whatever others say, such as to lead every server elsewhere;
    /// a plugin that has something to say of its own sets it ([`Self::set_names`] and the like),
    /// where others may know better.
    pub fn on_tables(&self, f: impl Fn(&mut Tables) + Send + Sync + 'static) -> Result<()> {
        self.interface.hook("tables")?.attach(move |h| {
            let mut tables = Tables::decode(h.data());
            f(&mut tables);
            h.set(&tables.encode());
            Flow::Continue
        })
    }

    /// The ID of the game, such as `SDEZ`, as `[srs.platform]` has it.
    pub fn game_id(&self) -> Result<String> {
        self.text("game_id")
    }

    /// The kind of cabinet, such as `ACA1`, as `[srs.platform]` has it.
    pub fn platform_id(&self) -> Result<String> {
        self.text("platform_id")
    }

    /// The version of the game, such as `2.55.00`. Empty if nobody knows it.
    pub fn game_version(&self) -> Result<String> {
        self.text("game_version")
    }

    /// Makes the game find `values` in the registry of Windows, in place of what is really there:
    /// each is a key such as `HKLM\SYSTEM\SEGA\SystemProperty\keychip`, the name of a value in
    /// it, and the value. They replace what this plugin has set before, and are gone when it
    /// stops. A key that has any such value is all made up: what it does not have is not there.
    /// Games read them from when they start; of several plugins, the one loaded last counts for a
    /// value.
    pub fn set_registry(&self, values: &[(&str, &str, RegValue)]) -> Result<()> {
        let state = self.interface.state("registry")?;
        let lines: Vec<String> = values.iter().map(|(key, name, v)| v.line(key, name)).collect();
        state.set(lines.join("\n").as_bytes());
        Ok(())
    }

    /// Makes the game find the files and folders of each `from` at its `to` instead, such as
    /// `("E:", r"D:\game\amfs\")`: every path that starts with `from`, whatever the case and the kind
    /// of slash, as long as `from` ends where a part of the path does. `to` is absolute; with a `\\`
    /// at its end it is a folder. Of several that fit a path, the longest `from` counts. They
    /// replace what this plugin has set before, and are gone when it stops. Games go by them from
    /// when they start; of several plugins, the one loaded last counts for a `from`.
    pub fn set_paths(&self, paths: &[(&str, &str)]) -> Result<()> {
        let state = self.interface.state("paths")?;
        let line = |(from, to): &(&str, &str)| {
            format!("{} {to}", from.replace('%', "%25").replace(' ', "%20"))
        };
        let lines: Vec<String> = paths.iter().map(line).collect();
        state.set(lines.join("\n").as_bytes());
        Ok(())
    }

    /// Has the processes of the game tell when they write to these files, see
    /// [`Self::on_file_written`]: absolute paths as they are on this PC, where a folder stands for
    /// all that is in it. They replace what this plugin has set before, and are gone when it stops.
    /// Games go by them from when they start.
    pub fn set_watched(&self, paths: &[&str]) -> Result<()> {
        let state = self.interface.state("watched")?;
        let line = |path: &&str| path.replace('%', "%25").replace(' ', "%20");
        let lines: Vec<String> = paths.iter().map(line).collect();
        state.set(lines.join("\n").as_bytes());
        Ok(())
    }

    /// Fired with the path of a file of [`Self::set_watched`], of whichever plugin, each time a
    /// process of the game has written to it. Writes that follow each other closely may come as
    /// one, and the file may still be open and about to be written to again.
    pub fn on_file_written(
        &self,
        f: impl Fn(&str) + Send + Sync + 'static,
    ) -> Result<Subscription> {
        self.interface.state("srs.file.written")?.subscribe(false, move |u| {
            if let Some(path) = u.data.and_then(|data| std::str::from_utf8(data).ok()) {
                f(path);
            }
        })
    }

    /// Makes each name that the game looks up lead to its server instead, such as
    /// `("naominet.jp", "my.server")`: a host name or an address. An empty server is nowhere, so
    /// that the name does not exist; `*` is where Windows says. A name that starts with `*` is
    /// every name that ends with the rest, such as `*.loc`; the name itself counts before an
    /// ending, and a longer ending before a shorter one. They replace what this plugin has set
    /// before, and are gone when it stops. Games go by them from when they start; of several
    /// plugins, the one loaded last counts for a name.
    pub fn set_names(&self, names: &[(&str, &str)]) -> Result<()> {
        let state = self.interface.state("names")?;
        let lines: Vec<String> = names
            .iter()
            .map(|(name, server)| format!("{name} {server}").trim().to_string())
            .collect();
        state.set(lines.join("\n").as_bytes());
        Ok(())
    }

    /// Makes connections of the game to each address go to another one instead, at the same
    /// port: `(from, to)`. The game still believes to be connected to `from`. They replace what
    /// this plugin has set before, and are gone when it stops. Games go by them from when they
    /// start; of several plugins, the one loaded last counts for a `from`.
    pub fn set_addresses(&self, addresses: &[(Ipv4Addr, Ipv4Addr)]) -> Result<()> {
        let state = self.interface.state("addresses")?;
        let lines: Vec<String> =
            addresses.iter().map(|(from, to)| format!("{from} {to}")).collect();
        state.set(lines.join("\n").as_bytes());
        Ok(())
    }

    /// Makes the game believe that the PC is in `network`, in place of the one it is in, or in
    /// none of its own with `None`. It replaces what this plugin has set before, and is gone when
    /// it stops. Games see it from when they start; of several plugins, the one loaded last counts.
    pub fn set_network(&self, network: Option<&Network>) -> Result<()> {
        let state = self.interface.state("network")?;
        state.set(network.map(Network::lines).unwrap_or_default().as_bytes());
        Ok(())
    }

    /// Makes the game see `pc` in place of this PC, where it says anything. It replaces what this
    /// plugin has set before, and is gone when it stops. Games see it from when they start; of
    /// several plugins, the one loaded last counts for each part.
    pub fn set_pc(&self, pc: &Pc) -> Result<()> {
        self.interface.state("pc")?.set(pc.lines().as_bytes());
        Ok(())
    }

    /// Makes functions of DLLs answer something, for a game that asks for them with
    /// `GetProcAddress`: each is the name of the DLL, that of the function, with `@` and its
    /// ordinal if the game may ask for that, and the answer. They are called as functions of C. A
    /// DLL whose name starts with `$` need not be there: the game can load it, and it has these
    /// functions alone. They replace what this plugin has set before, and are gone when it stops.
    /// Games go by them from when they start; of several plugins, the one loaded last counts for a
    /// function.
    pub fn set_functions(&self, functions: &[(&str, &str, Answer)]) -> Result<()> {
        let lines: Vec<String> =
            functions.iter().map(|(dll, name, answer)| answer.line(dll, name)).collect();
        self.interface.state("functions")?.set(lines.join("\n").as_bytes());
        Ok(())
    }

    /// DIP switch `n` (1 to 8) of the cabinet. The game gets it when it starts.
    pub fn dipsw(&self, n: u8) -> Result<DipSwitch> {
        self.interface.state(&format!("dipsw.{n}")).map(DipSwitch)
    }
}

/// A plugin that says where its updates are, see [`Srs::updatable`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Updatable {
    pub name: String,
    /// As the plugin says.
    pub version: String,
    /// Of its update manifest.
    pub url: String,
    /// Its DLL in the plugins folder, not the copy that runs.
    pub path: String,
}

/// The network that a game believes the PC to be in, see [`Srs::set_network`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Network {
    /// The address of the PC.
    pub local: Ipv4Addr,
    pub router: Ipv4Addr,
    /// The network itself, such as `192.168.100.0`.
    pub subnet: Ipv4Addr,
    /// Where what the game sends to everyone of the network goes, if anywhere else.
    pub broadcast: Option<Ipv4Addr>,
    pub mac: [u8; 6],
}

impl Network {
    /// As the state `network` of `srs` has it: `local`, `router`, `subnet`, `broadcast` and
    /// `mac`, each on a line with its value.
    pub fn lines(&self) -> String {
        let [a, b, c, d, e, f] = self.mac;
        let mut lines = format!(
            "local {}\nrouter {}\nsubnet {}\nmac {a:02x}:{b:02x}:{c:02x}:{d:02x}:{e:02x}:{f:02x}",
            self.local, self.router, self.subnet
        );
        if let Some(broadcast) = self.broadcast {
            lines.push_str(&format!("\nbroadcast {broadcast}"));
        }
        lines
    }
}

/// What a PC is like to a game, see [`Srs::set_pc`]. `None` is as it is.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Pc {
    /// The name of the computer.
    pub name: Option<String>,
    /// The time zone, in minutes east of UTC.
    pub timezone: Option<i32>,
    /// Days that are over early.
    pub day: Option<Day>,
    /// Whether the game may set the clock and the time zone. If not, it believes to have done so.
    pub set_clock: Option<bool>,
    /// Whether the game may restart Windows or shut it down. If not, it believes to have done so.
    pub restart: Option<bool>,
    /// Hides drives whose device has one of these in its name, such as `CdRom`.
    pub hidden: Vec<String>,
}

/// Days that seem to have fewer minutes, so that the game never sees the last ones.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Day {
    /// The minute at which each day starts, in UTC.
    pub starts: u16,
    /// How many of its 1440 minutes the game sees: it passes slower, to make up for it.
    pub lasts: u16,
}

impl Pc {
    /// As the state `pc` of `srs` has it: `name`, `timezone`, `day`, `set_clock`, `restart` and
    /// `hidden`, each on a line with its value.
    pub fn lines(&self) -> String {
        let may = |yes: bool| if yes { "yes" } else { "no" }.to_string();
        let hidden = (!self.hidden.is_empty()).then(|| self.hidden.join(" "));
        let parts = [
            ("name", self.name.as_ref().map(|name| name.replace(['\r', '\n'], " "))),
            ("timezone", self.timezone.map(|minutes| minutes.to_string())),
            ("day", self.day.map(|day| format!("{} {}", day.starts, day.lasts))),
            ("set_clock", self.set_clock.map(may)),
            ("restart", self.restart.map(may)),
            ("hidden", hidden),
        ];
        let lines = parts.into_iter().filter_map(|(what, v)| v.map(|v| format!("{what} {v}")));
        lines.collect::<Vec<_>>().join("\n")
    }
}

/// What a function answers, see [`Srs::set_functions`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Answer {
    Number(u32),
    /// Where the game finds this path ([`Srs::set_paths`]), as a wide string. If it leads nowhere
    /// else, the function stays as it is. An empty one is an empty string.
    Path(String),
    /// 0, with this text where the second argument points, if the third says that there is room.
    Fill(String),
}

impl Answer {
    /// As the state `functions` of `srs` has it, one per line.
    pub fn line(&self, dll: &str, function: &str) -> String {
        match self {
            Self::Number(n) => format!("{dll}!{function} number {n}"),
            Self::Path(path) => format!("{dll}!{function} path {path}").trim_end().to_string(),
            Self::Fill(text) => format!("{dll}!{function} fill {text}"),
        }
    }
}

/// A value of the registry, see [`Srs::set_registry`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RegValue {
    Dword(u32),
    /// Without line breaks.
    Text(String),
    Binary(Vec<u8>),
    /// A text that is listed, but cannot be read.
    Void,
}

impl RegValue {
    /// As the state `registry` of `srs` has it, one value per line:
    /// `<key>\<name> dword <number>`, `sz <text>`, `binary <hex>` or `void`, with `%20` for a
    /// space and `%25` for a `%` in the key and the name.
    pub fn line(&self, key: &str, name: &str) -> String {
        let path = format!("{}\\{name}", key.trim_end_matches('\\'));
        let path = path.replace('%', "%25").replace(' ', "%20");
        match self {
            Self::Dword(number) => format!("{path} dword {number}"),
            Self::Text(text) => format!("{path} sz {}", text.replace(['\r', '\n'], " ")),
            Self::Binary(bytes) => {
                let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
                format!("{path} binary {hex}")
            }
            Self::Void => format!("{path} void"),
        }
    }
}

/// What a game is told as it starts, see [`Srs::on_tables`]: tables of lines, which are those of the
/// state with the same name.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Tables(BTreeMap<String, Vec<String>>);

impl Tables {
    /// From lines of `<table> <line>`.
    pub fn decode(data: &[u8]) -> Self {
        let mut tables = Self::default();
        for (table, line) in String::from_utf8_lossy(data).lines().filter_map(|l| l.split_once(' '))
        {
            tables.push(table, line);
        }
        tables
    }

    pub fn encode(&self) -> Vec<u8> {
        let lines = self.0.iter().flat_map(|(t, lines)| lines.iter().map(move |l| (t, l)));
        lines.map(|(table, line)| format!("{table} {line}\n")).collect::<String>().into_bytes()
    }

    pub fn lines(&self, table: &str) -> &[String] {
        self.0.get(table).map_or(&[], Vec::as_slice)
    }

    pub fn push(&mut self, table: &str, line: impl Into<String>) {
        self.0.entry(table.to_string()).or_default().push(line.into());
    }

    /// Replaces all lines of `table`.
    pub fn set(&mut self, table: &str, lines: Vec<String>) {
        self.0.insert(table.to_string(), lines);
    }
}

/// A DIP switch of the cabinet, see [`Srs::dipsw`].
#[must_use]
#[derive(Clone)]
pub struct DipSwitch(pub State);

impl DipSwitch {
    pub fn set(&self, on: bool) {
        self.0.set(&[u8::from(on)]);
    }
}
