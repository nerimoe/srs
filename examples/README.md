# Example plugins

## Everyday plugins (async `State` & `Event`)

These talk to built-in services asynchronously on their own threads and cannot block the game or other plugins.

| | Shows |
|---|---|
| [xbox-controller](xbox-controller/src/lib.rs) | Plays maimai DX or O.N.G.E.K.I. with an Xbox controller: settings, buttons, levers, coins |
| [network-card](network-card/src/lib.rs) | Scans a card sent over HTTP: cards, own threads, offering an event to other plugins |
| [net-router](net-router/src/lib.rs) | Uses `Service("net")`: `State("dns_rules")`, `Hook("dns_resolve")`, and `Event("net.dns.resolved")` |
| [web-panel](web-panel/src/lib.rs) | A web page that shows lights, texts and cards, and has buttons to press: services that may be missing (`ctx.when`), one plugin for everything |
| [wled-lights](wled-lights/src/lib.rs) | Button lights on an LED strip: settings that apply at once (`update`), one instance per strip (`use`) |

## Advanced plugins (synchronous commands & raw devices)

Use `srs_plugin::command` (`Mux`, `Frame`) or `srs_plugin::device` (`Devices`, `RawDevice`) only when answering protocol commands synchronously or bridging raw hardware.

| | Shows |
|---|---|
| [nfc-monitor](nfc-monitor/src/lib.rs) | Combines `command::Mux::on_reply` single-opcode patching with `Service("nfc")` and the async `commands` stream |
| [serial-bridge](serial-bridge/src/lib.rs) | Connects a device to real hardware on a COM port or the network: `device::Device::claim`, hardware that is plugged in later or unplugged |
| [lights-c](lights-c/lights.c) | A plugin in C: listening asynchronously to events (`srs_subscribe`) and answering a command (`srs_on_command`) |

```powershell
cargo build --release -p xbox-controller -p network-card -p net-router -p nfc-monitor -p web-panel -p wled-lights -p serial-bridge
```

Copy the built DLLs from `target\release\` into the `srs_plugins` folder next to `srs.exe`. Their settings are added to `srs.toml` when they run for the first time.
