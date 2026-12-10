# Writing srs Plugins (ABI v3)

Plugins are 64-bit DLLs placed in `plugins/` (or the directory in `SRS_PLUGINS`) that export `srs_plugin_info`.
They run inside `srs.exe` (separate from the game process), communicate with emulated devices and other plugins over the `bus`, and can be written in Rust (`srs-plugin` crate) or C/C++ (`include/srs_plugin.h`).

For the full design rationale, see [`docs/ARCHITECTURE.md`](./ARCHITECTURE.md).

## Core Concepts

Everything in `srs` is built from **3 orthogonal primitives** shared across both `Service` and `Device`:

| Primitive | Semantics |
|---|---|
| **`State`** | Multi-source slot (each plugin sets/releases its own value; merged by OR for buttons, or highest-priority / last-loaded wins for exclusive values like cards or analog axes). |
| **`Hook`** | Single ordered chain returning `Flow::Continue` (pass through) or `Flow::Stop` (handled). Handlers run in descending load/priority order (built-in modules load first, so they naturally sit at the tail). |
| **`Event`** | Read-only broadcast with lock-free `has_subscribers()` fast path and three-segment names (`<domain>.<object>.<past_verb>`). |

### Two Layers, One Model

- **`Service` layer (semantic)**: Global capabilities (`io4`, `nfc`, `net`, `led15070`, `vfd`, `nusec`, `hwmon`, plus custom plugin services). Provided by `builtin` by default, or completely replaced by any plugin declaring `provides: ["<name>"]`.
- **`Device` layer (wire protocol)**: Every device exposes two hooks (`on_command` and `on_reply`, using the same `Flow::{Continue, Stop}`) and one broadcast (`command_event()` -> `device.<kind>.command`), plus `claim(raw)` for full Win32 handle/port takeover.

## Startup, Dependencies & Overrides

`srs` scans **all** candidate plugins (built-in modules + external DLLs) before starting any of them, then starts them in topological order:

- `provides`: Global services this plugin registers (`host.provide("nfc")`). An external plugin providing a built-in service runs ahead of `builtin`'s module and overrides it; if `init` fails, `builtin` runs as automatic fallback.
- `uses`: Required global services — this plugin starts only after a provider is running.
- `optional`: Soft service dependencies — waits if a provider exists, starts anyway if not.
- Precedence (`PluginOrder`): External plugins always outrank all built-in plugins regardless of topological startup order; among external plugins, later files in `plugins/` (alphabetical) take precedence.

Only a service's provider may create slots on it. Consumers fail fast during `init()` if a required slot does not exist (with a log message naming the active provider and how to disable it in `srs.toml` if `builtin` is needed).

## Rust Example

```rust
use srs_plugin::{builtin::Nfc, plugin, Flow, Host, Result};

plugin! {
    name: "my-plugin",
    uses: ["nfc", "net"],
    init: init,
}

fn init(host: Host) -> Result<()> {
    // 1. Simple State & Event on a Service
    let nfc = host.service_as::<Nfc>()?;
    nfc.on_led_changed(|r, g, b| println!("LED: {r},{g},{b}"))?;

    // 2. Service Hook (override or transform without replacing builtin)
    let net = host.service("net")?;
    net.state("dns_rules")?.set(b"naominet.jp=192.168.1.50\n");

    // 3. Device reply hook (patch one opcode without breaking builtin or broadcasts)
    host.device("nfc")?.on_reply(|cmd| {
        if cmd.opcode == 0x30 {
            cmd.clear_reply();
            cmd.reply(b"CUSTOM-FW");
        }
        Flow::Continue
    })?;

    Ok(())
}
```

## C / C++ Plugins

Include `include/srs_plugin.h` and export `srs_plugin_info`:

- Service lookup: `srs_provide_service`, `srs_get_service`
- Primitives: `srs_state_*`, `srs_hook_attach` / `srs_hook_run`, `srs_subscribe` / `srs_event_has_subscribers`
- Device hooks: `srs_on_command`, `srs_on_reply`, `srs_device_hook`, `srs_device_event`
- See `examples/lights-c/lights.c` for a working C example.

## Built-in Services & Events

| Service | Key States / Hooks | Events |
|---|---|---|
| `io4` | `State`: `switch`, `adc.0..7`, `rotary.0..3`, `spinner.0..3`; `Hook`: `poll` (64B stack, 0-alloc) | `io4.button.changed`, `io4.coin.inserted`, `io4.gpio.changed`, `io4.pwm.changed`, `io4.unique.changed` |
| `nfc` | `State`: `card`; `Hook`: `detect`, `emulate`, `transact` | `nfc.polling.changed`, `nfc.card.detected`, `nfc.card.read`, `nfc.card.removed`, `nfc.led.changed`, `nfc.led.thinca`, `nfc.mode.normal` |
| `net` | `State`: `dns_rules`, `netenv`; `Hook`: `dns_resolve`, `get_netenv` | `net.dns.resolved`, `net.netenv.queried` |
| `led15070` | — | `led15070.fet.updated`, `led15070.dc.updated`, `led15070.gs.updated` |
| `vfd` | — | `vfd.state.changed`, `vfd.text.written`, `vfd.image.drawn` |
| `nusec` | — | `nusec.play_count.added` |
| `hwmon` | `State`: `cpu_temp` | — |
| `auto` | *(replaceable via `provides = "auto"`)* | — |
| `config` | `Hook`: `get` (key -> typed value), `default` (missing-key default capture) | — |
| `emulate` | *(registers enabled `Device`s from `[plugin.emulate.*]`; replaceable via `provides = "emulate"`)* | — |
| `launch` | — | `launch.config.resolved`, `launch.process.started`, `launch.process.exited` |
| *(all devices)* | `Device`: `on_command`, `on_reply`, `claim` | `device.<kind>.command` |
