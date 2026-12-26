# Writing srs Plugins (ABI 1)

Plugins are 64-bit DLLs, also for x86 games, as they run in `srs.exe` and not in the game. They are placed in `srs_plugins` next to `srs.exe` (or where `[srs] plugins` or `SRS_PLUGINS` say) that export `srs_plugin_register` and `srs_plugin_interface`.
They run inside `srs.exe` (separate from the game process), communicate with emulated devices and other plugins over the `bus`, and can be written in Rust (`srs-plugin` crate) or C/C++ (`include/srs_plugin.h`).

A plugin DLL says which interface of srs it was made for, in data that it exports as `srs_plugin_interface`; the SDK and the C header export it for you. srs reads it from the file before it loads the DLL, and does not load one that does not fit: it says so in the log and runs without it. The interface is two tables of functions (`Api`, which a running plugin calls, and `CRegistrar`, for registering) and the structs and function types that go between srs and plugins. A plugin only calls the entries that it knew when it was built, so it says how many of each table it knows and what they are, as a number made of their names and types, and srs compares that with as many entries of its own: a plugin goes on working, without being built again, when srs gets entries at the end of a table. When an entry goes, moves or changes, or anything of the rest changes, plugins built before are left out until they are built with the new SDK. Nothing is kept anywhere: the numbers are part of `srs.exe`, of each DLL, and of the C header, where a test of srs keeps them at what the interface is. A DLL of a plugin that srs does not load is offered to loaders (`Ctx::add_loader`), which may know how to run a plugin of another interface.

What goes between srs and a plugin as functions and structs is kept to services, states, hooks and what starts and stops a plugin. Whatever describes something is text, where a thing more to say is a key or a word more, and not a change of the interface: what a plugin is (its [manifest](#the-manifest)), what its settings are, how the game reaches a device and what srs answers for it, how a reference turns values, and who has to do with whom on the bus. srs leaves out what it does not know of such a text and says so; `ABI_VERSION` changes, and with it every number above, when something in one comes to mean another thing.

For the current runtime architecture, see [`docs/ARCHITECTURE.md`](./ARCHITECTURE.md). For design history, see [`docs/HISTORY.md`](./HISTORY.md).

## Core Concepts

Governing rule: **the core never runs one plugin's code on another plugin's thread, except `Hook`, whose purpose is an explicit synchronous chain.**

The bus exposes **two primitives** — **State** and **Hook** (`Event` was unified into `State`) — organized across services via **Members**, **Refs**, **Connections**, and core-merged **Values**, plus read-only **Graph** enumeration and topology notifications:

| Concept | Semantics |
|---|---|
| **Member (`State`, `Hook`)** | What a service provides, optionally carrying opaque descriptor bytes (`srs_plugin::control::Control`, encoded as `SRSC\x01` or `SRSC\x02` with localized `group_texts`, describes `ControlKind`, `Level`, `group`, `order`, and i18n `Text`). |
| **Ref & `RefTransform`** | A `State` whose backing storage and subscribers belong to another service's `State`, with a declarative core-executed transform (`RefTransform::Identity`, `BitRemap`, or `IntConvert` — no plugin callbacks). Encodes on `set`, decodes on `value`/`sources`/`subscribe`, and preserves caller identity, priority, and connection label. |
| **Connection & Handles** | `Interface::state(name)` returns the plugin's shared unlabelled handle (connected lazily on first `set`, never closed by drop); `Interface::state_as(name, label)` opens a separate labelled connection `(plugin, via service.member, label)`, visible immediately and closed when all clones drop. |
| **Sources, Merge Modes & `Value`** | Each connected source stores `(plugin_id, plugin_name, label, data, rev, changed_rev)`. The provider selects a fixed `MergeMode` when creating the state (`Highest` [default], `Or`, `Max`, `Latest`, `Keyed`), and the core recomputes `value` synchronously on `set`/`release`/close so reads allocate nothing. |
| **State Updates (`subscribe`)** | `subscribe(replay, callback) -> Subscription` delivers `StateUpdate { plugin_id, plugin_name, conn, label, data, value, changed }` (`conn` identifies the connection as in `sources()` and `Graph::connections()`, also when one plugin holds several with the same label) asynchronously onto the subscriber's own bounded queue (`data: None` means released; `replay = true` first replays existing sources). Dropping `Subscription` does nothing (it lives until the plugin stops); `Subscription::cancel()` ends it early, waits for any in-flight callback on another thread, and frees the callback safely. Every `set` is delivered even if `changed` is `false`; zero subscribers = zero notification work (`has_subscribers()` is lock-free). An update set by a thread on the game's path (one srs runs raised: the multiplexer's worker, a thread that sets inputs answers are made from, or a delivery of such an update) is delivered at that raised priority, so a game's output reaches the plugin that shows it without waiting behind the game's busy threads; your thread is back at normal priority for everything else. `Subscription::feeds(&target)` declares that the callback may set `target`, see *Forwards and pending answers*. |
| **Forwards (`forward_to`)** | `state.forward_to(&target, payload) -> Forward`: every change of `state` (a `set`, or a source going away) writes `payload` to `target` (a handle of the same plugin) synchronously and by srs itself — what subscribing and setting `target` in the callback would do, without a thread in between. For signals such as "rebuild your answers". Lives until the plugin stops or `Forward::cancel()`. |
| **`Hook`** | A single ordered synchronous interceptor chain (`Export::hook` / `exclusive_hook` owns run/detach via `Hook`; consumers attach/inspect via `HookRef`). |

A panic in a callback of a Rust plugin is logged once and then treated as `Flow::Continue` (an error for raw devices); a panic in `start` means the plugin is not used. This needs unwinding, so don't build plugins with `panic = "abort"`.

Prefer the asynchronous high-level services in `srs-sega` (`srs_sega::devices` and `srs_sega::games`): writing a `State` (e.g. `nfc.set_card`, `io4.switch`, `mai2.p1_button`) and subscribing to `State`s (e.g. `nfc.on_led_changed`, `io4.on_button_changed`) run asynchronously on your plugin's own thread, so slow hardware or network calls in one plugin can never stall the game or other plugins.

## Writing a Plugin in Rust

```rust
use std::time::Duration;

use srs_sega::{Card, Nfc};
use srs_plugin::{config, export, Ctx, Plugin, Result};

config! {
    #[name(en = "My plugin", zh = "我的插件")]
    struct Settings {
        #[name(en = "Port", zh = "端口")]
        #[doc(en = "Where the reader is connected.", zh = "读卡器连接的端口。")]
        port: String = "COM5",
    }
}

struct MyPlugin;
export!(MyPlugin);

impl Plugin for MyPlugin {
    const NAME: &'static str = "my_plugin";
    type Config = Settings;
    type Uses = Nfc;

    fn start(ctx: Ctx, config: Settings, nfc: Nfc) -> Result<Self> {
        // State updates run asynchronously on a thread of this plugin's own.
        nfc.on_led_changed(move |r, g, b| ctx.log(format!("light: {r},{g},{b}")))?;

        // States can be updated from your own polling thread without stalling anyone else.
        ctx.spawn("reader", move |stop| {
            ctx.log(format!("waiting for cards on {}", config.port));
            while stop.sleep(Duration::from_millis(50)) {
                nfc.set_card(Some(Card::aime([0; 10])));
            }
        })?;
        Ok(Self)
    }
}
```

- **`Config`**: the settings, see below. `()` for none.
- **`Uses`**: the services it needs, as a type or a tuple of up to four: `Nfc`, `(Mai2, Io4)`. `()` for none. `srs-sega` has types for the SEGA device and game ones (`srs_plugin::srs::Srs` / `srs_plugin::device::Devices` for core ones); `srs_plugin::service!` makes one for any other.
- **`PROVIDES`**: the services it offers, opened with `ctx.provide("name")` in `start`. Only their provider can add states, references, and hooks to them.
- **`GAMES`**, **`MIN_SRS`**, **`VERSION`**: where it runs.
- **`GAME_FILES`**: for the plugin of a game, how to tell the game by its files, see [Games](#games).
- **`RESIDENT`**: for plugins that cannot start over, e.g. because of global state. They run until srs ends, and cannot use services except in `ctx.when`.
- **`ctx`** is how a plugin does everything else: `log`, `provide`, `when`, `spawn`, `on_stop`. It stands for what is running right now, and what you register through it, or through services you got from it, goes away with that.
- The value returned by `start` is dropped once the plugin has stopped, so put whatever needs cleanup into it.

More examples are in [examples](../examples).

### The manifest

A plugin registers with what it says of itself, as TOML, and with the function that starts it. `Plugin` and `config!` write it for you, and so does a `Registrar`, which loaders use (`Ctx::add_loader`); a plugin in C writes it out (see [C / C++ Plugins](#c--c-plugins)):

```toml
name = "example"           # these three only for a plugin that is not a DLL of its own,
version = "1.2.0"          # which says them in what it exports
update_url = "https://example.com/example.json"
min_srs = "0.5.0"
games = ["SDEZ"]
provides = ["example"]
uses = ["nfc"]
resident = true
game_files = ["..."]

[category]
order = 300
en = "Lights"

[about]                    # the section of the plugin itself: its name and what it does
en = ["Example", "What it does."]

[about.port]               # a setting, by its key in the section
type = "string"            # bool, int, string, list, any; section for the text of a section.
default = "COM5"           # Not needed with a default, which says it
min = 0                    # for numbers
max = 10
level = "advanced"         # or hidden
secret = true
en = ["Port", "Where the reader is connected."]
zh = ["端口", "读卡器连接的端口。"]
```

Settings are in the config in the order of their tables. A plugin DLL says its name, its version and where its updates are in what it exports as `srs_plugin_interface` (`export!` does, from `Plugin::NAME` and the others; in C, `SRS_PLUGIN_NAME` and the others), which srs reads without running anything of it; if its manifest says them too, they have to be the same. srs says in the log which keys of a manifest it does not know, and leaves them out: a plugin that needs srs to know one says from which version on, in `min_srs`.

## Settings

`config!` describes the settings along with their defaults. srs checks what the user has written against it, reports mistakes such as misspelled keys, and whenever it starts writes `srs.toml` in the order of the declarations, with what each setting is called and what it does, and the defaults of what the user has not set as comments, `# key = value`. Values that are set stay, even when they are the defaults; those that are not follow the defaults as they change.

A plugin that only knows some of its settings while it runs, such as `keyboard` with a key for each control that is there, describes those with `Ctx::describe_settings` (`srs_describe_settings`): they are written to `srs.toml` like the others, take the place of those it has described this way before, and are forgotten when it stops. What is checked and what the plugin gets as its settings stay as registered, so such a plugin registers `*` (or `urls.*` for the keys of `[<name>.urls]`) and fills in those defaults itself. srs then takes every key that is set there as one that the plugin uses, so the plugin sees to what they are itself: with `Ctx::unused_settings` (`srs_unused_settings`) it says which of them are nothing to it, and what becomes of each. Those that it wants kept aside are turned off in the file (`#~`, at its end), where they stay until the plugin describes a setting of that name, as `devices` does with a name that is not that of a device until someone declares that device. Those that it wants dropped are removed from the file: what can never be a setting of it, such as a key of a table under `[devices]`. What is turned off in the section of such a plugin does not come back by `*`, only by its name.

```rust
config! {
    #[name(en = "Card scanner", zh = "扫卡器", ja = "カードスキャナー")]
    #[doc(en = "Scans cards sent over the network.", zh = "扫描从网络发来的卡。", ja = "...")]
    struct Settings {
        #[name(en = "Port", zh = "端口", ja = "ポート")]
        #[doc(en = "Where it listens.", zh = "监听的端口。", ja = "...")]
        port: u16 = 8765,
        names: Vec<String> = ["a", "b"],
        // Without a default, to tell whether it is set
        token: Option<String>,
        #[secret] // A token or a password: the web pages do not show it
        key: Option<String>,
        #[advanced] // Comes with a warning not to change it without knowing why
        timeout_ms: u32 = 500,
        #[hidden] // Not added to srs.toml
        debug: bool = false,
        keyboard: Section<Keyboard>, // [my_plugin.keyboard], which says what it is in its own config!
    }
}
```

`name` and `doc` take any number of languages, each written the same way; srs writes the config in the language of `[srs] language`, or of Windows, falling back to English. Write for players: what they have, what they want, and what they get to see when they change it, rather than how the plugin works. `///` comments are only for those who read the code.

What a plugin says to users at run time, in the log or elsewhere, is written the same way with `text!`, which picks the text of the language of srs (`Srs::language`), else the English one, else the first:

```rust
let lang = srs.language().unwrap_or_default();
ctx.log(text!(&lang, en = "{name} is ready", zh = "{name} 已就绪", ja = "{name} の準備ができました"));
```

Each text is a format string. Lines for those who look for a fault, such as which plugin is connected to what, stay in English, so that they are found when searched for.

When the user changes a setting while the plugin runs, it starts again. Implement `update` to apply settings on the fly instead:

```rust
fn update(&mut self, _: Ctx, config: Settings) -> Result<Update> {
    if config.port != self.port {
        return Ok(Update::Restart);
    }
    self.brightness.store(config.brightness);
    Ok(Update::Applied)
}
```

Types of your own can be settings, too, if they implement `settings::Value`. Implement `settings::Config` by hand if there are too many settings for a struct, as [xbox-controller](../examples/xbox-controller/src/lib.rs) does.

### For users

| In `[<name>]` | |
|---|---|
| `enable = false` | Turns a plugin off, or all of a group such as `[emulate]` |
| `games = ["SDEZ"]` | Which games it is for, instead of what the plugin says |
| `use = "<plugin>"` | Another instance of a plugin, under a name of your choice and with settings of its own |

```toml
[network_card]
listen = "127.0.0.1:8765"

[for_friends]
use = "network_card"
listen = "0.0.0.0:8766"
```

If a plugin provides a service with its own name, that of another instance has the name of the instance. Of other services there is still only one, so the second instance stands by.

## Services that Come and Go

A plugin runs while everything in its `Uses` is there. If one of these services goes away or gets another provider, the plugin is stopped and starts again once it can.

For services you can do without, use `ctx.when` in `start`. What you register in there is undone when the service goes away, and the closure runs again when it is back; the rest of your plugin does not notice:

```rust
ctx.when(|_, nfc: Nfc| nfc.on_led_changed(show))?;                 // one service
ctx.when(|ctx, (mai2, io4): (Mai2, Io4)| watch(ctx, mai2, io4))?; // all of them
ctx.when_service("my.service", |ctx, svc| { /* ... */ Ok(()) })?;  // without a type
```

What the closure returns is kept for as long as the services are there, so the rest of the plugin can use it, too:

```rust
let nfc = ctx.when(|_, nfc: Nfc| Ok(nfc))?;
ctx.spawn("scan", move |stop| {
    // ...
    if let Some(nfc) = nfc.get() {
        nfc.set_card(Some(card));
    }
})?;
```

Use the `ctx` and the services the closure gets, not those from outside, or what you register stays and piles up. In C this is `srs_when`.

Of several plugins that provide the same service, the one with the highest precedence runs, and the others stand by in case it stops or fails.

## Changing Settings while the Game Runs

srs follows `srs.toml`. Plugins get their new settings, `enable` starts and stops them, and `use` adds and removes instances. Keep in mind:

- `[srs.*]`, the settings of srs itself, apply to game processes that start afterwards. Resident plugins that cannot apply new settings need a restart of srs.
- The game only gets to know its devices when it starts. New or changed ones in `[devices]` need a restart of the game; the log says so.
- The game does not notice when plugins that answer commands come and go, see [Advanced: Synchronous Command & Raw Device Layers](#advanced-synchronous-command--raw-device-layers).

A file that is put into `srs_plugins` while srs runs is taken like one that was there when it started: a plugin in it starts, and loaders are asked about anything else, such as an IO DLL of segatools. Plugin DLLs can also be replaced while srs runs, e.g. by building them straight into `srs_plugins`: srs loads copies of them, so the files are not in use, and once one has changed, the plugins from it stop and start again from a new copy, with as many instances. The old copy stays loaded, as threads of it may still run: start yours with `ctx.spawn`, see [Stopping](#stopping), and close what you have opened, such as devices, so that the new one can open it again. Resident plugins need a restart of srs for it. As the DLL runs from a copy, find your files by the folder of the game, not by the path of the DLL. A DLL that `update` has replaced is the exception: it starts with srs, see [Updates](#updates).

## Updates

A plugin that is a DLL of its own can say where its new versions are, and srs keeps it up to date the way it does `srs.exe`:

```rust
impl Plugin for MyPlugin {
    const NAME: &'static str = "example";
    const UPDATE_URL: &'static str = "https://github.com/me/example/releases/latest/download/example.json";
    // ...
}
```

In C, define `SRS_PLUGIN_UPDATE_URL` before including the header; with `export_fn!`, it is the third argument of `CInterface::of`.

A few seconds after srs starts, the built-in `update` plugin checks `srs.exe` and every such plugin, one after the other, all the same way:

1. It downloads the manifest, the same JSON as srs's own `update.json`:

   ```json
   {
     "version": "1.2.5",
     "url": "example.dll",
     "sha256": "<64 hex digits of the SHA-256 of the DLL>",
     "target": "x86_64-pc-windows-msvc",
     "commit": "<optional git commit>"
   }
   ```

   `url` is absolute or relative to the manifest. Every address is `https://`: the manifest's, the DLL's, and `mirror` in front of them. The SHA-256 comes the same way as the DLL it vouches for, so over plain HTTP anyone on the way could hand over a DLL of theirs, with its hash; a redirect from HTTPS to HTTP is refused, too. `target` may be left out; for a plugin it may name any `x86_64-pc-windows-*`, as it is the machine that counts, while `srs.exe` takes only `x86_64-pc-windows-msvc`.
2. It compares `version` with the version the plugin registers with (`Plugin::VERSION`, by default that of the crate; `SRS_PLUGIN_VERSION`), both `major.minor.patch` with an optional `v` in front. A higher one is an update. A pre-release of the same version (`1.2.5-dev.abc1234`) is one too, unless the DLL already is that file, by its SHA-256; that is how rolling pre-releases work.
3. It downloads the DLL and checks its SHA-256, that it is an x64 DLL that exports `srs_plugin_register` and is for the interface of this srs, and that it is that plugin: a separate `srs.exe --check-plugin <dll>` process loads it and lets it register, without starting it, and the name has to be the same and the version that of the manifest. No code of the download runs in the srs that runs the game. Keep `DllMain` and `srs_plugin_register` free of side effects.
4. It puts the new DLL in place of the one in the plugins folder. The download waits in the folder `.srs-update` inside the plugins folder until then; srs takes plugins only from files directly in the plugins folder, so a download left there by an srs that ended half-way is never taken for one. The plugin goes on running from its copy of the old one; the new one starts when srs starts again. `srs.exe` is replaced the same way, from `srs.exe.tmp` next to it.

Only plugins loaded from a DLL of their own can be updated, not those that a loader makes from other files. srs takes the plugin's name, its version and its update URL from what the DLL says of itself in its file; it knows nothing more about it.

A plugin DLL that srs does not load, as it is for another interface of srs, is updated the same way: its name, version and update URL are in what it says of itself in its file (`srs_plugin_interface`), which srs reads without running anything of it. So when the interface of srs changes, a plugin that has a version for the new one comes back by itself, at the start after srs has got it. Until there is such a version, the log says `Update: example 1.2.5 is not for this version of srs, and no later version of it is there yet`, and the page of `update` shows it as not used. A DLL made before plugins said this (before srs 0.4.2) has to be replaced by hand.

For users, in `[update]`: `enable = false` turns all of it off; `skip = ["example"]` leaves plugins as they are, by name, and `"srs"` stands for `srs.exe`; `mirror = "https://ghproxy.net/"` is put in front of every address that is downloaded from (manifests and files); `url` is the manifest of `srs.exe` only, and `[update.urls]` names the manifest of a plugin in place of what the plugin says, `example = "https://.../beta/srs-update.json"`, such as for its beta versions; srs lists every plugin that says where its updates are there, under its name and with that address, so the user sees which key to change (for the development builds of srs itself, `url = "https://github.com/nerimoe/srs/releases/download/pre-release/update.json"`). The log says `Update: example 1.2.5 is ready and will apply on the next launch`, or `Update: example: <why not>`.

Another plugin that provides `update` replaces all of this. It learns of the plugins from `srs_plugin::srs::Srs::updatable` (the state `srs.plugins.updatable` of `srs`: one plugin per line, name, version, update URL and DLL, separated by tabs, and then `unused` for one that srs does not load). Only what the plugin `srs` itself set there counts, as the DLLs named are the files that get replaced, and any plugin can set a state.

## Games

srs knows no game by itself. The plugin of a game says what the game looks like on disk, so a plugin in the plugins folder is all that a new game takes:

```rust
impl Plugin for MyGame {
    const NAME: &'static str = "game.mine";
    const PROVIDES: &'static [&'static str] = &["mine"];
    // The IDs that the game may have. The first one is what it is if its files do not tell.
    const GAMES: &'static [&'static str] = &["SDXX", "SDXY"];
    const GAME_FILES: &'static [GameFiles] = &[GameFiles {
        exe: "mine.exe",
        args: "-screen-fullscreen 0",
        platform: "ACA1",
        id: &[Place::Literal { file: "mine_Data/Managed/Assembly-CSharp.dll" }],
        version: &[Place::Xml {
            file: "mine_Data/StreamingAssets/A000/DataConfig.xml",
            keys: &["version/major", "version/minor", "version/release"],
        }],
    }];
    // ...
}
```

srs looks for the exe in the folder that it runs in, and in `bin` and `Package` there; other files are named from where the exe is. What it finds becomes `game_id`, `platform_id` and `game_version` of `srs` and `game` of `launch`, and decides which plugins run. This is data, not code, since the plugin of a game only runs once the game is known. Of several plugins that know an exe, external ones come first, the one loaded last before the others.

In C, `game_files` of the manifest takes the same as text, one thing per line, with the IDs from `games`:

```text
exe mine.exe
args -screen-fullscreen 0
platform ACA1
id literal - mine_Data/Managed/Assembly-CSharp.dll
version xml version/major,version/minor,version/release mine_Data/StreamingAssets/A000/DataConfig.xml
```

`id` and `version` are `<kind> <keys> <file>`, and the first that says something counts. The kinds: `conf`, a `.conf` or `.ini` file, with keys such as `project.gameid` for `gameid` in `[project]`; `xml`, with elements such as `version/major`; `literal`, for IDs only, the one of the IDs of the plugin that is a string in .NET code, without keys (`-`). A version is three numbers, from one key or from three.

## Stopping

Plugins can be stopped at any time, and `start` may run again afterwards.

- `Interface::state(name)` is the plugin's own handle on a state: the same handle however often it is asked for, connected lazily on the first `set()` (reading `value()` / `sources()` or calling `subscribe()` never creates a connection) and kept until `release()` or the plugin stops; dropping it changes nothing. `Interface::state_as(name, label)` opens a separate connection of its own, visible immediately with its label (a key, a pad button); dropping all clones closes it and withdraws its source. `release()` withdraws a connection's source while keeping the handle open so you can `set()` again later.
- Whatever you register through a `Ctx` or `when` scope (hooks, subscriptions, connections, claims, services) is automatically torn down when the plugin or scope stops. Dropping a `Subscription` returned by `State::subscribe` changes nothing; call `sub.cancel()` if you need to end it early (safe even from inside the callback itself).
- Start threads with `ctx.spawn("name", |stop| ...)` instead of `std::thread::spawn`. Use `stop.sleep(...)` to pause; it returns false once the thread has to return. Don't block without a timeout: make sockets non-blocking, and use `recv_timeout` for channels.
- Hardware that is missing or unplugged is no reason to fail. Keep running, look for it on a thread, and take back what it has set, e.g. the card. Claim a device only once you can answer for it, and `release` it when you cannot any more. `start` returns an error only for what the user has to change, such as a missing setting. See [serial-bridge](../examples/serial-bridge/src/lib.rs).
- `ctx.on_stop(|| ...)` is for everything else, such as turning off lights. It runs once nothing calls into the plugin any more; the last one added runs first. Services you use still work then, as plugins stop before those they depend on.
- A callback or thread that has not returned after 5 seconds is reported and given up on.
- Handles that are used too late do nothing, or return an error.

In C, use `srs_on_stop` to end threads (they can ask `srs_is_stopping`) and to free what your callbacks use.

## Advanced: Synchronous Command & Raw Device Layers

Only use `srs_plugin::command` (`Mux`, `Frame`, `Request`) or `srs_plugin::device` (`Devices`, `Device`, `RawDevice`) when your plugin needs to answer protocol transactions in real time (e.g., forwarding MIFARE auth or FeliCa commands to real reader hardware) or claim raw OS transports. If you only want to observe commands passively, subscribe to `mux.on_done` (an asynchronous `State`) instead.

All of these are plugins on an equal footing that only know each other's services, and any of them can be replaced:

```text
raw.nfc ──── frame.nfc ──── mux.nfc ─┬─ emulate.nfc ──── nfc ──── other plugins
 bytes        commands                └─ yours, if it answers commands
```

Names say what you get. A service without a prefix, such as `nfc`, `io4` or `led15093`, is the device as plugins use it: depend on that one to read cards, press buttons or get the lights. A service with a prefix is one layer of the way there, for those who take part in that layer: `raw.` is the place where the game reaches the device, `frame.` its protocol, `mux.` who answers. Names of plugins say how they do their work instead: `emulate.nfc` is the plugin that provides `nfc` by emulating a reader, and another plugin may provide `nfc` in another way.

`raw.<kind>` is provided by `devices`, and only while the cabinet has a device of that kind that srs handles: a game without a slider has no `raw.slider`, and when the user turns the card reader off in `[devices]`, to have the game talk to a real one, `raw.nfc` goes. Everything above then does not run, down to the plugins that use `nfc`, and the log says which service each of them waits for. Turning `mux.nfc` or `emulate.nfc` off is something else: the game still talks to srs then, and gets no answer unless another plugin gives it.

| What you want | Use | What it means |
|---|---|---|
| Put a card on the reader, press a button, subscribe to state updates | `srs_sega::{Nfc, Io4, ...}` | Asynchronous; works along with everybody else |
| Answer some of the commands, or change a reply | `command::Mux<Nfc>` | Synchronous; side by side with the built-in emulation, which gets what you don't want |
| Answer all commands alone | `command::Frame<Nfc>`, `claim` | Synchronous; `mux.nfc` and all that depends on it stop until you do |
| Speak to the game in bytes | `device::Devices`, `claim` | `frame.nfc` and all that depends on it stop |

If you also provide the service of what you replace, e.g. `mux.nfc` with `serve_mux` or `frame.nfc` with `Dispatcher` (see `srs_plugin::command`), the plugins that need it go on with yours.

**Answering commands.** `mux.on_command` handlers are asked one after the other on the multiplexer's worker thread, external plugins first:

- `Flow::Stop`: that is the answer, even if you have not written anything.
- `Flow::Continue` after `cmd.reply`, `cmd.answer` and the like: that is the answer unless somebody behind you has another one. For what others should know about, too.
- `Flow::Continue` otherwise: not yours.

Each command has its `opcode` as the protocol says, the `unit` for devices of more than one board, such as the LED boards of `led15093`, and the `addr` of the board on the line, also as the protocol says: the LED board of the card reader is at `Nfc::LED_BOARD` (0x08), so its 0x81 is not the reader's. Most devices have one board, at 0.

If commands belong together, call `cmd.hold()` with the first one. From then on you are asked before everybody else, until `cmd.release()`, or until somebody else does the same; for that board only, so holding the card reader does not hold its LED board. Unanswered commands are errors for the game, so never answer what you did not do.

**Synchronous handlers share one worker thread per device, and games give up after 2 seconds without an answer**, often for good:
- Keep `on_command` and `on_reply` fast (do slow I/O in background threads spawned with `ctx.spawn` and answer from memory). Any handler taking 50 ms or more is logged by plugin name.
- Commands wait while plugins start and stop. If a handler stalls past 1.5 seconds, the game gets the last answer marked with `cmd.keep()` (mark idle replies like "no card", never card-dependent answers), and the multiplexer detaches and quarantines the hung plugin (`Failed` once it returns, or `Stuck` if it never does) while spawning a fresh worker thread so other plugins keep running.
- Do not sleep or wait in a handler for something that has not happened yet, such as a card arriving: that blocks everybody else. With `fast_read` of `mux.nfc`, the mux polls the chain every 10 ms for up to a second so any plugin's card is picked up immediately.

`mux.on_reply` changes replies once they are complete (also synchronously), and `mux.on_done` delivers `CommandRecord`s asynchronously after each command finishes.

## C / C++ Plugins

Define `SRS_PLUGIN_NAME` and `SRS_PLUGIN_VERSION` (and `SRS_PLUGIN_UPDATE_URL`, if the plugin has one), include `include/srs_plugin.h`, and export `srs_plugin_register`, which registers the plugin with its [manifest](#the-manifest) and its `init`:

```c
#define SRS_PLUGIN_NAME "example"
#define SRS_PLUGIN_VERSION "1.0.0"
#include "srs_plugin.h"

static const char manifest[] =
    "uses = ['nfc']\n"
    "[about.port]\n"
    "default = 5\n"
    "en = ['Port', 'The COM port of the reader.']\n";

SRS_EXPORT HRESULT srs_plugin_register(srs_registrar *reg)
{
    return srs_register(reg, manifest, init, NULL);
}
```

Text in single quotes is as it is, so there is nothing to escape in C. The header puts the name and the version into what the DLL says of itself, in the file that defines them.

- `srs_state_*` subscriptions are asynchronous (callbacks run on your plugin's own thread, so slow work is safe); `srs_on_command` and `srs_on_reply` are synchronous on the mux worker thread and are disabled if they stall past 1.5 seconds.

- Registration: `srs_register`, with the manifest. Its `[category]` is what the plugin is for, in a word by language: lists of plugins show those of a category together (in Rust `Plugin::CATEGORY`, with those for SEGA's cabinets in `srs_sega::category`: `INPUT`, `CARDS`, `LIGHTS`, `NETWORK`, `CABINET`, `GAME`, `SRS`; srs knows the meaning of none)
- Services: `srs_open_service(ctx, "name")`, `srs_resolve_service(ctx, "name")`. A service is there while it is open, so one may be opened later than in `init`. One that is in `provides` with a name ending in `.*` (`provides = ['raw.*']`) stands for any service of that beginning, to open as the plugin learns that it has it, and `srs_close_service` takes it back
- Settings: described in the manifest, in `[about.<key>]`, and those that the plugin only knows of while it runs with `srs_describe_settings`, which takes such tables; read with `srs_setting_bool`, `srs_setting_int`, `srs_setting_string`; `srs_on_update`. Texts other than ASCII need `cl /utf-8`.
- Primitives & Connections: `srs_add_state` (with `SRS_MERGE_{HIGHEST,OR,MAX,LATEST,KEYED}`), `srs_get_state`, `srs_open_state`, `srs_state_set`, `srs_state_release`, `srs_state_close`, `srs_state_value`, `srs_state_sources`, `srs_state_subscribe` (takes an optional `srs_drop_fn` destructor called once when the subscription ends and returns `srs_subscription *`), `srs_state_unsubscribe`, `srs_subscription_feeds`, `srs_state_forward` / `srs_state_unforward` (`srs_forward *`), `srs_state_has_subscribers`, `srs_add_ref` (with its transform as a line, such as `bits 1 4 0:10`), `srs_set_descriptor`, `srs_add_hook` / `srs_add_exclusive_hook` (`srs_hook *`), `srs_hook_ref_of` / `srs_get_hook` (`srs_hook_ref *`), `srs_hook_attach` / `srs_hook_is_empty` / `srs_hook_count`, `srs_hook_run` / `srs_hook_run_from` / `srs_hook_detach_stuck`, `srs_has_member`
- Topology & Graph: `srs_graph` writes the services, the members, the connections or the listeners, as lines of fields that tabs separate; `srs_on_topology` (a callback whenever any of these has changed; nothing waits for a change)
- Services that come and go: `srs_when`
- Cleanup: `srs_on_stop`, `srs_is_stopping`
- Commands: `srs_on_command`, `srs_on_reply`, `srs_claim_commands`, `srs_reply`, `srs_answer`, `srs_set_status`, `srs_hold`, `srs_release`, `srs_keep`, `srs_require_per_read`, `srs_command_is_prebuild`
- Raw devices & mirrors: a device is a hook of its service `raw.<kind>` that only one plugin can have, and srs runs it with each message of the game (`SRS_DEVICE_*`, see `srs_add_device`). `srs_device`, `srs_claim_device` (turns the messages into the calls of a `srs_raw_device`), `srs_release_device`, `srs_device_mirror` (what srs answers by itself, as TOML: kind, key, patches and framing; up to 16 keyed slots per device); `srs_add_device` (how the game reaches it, as TOML) is for whoever says what the cabinet has, which is the built-in `devices`

## Built-in Services

All state- and notification-bearing members are `State`s (with an explicit `MergeMode`); custom extension chains are `Hook`s.

| Service | Key States & Hooks | Notification States |
|---|---|---|
| `io4` | `State`: `switch.<group>.<bit>`, `test`, `service`, `coin` (the coin switch), `active_low`, `adc.0..7`, `spinner.0..3`, `unique`, `refresh`; `Hook`: `frame` | `coin.add`, `io4.button.changed`, `io4.coin.inserted`, `io4.gpio.changed`, `io4.pwm.changed`, `io4.unique.changed` |
| `nfc` | `State`: `card`, `scan` (`Control::button` Normal), `model` (the reader of the cabinet, `1` to `3`, said by the plugin of the game); `Hook`: `emulate` | `nfc.polling.changed`, `nfc.card.detected`, `nfc.card.read`, `nfc.card.removed`, `nfc.led.changed`, `nfc.led.thinca`, `nfc.mode.normal` |
| `led15070` | — | `led15070.fet.updated`, `led15070.dc.updated`, `led15070.gs.updated` |
| `led15093` | `State`: `board` (what the board says it is, said by the plugin of the game: `<board>\t<chip>\t<chip in boot mode>\t<firmware version>\t<firmware checksum>`) | `led15093.updated` |
| `slider` | `State`: `touch`, `column.1..16.up`, `column.1..16.down` (`Control::pressure` Advanced) *(the slider of CHUNITHM)* | `slider.lights` |
| `vfd` | — | `vfd.state.changed`, `vfd.text.written`, `vfd.image.drawn` |
| `nusec` | — | `nusec.play_count.added` |
| `hwmon` | `State`: `cpu_temp` | — |
| `srs` | `State`: `config`, `plugins`, `version`, `commit`, `command`, `hooks`, `dlls`, `debug`, `language`, `game_id`, `platform_id` (those of `[srs.platform]`), `game_version` (such as `2.55.00`, which `auto` reads from the files of the game; not set if nobody knows it); `srs.games`, how to tell games by their files, as their plugins say, running or not (see [Games](#games); for each game a line `game <plugin>`, its `ids` and `service`, then what the plugin says); `registry` (`MergeMode::Keyed`), values that the game finds in the registry of Windows in place of what is really there (`Srs::set_registry`), which it reads from when it starts; `paths` (`MergeMode::Keyed`), where the game finds files and folders instead of where it looks (`Srs::set_paths`), which it goes by from when it starts; `names` (`MergeMode::Keyed`), where the names that the game looks up lead instead (`Srs::set_names`), and `network` (`MergeMode::Keyed`), the network that the game believes the PC to be in (`Srs::set_network`), both of which it learns when it starts; `addresses` (`MergeMode::Keyed`), where connections of the game to an address go instead (`Srs::set_addresses`), `pc` (`MergeMode::Keyed`), what else the PC is like to the game, and what the game may do to it (`Srs::set_pc`), and `functions` (`MergeMode::Keyed`), what functions of DLLs answer the game (`Srs::set_functions`), likewise; `ignored` (`MergeMode::Latest`), the sources that states do not hear, one `<state> <plugin> [<label>]` per line: what that plugin sets on that state (under that label only, if there is one) counts as little as if it had not set it, for the merged value, for subscribers and for `sources()`. The lines of all plugins count together, and at once; `[srs] ignore` has those of the player. A reference stands for the state it leads to, and `srs.exe --describe` marks such sources as `(ignored)`; `setup`, `1` if srs was started to set it up and not to play (`srs.exe --setup`), so that no game is to start; `dipsw.1`..`dipsw.8`, the DIP switches of the cabinet (`[1]` on, `[0]` off), which plugins that know the cabinet set and the plugin `system` gives to the game when it starts; `Hook`: `handshake`, run when a game connects, before it learns its devices and settings; `tables`, run when it then learns `registry`, `paths`, `names`, `addresses`, `network`, `pc` and `functions`, as all plugins together have them, to change what others say (lines of `<table> <line>`, `Srs::on_tables`). Use `srs_plugin::Srs` (`dipsw(n)`, `on_handshake`, `on_tables`, `updatable`) | `exit`, `srs.hook.ready`, `srs.settings.declared`, `srs.plugins.updatable` (the plugins that say where their updates are, see [Updates](#updates)) |
| `auto` | — *(replaceable via `provide("auto")`)* | — |
| `update` | — *(replaceable via `provide("update")`; checks `[update] url` and the plugins that say where their updates are in the background, and replaces `srs.exe` and their DLLs for the next launch, see [Updates](#updates))* | — |
| `patch` | `State`: `items`, the programs of the game with their patch files, one per line, `<program>\t<patch file>\t<state>\t<note>` (`none`, `ready`, `fetching`, `failed`); `folder`, where the patch files are. *(The patches that the user turns on in `[patch.set]`, of the files in `srs_patches` next to the folder of the plugins: `<file name of the program>-<TimeDateStamp in hex>.json` in lower case, a list of patches as spice2x has them, of which those of the type `memory` are taken, with `offset` being where in the module as it is loaded and not where in its file. A patch is as the file of the game has it unless the user sets it, and one whose places have other bytes is not offered. A program that is packed is looked at as what it unpacks to, which is what srs runs. With an address in `[patch] url`, srs asks it for `<url>/<file>` for each program once each time it runs, and again when the page says so; what comes takes the place of the file that is there, and no game waits for it. They reach the game through `patches` of `srs`)* | — |
| `http` | *(`[http] enable = false` turns it off, `listen = "127.0.0.1:48080"`, `allow_remote = false`, `names = []`)* `State`: `listen`; `Hook`: `request` (receives HTTP/1.1 request bytes, return `Flow::Stop` with full HTTP response bytes for what `http` does not answer itself). Read-only REST (`/api/graph`, `/api/states`) + single RFC 6455 WebSocket (`/api/ws`) with client-driven ref-counted subscriptions and socket-scoped control inputs. No CORS: browsers may only call or upgrade it from its own pages (`Origin` / `Sec-Fetch-Site` checked), and the `Host` must name this PC: `localhost`, an address (a loopback one unless `allow_remote`) or one of `names`, so that a page of another site cannot reach it by pointing a name of its own at this PC (DNS rebinding), with `allow_remote` neither | — |
| `relay` | *(off by default; `[relay] enable = true`, `Uses = Srs`)* Passes what the game sends to its servers through srs, and logs every connection and every HTTP request. It says nothing in `names`, but changes what comes of it (`Srs::on_tables`), so that it counts whichever plugin leads a name where. For each name that leads to a server, it listens at an address of this PC (127.83.82.x, at the ports of `[relay] ports`; names that lead to one server as they are first seen share an address, as amdaemon needs it) and passes on what arrives to the server that the name leads to at that time; names lead to 192.0.2.x, which `addresses` leads to where it listens, since amdaemon does not take an address of this PC for a server. HTTP requests get the name of the server as `Host`, and one connection each. `State`: `paths` (`MergeMode::Keyed`), the paths of questions over HTTP that plugins want to see, one per line; `Hook`: `exchange`, such a question and its answer before the game gets it, which handlers may change. It also has an address of the relay that a handler can give to the game in place of one more server. Use `srs_sega::Relay::on_exchange`; the bytes are described at `srs_sega::relay::Exchange`. The built-in plugin `allnet` puts the server of the game itself there, which the startup server names. So a name may lead to another server while the game runs, such as with another `default` in `[dns]`: what arrives from then on goes there, and the relay asks the new server again what led to one more server, for the one that goes with it. Change servers between two plays only; what the game got from the old server as it started stays until it starts again | — |
| `webui` | `State`: `pages` (`MergeMode::Keyed`), the pages of plugins, and `panels` (`MergeMode::Keyed`), the cabinets of games as they are drawn, each one `<id> <JSON>` per line, see [Pages](#pages). Serves the page around them at `/`, and `/ui/srs.css` and `/ui/srs.js` for them; with `srs.exe --setup` it opens the browser | — |
| `raw.<kind>` | Provided by `devices` for each kind of device of which the cabinet has one that srs handles, such as `raw.nfc`, and only while that is so. `State`: `devices`, those devices, one per line as in `declare` of `devices`, each with its number among those of its kind. Whoever speaks with devices of that kind in bytes uses it. |
| `devices` | `State`: `declare` (`MergeMode::Keyed`), which devices the cabinet has and how the game reaches them, one per line (`device::Devices::declare`); of several plugins, the one loaded last counts for a key. io4, nfc, vfd, nusec and hwmon are declared by `devices` itself. The game learns them when it starts. Settings: `<id> = false` in `[devices]` only, for a real device; what else is set there goes once a game starts, as plugins may declare devices until then: a name that is not that of a device is turned off in the file until someone declares that device, and what is no name, such as a key of a table, is removed (`Ctx::unused_settings`). A device that nobody has declared is no device: a plugin that wants one of its own, such as a COM port that the game opens, declares it, and takes it by its name with `device::Devices::when_device` | — |
| `raw.<kind>` | *(provided by `devices`, while the cabinet has a device of that kind that srs handles)* `Hook`: one for each device, under its name and for one plugin alone (`nfc` of `raw.nfc`, `led_1p` and `led_2p` of `raw.led15070`): whoever attaches has the device, and srs runs the hook with each message of the game (`device::Device::of`, `claim`). `State`: `devices` (`MergeMode::Latest`), those devices, one per line as in `declare` | — |
| `mai2` / `mu3` / `chusan` / `chuni` | *(provided by `game.*` plugins; declarative `Control` refs onto `io4` and `slider`)* `State`: player buttons, `test`, `service`, `mu3` `lever` (`IntConvert` `Axis`), `chusan` `slider.<n>.up`/`.down` (the upper and the lower cell of column 1 to 16 of the slider), `coin` (ref onto `io4.coin`), plus the undescribed internal ref `chusan.touch` | `coin` |
| `launch` | `State`: `game`, the game with its arguments when `[launch]` names none; `game_devices`, the IDs of the devices that the game opens itself, one per line, for a game that leaves all else to amdaemon: its process gets these of srs and nothing more (no table of plugins, nothing of the platform), and none at all if the list is empty; not set, the game gets all of srs, as amdaemon does; `game_args`, more to start the game with, after what `game` says; `Hook`: `daemon`, run before the processes start, for a plugin that sets what to start first. `State`: `game_dlls`, `daemon_dlls`, more DLLs to load into the game or amdaemon, one path per line, merged with those of `[launch]`; only those of the kind of the process are loaded *(settings in `[launch]`; disable it to start the game some other way. A program that is packed with CrackProof runs as what it unpacks to: `launch` unpacks its file with the unpacker of Senbei (`third_party/senbei`) when it starts it and puts the result into the new process before that runs, moved to where the process has the program, so that the loader of the packer never runs and the file stays as it is. Nothing is written to disk)* | `launch.process.started`, `launch.process.exited`, `programs` |
| `amdaemon` | `State`: `path`, where amdaemon is (set by `auto`); `files`, the JSON files of the game for it, one per line, in the order that the game has them read in (set by the plugin of the game; they are next to amdaemon); `change` (`MergeMode::Keyed`), changes to what they say, one per line, `key = <JSON>`, the plugin loaded last counting for a key. srs makes one file of the files that are for this cabinet and of the changes, tables key by key, each later one over the earlier ones, a list as a whole, and starts amdaemon with that file alone. A file is for the cabinet by its `condition`: `dipsw` by the DIP switches, `region` (`JPN`, `EXP`, `CHN`) by the state `region` of `keychip`. One with anything else in it, which srs cannot tell, is not used, and the log says so. A file that is not in `files`, such as a `config_hook.json`, is not read: what it would say goes into `change`. amdaemon reads several files nearly so, and differs in what no file of a known game does. Of a section that a file turns off (`enable: false`) it takes nothing else from that file, so a later file that only turns it on leaves it without what it needs, with which amdaemon does not start; to srs the rest of that file counts. A section in which a file does not say `enable` is on to it, also after a file that has turned it off; to srs it stays as it was. And the lists of `input`, `output`, `jvs` and `credit.coin_selector_AS6DB` it puts together in ways of their own. What no file has of a section, the plugin that turns it on has to say. Setting: `delivery`, `server` or `client`, which is DIP switch 1. It gives `launch` the command line and `devices` the card reader | — |
| `mux.<device>` | `Hook`: `command`, `reply`; `State`: `snapshot` (`MergeMode::Latest`), `mirror.per_read` (`MergeMode::Keyed`), `refresh` (`MergeMode::Latest`). Use `command::Mux` or `srs_on_command` | `commands`, `commands.dropped` |
| *(commands)* | Some commands are asked by the frame parser, not by the game: `io4` `0x100` for each report (`Io4::POLL`), `slider` `0x01` for each report while the scan runs (`Slider::REPORT`) | — |
| `frame.<device>` | `Hook`: `commands`, for one plugin alone; `State`: `snapshot` (`MergeMode::Latest`; `[1]` while the game side may use answers made ahead, `[0]` while it may not, which the mux says before it hands back an answer that is not to be used again), `snapshot.refresh` (`MergeMode::Latest`; set to have the answers made again, which says nothing about whether they may be used), `answer.<name>` (`MergeMode::Highest`). Use `command::Frame` or `srs_claim_commands` | — |

## Pages

The built-in `webui` shows pages in a browser, each in a tab, and any plugin can have one. The dashboard (`page.dashboard`), the plugins with their settings (`page.settings`) and "About" (`page.about`) are plugins that do so like any other, and `update` has its own page for what it updates: turn one off with `enable = false` in its section, or put your own next to them.

A page is an HTML document of its own that the plugin serves, so it may be made with anything. `webui` shows it in a frame, and it goes when its tab is left: whatever it had pressed is let go of then.

```rust
use srs_plugin::web::{Http, Page, Place, WebUi};

type Uses = (Http, WebUi);

fn start(_: Ctx, _: Settings, (http, webui): (Http, WebUi)) -> Result<Self> {
    let page = Page::new("lamps").text("en", "Lamps").text("zh", "灯光").order(200);
    // Keep what it returns: the page goes with it.
    Ok(Self { _page: webui.page(&http, &page, include_str!("lamps.html"))? })
}
```

- `.place(Place::Settings)` makes it the settings of the plugin instead of a tab: the page of settings shows it in place of the form that srs makes, below the switch that turns the plugin on and off, and as high as what it shows. Such a page saves what is set in it itself, with `POST /api/settings`. While the plugin does not run its page is not there, so the form is. `keyboard` has such a page: a key is picked for a control by pressing it, on the drawing of the cabinet or in the list below it.
- `.icon("M3 13h8V3H3v10z...")` is the picture next to its name on the side: the `d` of one SVG path in a box of 24 by 24, as the Material icons are. Without the SDK it is `"icon"` in the JSON. A page without one gets a picture that all such pages share.
- `http.on_request(|request| ...)` answers anything else, also below `/api/`, such as what the page asks for. `request.is_local()` says whether it comes from this PC. What `http` answers itself (`/api/graph`, `/api/states`, `/api/ws`) does not get there.
- Without the SDK: attach to the hook `request` of `http`, and set the state `pages` of `webui` to `<id> <JSON>` on one line: `lamps {"path":"/pages/lamps/","order":200,"place":"tab","texts":{"en":"Lamps"}}`.

`/ui/srs.css` has the looks of the other pages, light and dark. A page has a `<main>` with what it shows in boxes of the class `panel`; its name is above it already, so it needs no heading of its own. `button.primary`, `button.plain`, `.badge` (with `ok`, `warn` or `bad`), `.muted` and `.mono` are there, and a checkbox is a switch. `/ui/srs.js` has what most pages need; it only uses the API below:

```html
<link rel="stylesheet" href="/ui/srs.css">
<script type="module">
import { bus, onLang, say, words } from "/ui/srs.js";
bus.watch("slider.slider.lights", ({ value, sources }) => { /* now, and whenever it changes */ });
bus.press("chusan.ir1", 1);
bus.release("chusan.ir1");
</script>
```

**Drawings.** No page knows a cabinet: the plugin of a game says what it looks like, in the state `panels` of the service `webui`, as `<id> <JSON>` on one line. Set it in `ctx.when_service("webui", ...)`. The dashboard and the keys of `keyboard` show it.

| Key | Meaning |
|---|---|
| `texts` | What the game is called, by language |
| `size` | `[width, height]` of the drawing, in units of its own |
| `shapes` | Its parts, those behind first |

Each shape is a `rect` (`[x, y, width, height]`, with `round` corners), a `circle` (`[x, y, radius]`) or a `path` (as in SVG), and may have:

| Key | Meaning |
|---|---|
| `control` | The control that it presses, such as `chusan.slider.1.up`. An axis moves along the width of a `rect` |
| `shows` | What else presses it: `[{ "id": "slider.touch", "at": 30 }]`, `at` being the byte of a state that has several inputs |
| `light` | Its color: `{ "state": "led15093.led15093.updated", "at": 1, "order": "rgb", "when": [0, 1] }`, the bytes from `at` on in the order of `order`; with `when`, only of values whose byte `0` is `1`, for boards that share a state |
| `label`, `middle` | A short text, and where, if not in the middle |

Other buttons of the game are listed below the drawing by themselves.

## HTTP & WebSocket API (`http`)

The built-in `http` plugin exposes a read-only local JSON REST API and an RFC 6455 WebSocket channel on top of `Ctx::graph()` and `State`:

| Endpoint | Response / Behavior |
|---|---|
| `GET /api/graph` | `{ seq, services, members, connections, listeners }`. `listeners` are the plugins that hear a member, each `{ plugin_id, plugin_name, service, member }`: the subscribers of a state, or the handlers of a hook. `seq` is the sequence number that `on_topology` last gave, 0 before the first change. Each member includes `ref_target`, `transform`, and decoded `control` (`kind`, `level`, `group`, `group_texts`, `order`, `texts`). Each connection includes `id`, `plugin_id`, `plugin_name`, `via_service`, `via_member`, `label`, allowing clients to resolve every connection that reaches a control or root member through any `ref_target` chain. |
| `GET /api/states` (`?service=...`) | `{ states: [...] }` with each `State` member's merged `value` (`{ hex, bytes, text?, control_value? }` or `null`) and active `sources` (`plugin_id`, `plugin_name`, `conn`, `label`, `rev`, `changed_rev`, `data`). |
| `GET /api/states/<service>/<member>` | Single `State` object with `value` and `sources`. |
| `GET /api/ws` | RFC 6455 WebSocket upgrade — the sole live event stream and control input channel. Subscriptions are driven on demand by connected clients and reference-counted per member (`0` clients = `0` bus subscriptions). |

**Security & Lifecycle:** Browser cross-origin access is disabled (no CORS headers). Both REST requests and WebSocket handshakes must pass `Origin`, `Sec-Fetch-Site` (`same-origin` or `none`), and `Host` (`localhost`, an address, which must be a loopback one unless `[http] allow_remote = true`, or one of `[http] names`, such as `cabinet.lan`); non-browser clients without `Origin` are accepted. Connections are served on threads of their own; once `http` stops, none calls into it any more (it waits for the calls under way, and shuts the sockets down). A WebSocket frame that stalls half-way for a ping interval closes the socket (1002): what was read of it is gone, so the next bytes could not be told from a frame of their own. Every control input opened by a WebSocket is released immediately when the socket closes (close frame, TCP reset, read error, or ping timeout). Other plugins can answer everything else by attaching to `http.hook("request")`, see [Pages](#pages); `http` adds a header `x-srs-peer`, `local` or `remote`, whatever the client has sent.

**Settings (`/api/settings`, from `page.settings`):** only for the PC that srs runs on, also with `allow_remote` (`403` for others): whoever can change the settings can have srs start any program.

- `GET`: `{ config, plugins: [{ name, file, version, external, state, why, enabled, settings: [{ key, kind, default, value, is_set, min, max, level, secret, custom, texts }] }] }`. `state` is `running`, `waiting`, `failed`, `stuck`, `displaced` or `off`. A `key` that ends with `*` stands for any that the user names. Of a `secret` setting only `is_set` is told.
- `POST {"set": {"dns.default": "my.server", "http.listen": null}}` writes these to `srs.toml`, `null` for the default; all of them, or none if one is wrong: `{"ok": true}` or `{"error": "...", "key": "dns.default"}`. Comments and everything else in the file stay. srs then takes them as if the user had edited the file.

**WebSocket Messages (Client → Server JSON text frames):**

- Subscribe (`ids` and/or `prefixes`; high-rate internal logs such as `mux.*.commands` are skipped by `prefixes` and only subscribed when explicitly named in `ids`; `replay: true` first delivers the current `value` + `sources` of the members that this message names, also of those subscribed to before):
  ```json
  {"op":"subscribe","ids":["chusan.ir1"],"prefixes":["mai2."],"replay":true,"req":1}
  ```
- Unsubscribe:
  ```json
  {"op":"unsubscribe","ids":["chusan.ir1"],"prefixes":["mai2."],"req":2}
  ```
- Set a described `Control` (`Button`, `Pressure`, `Axis`, `Analog`; non-control states and hooks return an `error`; accepts `value`, `pressed`, or `hex`; `label` defaults to the socket's `"ws:<n>"`):
  ```json
  {"op":"set","id":"chusan.ir1","value":1,"label":"my-pad","req":7}
  {"op":"set","id":"example.trigger","label":"my-pad","req":8}
  ```
- Release a held control connection:
  ```json
  {"op":"release","id":"chusan.ir1","label":"my-pad","req":9}
  ```

**WebSocket Messages (Server → Client JSON text frames):**

- Greeting on connect:
  ```json
  {"type":"hello","label":"ws:1","seq":14}
  ```
- Live or replayed state update:
  ```json
  {"type":"state","id":"chusan.ir1","service":"chusan","member":"ir1","source":{"plugin_id":4,"plugin_name":"http","label":"my-pad"},"data":{"hex":"01","bytes":[1],"control_value":1},"value":{"hex":"01","bytes":[1],"control_value":1},"changed":true}
  ```
- Topology change notification (clients re-fetch `GET /api/graph` when needed):
  ```json
  {"type":"topology","seq":15}
  ```
- Command acknowledgement (`rev` included for `set`, `released` included for `release`) and errors (`req` included when present):
  ```json
  {"type":"result","req":7,"ok":true,"rev":1}
  {"type":"error","req":7,"error":"member 'io4.secret' is not a described control"}
  ```

## Payloads

Everything is little endian and without padding unless noted. The `srs-sega` crate has types for most of these.

**Card** (`State("card")` and `Hook("emulate")` of `nfc`):

| Kind | Bytes |
|---|---|
| MIFARE | `0x10`, UID length `u8` (0 to 7, 0 for the default UID), UID, sector 0 (64 bytes, blocks 0 to 3). An Aime access code is 10 BCD bytes at offset 38 of sector 0. |
| FeliCa | `0x20`, IDm (8 bytes), optionally PMm (8 bytes) |

**States**

| Name | Payload |
|---|---|
| `io4` `switch.<group>.<bit>`, `test`, `service`, and all buttons of `mai2` / `mu3` / `chusan` / `chuni` | `u8`: 1 = pressed |
| `slider` `column.<n>.up`/`.down`, `chusan` `slider.<n>.up`/`.down` | `u8`: how hard the upper or the lower cell of column `n` (1 to 16, from the left as the player sees it) is pressed. A column has no state of its own: who presses a whole column sets both |
| `io4` `active_low` | `[u16; 2]`: one bit per switch of each group, that of the plugin loaded last |
| `io4` `adc.<n>`, `spinner.<n>` | `u16` |
| `io4` `unique` | Up to 29 raw bytes of the report |
| `mu3` `lever` | `i16`: left to right |
| `slider` `touch`, `chusan` `touch` | `[u8; 32]`: how hard each cell is pressed, 0 for not at all (keys press with 128). 16 columns of 2 cells from the right, the upper cell first. What all plugins set is merged, the highest value counts |
| `srs` `registry` | Text, one value per line: `<root>\<key>\<name> <kind> <data>`. The root is `HKLM` or `HKCU`; in the path, `%20` is a space and `%25` a `%`. Kinds: `dword <number>`, `sz <text up to the end of the line>`, `binary <hex>`, `void` (a text that is listed but cannot be read). A key that has any such value is all made up: what no plugin says of it is not there. `<root>\<key>\* tree` is no value: the key and all below it are the game's own, which can make any key there and set any value, and reads back what it has set until it ends (`RegValue::Tree`), for keys that a program makes for itself and that Windows would only let an administrator make; `amdaemon` has one for the payment service. A key that the game is refused is in the log (`Registry: the game cannot make ...`). Of several plugins, the one loaded last counts for a value. The built-in plugins `keychip` and `system_info` write theirs here |
| `srs` `paths` | Text, one per line: `<from> <to>`. Every path that starts with `from` is at `to` instead, whatever the case and the kind of slash, as long as `from` ends where a part of the path does (or is a drive, such as `E:`). In `from`, `%20` is a space and `%25` a `%`; `to` is the rest of the line, an absolute path, with a `\` at its end if it is a folder. Of several that fit, the longest `from` counts. Of several plugins, the one loaded last counts for a `from`. The built-in plugin `vfs` writes the drives of a cabinet here |
| `srs` `names` | Text, one per line: `<name> <where>`, a host name or an address. The name alone does not exist for the game; `*` in place of where is what Windows says. A name that starts with `*` is every name that ends with the rest; the name itself counts before an ending, and a longer ending before a shorter one. A name that no line is about is left to Windows. Of several plugins, the one loaded last counts for a name. The game learns them when it starts. The built-in plugin `dns` writes SEGA's names from `[dns]` |
| `srs` `addresses` | Text, one per line: `<from> <to>`, two IPv4 addresses. A connection of the game to `from` goes to `to` instead, at the same port, and the game still believes to be connected to `from`. Of several plugins, the one loaded last counts for a `from`. The game learns them when it starts. |
| `srs` `network` | Text, one per line: `local`, `router` and `subnet` with an address each, `mac` with `01:02:03:04:05:06`, and, if what the game sends to everyone is to go elsewhere, `broadcast` with an address (`srs_plugin::srs::Network`). The game learns it once, as it starts; without any, it sees the network of the PC. The built-in plugin `netenv` writes it from `[netenv]` |
| `srs` `pc` | Text, one per line, each as it is on this PC if no line says otherwise: `name <name of the computer>`; `timezone <minutes east of UTC>`; `day <start> <length>`, so that each day, from that minute on in UTC, seems to have only that many of its 1440 minutes; `set_clock no`, so that the game cannot set the clock, and `restart no`, so that it cannot restart Windows, though it believes so; `hidden <text>...`, so that drives whose device has one of these in its name are not there (`srs_plugin::srs::Pc`). Of several plugins, the one loaded last counts for each. The game learns them when it starts. The built-in plugins `pcbid`, `clock`, `dvd` and `windows` write theirs here |
| `srs` `display` | Text, one per line: `windowed yes` or `no`, `framed yes` or `no` (a window with a title bar and a border), `monitor <number>` (0 for the primary one), `dpi_aware yes` or `no`, `size <width> <height>` (`srs_plugin::srs::Display`, `Srs::set_display`, `Srs::display`). How games are to show. No game is told this as it is: the plugin of each game reads it and has its game show so in the way that game takes, such as arguments to start it with (`game_args` of `launch`) for a game made with Unity, or `d3d9` below. Without any line, a game shows as it does by itself. Of several plugins, the one loaded last counts for each. The built-in plugin `display` writes it from `[display]` |
| `srs` `d3d9` | Text, one per line, as `display` without `size`: what the hook in the game does to the windows of a game with Direct3D 9 (`Srs::set_d3d9_window`). The plugin of such a game writes it from `display`. Without any line, the windows are left alone. The game learns it as it starts |
| `srs` `watched` | Text, one per line: an absolute path as it is on this PC, with `%20` for a space and `%25` for a `%`. Whenever a process of the game writes to that file, or to one in that folder, plugins hear of it (`srs.file.written`, `Srs::set_watched`, `Srs::on_file_written`). What all plugins say counts together. The game learns them as it starts |
| `srs` `functions` | Text, one per line: `<DLL>!<function> <kind> <value>`, what the function answers a game that asks for it with `GetProcAddress`; with `@<ordinal>` after its name, it is found by that as well. It is called as a function of C. Kinds: `number <n>`; `path <path>`, where the game finds that path (`paths`), as a wide string: the function stays as it is if the path leads nowhere else, and none at all is an empty string; `fill <text>`, which is 0, with the text where the second argument points if the third says that there is room. A DLL whose name starts with `$` need not be there: the game can load it, and it has these functions alone (all such DLLs share them). 32 functions at most. Of several plugins, the one loaded last counts for a function. The game learns them when it starts. The built-in plugins `amvideo` and `vfs` write theirs here |
| `srs` `patches` | Text, one place per line: `<module>+<at> <patch> <bytes> <before>[,<before>...]` (`srs_plugin::srs::Patch`, `Srs::set_patches`). The file name of an EXE or DLL of the game with `%20` for a space, where in it as it is loaded (hex, from its start, not where in its file), the patch that the place belongs to (a name without spaces), the bytes to put there and what may be there before, in hex. The hook writes them in memory when a process of the game starts, before the game runs, in the modules that the process has then; the files of the game are not changed. A place is written only if it has one of `<before>`, and left as it is if it has `<bytes>` already. If a place has anything else, the patch is of another build: none of its places is written, and the log says which. Of several plugins, the one loaded last counts for a place |
| `hwmon` `cpu_temp` | `u32`, as the driver would return it |

**Hooks**

| Name | In | Out |
|---|---|---|
| `io4` `frame` | The 64-byte IN report (`Io4Frame`) | The same, changed |
| `raw.<kind>` `<device>` | A message of the game to the device: a byte that says what it is (`DEVICE_OPEN`, `DEVICE_WRITE`, `DEVICE_READ`, …), then what goes with it, see `srs_add_device` | The answer for the game: an `HRESULT`, then the bytes of a read or an IOCTL |

Defining a hook (`Export::hook` / `Export::exclusive_hook`, or `srs_add_hook`) returns an owning `Hook` / `srs_hook *` that runs the chain and derefs (or converts via `srs_hook_ref_of`) to `HookRef` / `srs_hook_ref *`. Consumers only get `HookRef` / `srs_hook_ref *` (attach and inspect only), so handlers can trust what they are given, such as the address of a command.

**Mirrored answers, full-mux prebuild, and per-read opt-out (`mux.<dev>.mirror.per_read`, `refresh`, `Request::is_prebuild`).** The hook answers hot read queries (`io4` HID polls, `hwmon` CPU temp IOCTL, `nfc` idle `card_detect` with SG sequence patching, `slider` scan-mode streaming) and fire-and-forget writes (`nfc` LEDs, `slider` `set_led`, `led15070`, `led15093`) directly from keyed SeqLock shared-memory mirror slots backed by ordinary `State`s (`frame.<dev>::answer.<name>`), logging mirrored hits asynchronously back to `mux.<dev>.commands` (`CommandRecord.mirrored = true`, `[mirror]`) and `SRS_LOG_COMMANDS` via a lock-free SHM event ring (overflows recorded in `mux.<dev>.commands.dropped`). Answers are built ahead of time through the complete `mux` pipeline (`on_command`, holders, `on_reply`, `emulate`, and `io4.frame`) whenever inputs, `command`/`reply` hook revisions, holders, or `mux.<dev>.refresh` change. Consequently, attaching additional `command`/`reply`/`frame` handlers, `hold()`, `commands` subscribers, or `SRS_LOG_COMMANDS=1` no longer disables the fast path. Handlers that consume external events when live must stay read-only when `cmd.is_prebuild()` returns `true` (`nfc::card_detect` only prebuilds the idle no-card answer), and any handler that genuinely requires every game read to bypass the mirror must opt out explicitly via `Handlers::require_per_read(ctx, reason)` — which disables mirroring for that device only and publishes `<plugin> <reason>` on `mux.<dev>.mirror.per_read`. Devices skipped structurally: `nusec` (stateful billing NVRAM/log with >256 B transfers), `vfd` (unframed variable-length text stream + large bitmaps), and `net` (unbounded hostname DNS keys). For time-varying effects such as autofire, prefer setting `io4` or game `State`s from your plugin's own timer thread (`ctx.spawn` + `stop.every(...)`) rather than hooking `frame` + polling `refresh`.

**Forwards and pending answers.** Which states an answer is made from is declared, never guessed: a handler says `Handlers::refresh_on(&state)` for a state its answers read (srs forwards every change of it to `mux.<dev>.refresh`, which the mux forwards to the frame parser while mirroring is on), `Handlers::refresh_after(&subscription)` for a subscription whose callback works something out and then calls `refresh()` (such as counting coins), and the frame parser's `Dispatcher::on_snapshot(answers, f)` feeds the answer states it rebuilds. When a state changes, srs follows these forwards and feeding subscriptions and marks every mirrored answer they lead to as *pending*, before `set` returns; the mark lasts until each feeding callback has run with that change (or its delivery is dropped). A game read that hits a pending answer waits for the new one, at most `MIRROR_PENDING_WAIT` (100 µs), and then takes whatever is there — so a read never gets the answer from before a change that is already on its way, and a stopped or hung srs costs a read at most that long. With nothing pending, a read costs about 1 µs and allocates nothing.

**Legacy IO DLL polling rate (`[legacy].poll_rate_hz`).** Because segatools IO DLLs (`mai2io`, `mu3io`, `chuniio`) expose only poll functions, `legacy` polls them at `[legacy].poll_rate_hz` (default `1000` Hz = 1 ms, range `60..=4000`, live-updatable): higher rates reduce sampling latency at the expense of extra CPU and `dllhost` IPC traffic, while lower rates save CPU while adding up to one interval of delay. Built-in `keyboard` uses an event-driven `WH_KEYBOARD_LL` / `WH_MOUSE_LL` message loop with zero idle CPU and falls back to 1 ms polling if hook installation fails, UIPI blocks a higher-integrity foreground window, or periodic `GetAsyncKeyState` cross-checking detects missed events.

**Notification & Edge-Triggered States** *(formerly Events; subscribe with `State::subscribe`)*

| Name | Payload |
|---|---|
| `nfc.polling.changed` | `u8`: 1 = started |
| `nfc.card.detected`, `nfc.card.read` | Source plugin ID `u32`, revision `u64`, card |
| `nfc.card.removed`, `nfc.mode.normal` | None |
| `nfc.led.changed` | R, G, B |
| `nfc.led.thinca` | Request data of command `0x82` |
| `io4` `coin`, `<game>` `coin` | The coin switch of chute 0, a button (`MergeMode::Or`): one byte, nonzero while it is closed. A coin is counted when it closes, and once however many sources hold it closed: a key that the keyboard and an IO DLL both read is one coin for each press |
| `io4` `coin.add` | Coins that have been counted already, such as those of a real board: chute `u8` (0 or 1) and count `u16` (`Io4::insert_coin`) |
| `io4.button.changed` | `[u16; 2]`: bits as the game sees them, so active-low ones are inverted |
| `io4.coin.inserted` | chute `u8`, added `u16`, total `u16` |
| `io4.gpio.changed`, `io4.pwm.changed`, `io4.unique.changed` | Report data after the opcode, up to 62 bytes |
| `led15070.fet.updated` | Board `u8`, 3 values |
| `led15070.dc.updated` | Board `u8`, R, G, B for each of 32 LEDs |
| `led15070.gs.updated` | Board `u8`, R, G, B, fade speed (0 = at once) for each of 32 LEDs |
| `led15093.updated` | Board `u8`, R, G, B for each LED the game has sent, up to 66 |
| `slider.lights` | B, R, G for each LED of the slider from the right, as the game sends them (96 bytes, of which 31 LEDs are used) |
| `vfd.state.changed` | 24-byte state, see `VfdState` in [devices.rs](../crates/srs-sega/src/devices.rs) |
| `vfd.text.written` | The same state, then the text in the encoding the state names |
| `vfd.image.drawn` | x `u16`, first line `u8`, width `u16`, last line `u8`, pixels. **Big endian** |
| `nusec.play_count.added` | added `u32`, total `u32` |
| `srs` `exit` | Exit code `u32` |
| `srs.hook.ready` | Nothing |
| `srs.file.written` | The path of a file of `watched` that a process of the game has written to, as the game opened it once `paths` has been applied. Writes that follow each other closely may come as one |
| `srs.settings.declared` | A list of `[key, default, comment]` for settings and `[table, comment]` for sections, with comments in the language of the config |
| `srs.settings.unused` | The keys of the config that nothing uses, one per line: no plugin that srs has, running or not, has said anything about them. Set before `srs.settings.declared`. `auto` turns them off in `srs.toml` (`#~ key = value` at the end), and brings them back once something uses them |
| `srs.settings.dropped` | The keys of the config that are to be removed from it, one per line: the plugin whose section they are in says that they can be nothing to it (`Ctx::unused_settings`). Set before `srs.settings.declared`. `auto` removes them from the file |
| `launch.process.started` / `launch.process.exited` | `daemon`, `game` or `single`, a tab, then the ID of the process, a tab and its command line / the exit code in decimal |
| `launch` `programs` | What `launch` starts, said before it starts it, and also when srs is only being set up: a line each, `daemon`, `game` or `single`, a tab and the command line. Whoever has to do with the programs that run, as `patch` does, goes by this |
| `commands` of `mux.<device>` | Opcode, unit, address, status (`u32` each), flags `u8` (bit 0 = `answered`, bit 1 = `mirrored`), request length `u16`, request, reply. See `command::CommandRecord` |

**Values of settings**, as `srs.settings.declared` has them in a list of `[key, value, comment]`: `0x01` + `u8` for booleans, `0x02` + `i64` for numbers, `0x03` + UTF-8 for texts, and `0x04` + (`u32` length, value) per item for lists.
