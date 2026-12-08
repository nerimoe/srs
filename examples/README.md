# Example plugins

| | Shows |
|---|---|
| [xbox-controller](xbox-controller/src/lib.rs) | Plays maimai DX or O.N.G.E.K.I. with an Xbox controller: settings, buttons, levers, coins |
| [network-card](network-card/src/lib.rs) | Scans a card sent over HTTP: cards, own threads, offering an event to other plugins |
| [lights-c](lights-c/lights.c) | A plugin in C: listening to events, looking at a command and passing it on |

```powershell
cargo build --release -p xbox-controller -p network-card
```

Copy `target\release\xbox_controller.dll` or `network_card.dll` into the `plugins` folder next to `srs.exe`. Settings are described at the top of each file.
