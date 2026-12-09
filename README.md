# srs

Runs arcade games on a normal Windows PC (x64): emulates the cabinet's system and hardware, in pure Rust.

- **One `srs.exe` for all games.** `srs.toml` says which game it is and what the cabinet has.
- **Everything is a plugin.** The emulated devices only decode commands; plugins decide what happens. The first one, `builtin`, comes with srs. Others can feed it input, listen to it, take over single commands or whole devices, and offer interfaces of their own. See [docs/plugins.md](docs/plugins.md).
- **Legacy DLLs**: `aimeio.dll` / `mai2io.dll` work as plugins, too.
- **Not ported yet**: the Unity hook and touch (so maimai DX itself is not covered, only amdaemon), e-payment (Thinca), EWF, hwreset, `dns.replaceHost` and custom ports, and saving the keychip / LED EEPROM state to disk.

## Use

Copy [config/mai2.example.toml](config/mai2.example.toml) next to amdaemon.exe as `srs.toml`, then run `srs.exe` (uses `[launch]` in `srs.toml`), or pass a target directly:

```powershell
srs.exe
srs.exe amdaemon.exe -f -c config_common.json config_server.json config_client.json
```

Plugins and the bus run once inside `srs.exe`, shared by all game processes it starts. Put plugins into a `plugins` folder next to `srs.exe`. See [examples](examples) for some, such as playing with an Xbox controller.

The platform hooks and device parsers run inside each game process as a DLL and talk to `srs.exe` over IPC. That DLL is embedded in `srs.exe`, which extracts it into `%LOCALAPPDATA%\srs`.

Set `SRS_LOG_STDERR=1` to log to the console, and `SRS_LOG_COMMANDS=1` to also log every command the game sends to a device.

## Build

```powershell
cargo build --release      # target/release/srs.exe
cargo test --workspace
```

```text
crates/
├── srs/          # srs.exe: hosts the bus and plugins, starts the game, injects the hook DLL
├── hook/         # The hook DLL inside srs.exe (platform hooks and device parsers)
├── winhook/      # Generic Win32 hooking, virtual COM ports, TOML parser
├── platform/     # The cabinet's system: registry, file system, network, clock, ...
├── bus/          # Connects devices and plugins across processes (IPC)
├── devices/      # The cabinet's hardware: decodes commands, encodes replies
├── plugins/      # Plugin loader, and the plugins that come with srs: `builtin`, `legacy`
└── srs-plugin/   # For writing plugins in Rust
examples/              # Example plugins
include/srs_plugin.h   # For writing plugins in C and everything else
```
