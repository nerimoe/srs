# srs

[![CI](https://github.com/nerimoe/srs/actions/workflows/ci.yml/badge.svg)](https://github.com/nerimoe/srs/actions/workflows/ci.yml)

Runs arcade games on a normal Windows PC (x64): emulates the cabinet's system and hardware, in pure Rust.

- **One `srs.exe` for all games.** `srs.toml` says which game it is and what the cabinet has.
- **Everything is a plugin.** Built-in plugins (`srs`, `auto`, `devices`, `launch`, `frame.*`, `mux.*`, `emulate.*`, `game.*`) providing flat runtime services (`devices`, `io4`, `nfc`, `mai2`, ...) and external DLLs run on the same bus with the same ABI (ABI 1). External plugins can feed input, subscribe to events, answer single commands of the game, claim whole devices, or replace any layer in between. See [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md), [docs/plugins.md](docs/plugins.md), and [docs/HISTORY.md](docs/HISTORY.md).
- **segatools DLLs**: `aimeio`, `mai2io`, `mu3io` and `chuniio` DLLs work as plugins via the built-in `legacy` loader plugin, x64 and x86 alike: x86 ones, such as most of those for CHUNITHM, run in a 32-bit process of their own that srs starts. A DLL is set up for everything it exports, whatever the game, so the card reader of a `mu3io` DLL works in maimai DX, too.
- **Mods for the game**: DLLs in `[launch] game_dlls` / `daemon_dlls` are loaded into the game or amdaemon, as with `-k` of segatools. duolinguo for CHUNITHM only has to be put into `srs_plugins`.
- **Not ported yet**: the Unity hook and touch (so maimai DX itself is not covered, only amdaemon), e-payment (Thinca), EWF, hwreset, `dns.replaceHost` and custom ports, and saving the keychip / LED EEPROM state to disk.

## Use

Run `srs.exe` where the game is. The first time, it writes `srs.toml` with what it finds out about the game, what `segatools.ini` says if there is one, and every setting of srs and its plugins, each with what it means, in English, Chinese or Japanese. A folder set up for segatools is tidied that once: the IO DLLs that `segatools.ini` names go into `srs_plugins`, and what only segatools needed (its start scripts, `inject`, hook DLLs) goes into `segatools_backup`; nothing is deleted. Then the `launch` plugin starts what `[launch]` says. You can also pass a target directly:

```powershell
srs.exe
srs.exe amdaemon.exe -f -c config_common.json config_server.json config_client.json
```

Plugins and the bus run once inside `srs.exe`, shared by all game processes it starts. Put plugins into a `srs_plugins` folder next to `srs.exe`, or where `[srs] plugins` says, also while srs runs. It is not called `plugins`, which MelonLoader has. See [examples](examples) for some, such as playing with an Xbox controller.

A lightweight hook DLL (`srs_hook.dll`, embedded in `srs.exe` and extracted to `%LOCALAPPDATA%\srs`) runs inside each game process, x64 or x86 alike: `srs.exe` carries one of each and loads the one that fits, so the x64 amdaemon and the x86 game of CHUNITHM run with the same `srs.exe`. It is there to handle Win32 platform hooks and forward raw COM/HID/IOCTL I/O to `srs.exe` over Named Pipe IPC. Protocol codecs and device emulation run inside `srs.exe`.

While srs runs, http://127.0.0.1:48080 shows the cabinet with its lights, who presses what, and all settings. `srs.exe --setup` opens that page without starting the game. Only this PC can reach it unless `[http] allow_remote` says otherwise, and `[http] enable = false` turns it off.

To change what plugins say, such as where a board is, put a `.toml` file into `srs_plugins`; `srs.exe --describe` shows every value and which plugin said it. See `data` in [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md).

srs logs to its console, where the game processes log, too, and to `srs.log` next to `srs.toml`, which starts anew each time; each line there says when and which process. `SRS_LOG_STDERR=0` keeps the console quiet, `SRS_LOG_COMMANDS=1` also logs every command the game sends to a device, and `srs.exe -d` adds what the game itself says through `OutputDebugString`.

## Build

```powershell
rustup target add i686-pc-windows-msvc   # for the hook of x86 games
cargo build --release      # target/release/srs.exe
cargo test --workspace
```

```text
crates/
├── srs/          # srs.exe: hosts the bus and plugins, starts the game, injects the hook DLL
├── hook/         # srs_hook.dll: platform hooks and pure raw Win32 I/O proxy
├── winhook/      # Generic Win32 hooking, virtual COM ports, TOML parser
├── platform/     # What the game sees of the PC: its network, clock and name, as plugins say; windows and Direct3D
├── bus/          # Connects devices and plugins across processes (IPC)
├── dllhost/      # Calls C functions of a DLL by name, here or in a 32-bit process for x86 DLLs
├── plugins/      # Plugin loader and built-in plugins (`auto`, `devices`, `frame.*`, `mux.*`, `emulate.*`, `game.*`, `legacy`, ...)
└── srs-plugin/   # Rust SDK for writing plugins (ABI 1)
examples/              # Example plugins
include/srs_plugin.h   # C/C++ header for writing plugins (ABI 1)
```
