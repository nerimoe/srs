# Example plugins

| | Shows |
|---|---|
| [xbox-controller](xbox-controller/src/lib.rs) | Plays maimai DX or O.N.G.E.K.I. with an Xbox controller: settings, buttons, levers, coins |
| [network-card](network-card/src/lib.rs) | Scans a card sent over HTTP: cards, own threads, offering an event to other plugins |
| [net-router](net-router/src/lib.rs) | Uses `Service("net")`: `State("dns_rules")`, `Hook("dns_resolve")`, and `Event("net.dns.resolved")` |
| [nfc-monitor](nfc-monitor/src/lib.rs) | Combines `Device("nfc")` `on_reply` single-opcode patching with `Service("nfc")` and `device.nfc.command` events |
| [lights-c](lights-c/lights.c) | A plugin in C: listening to events, looking at a command and passing it on |

```powershell
cargo build --release -p xbox-controller -p network-card -p net-router -p nfc-monitor
```

Copy the built DLLs from `target\release\` into the `plugins` folder next to `srs.exe`. Settings are described at the top of each file.
