# Writing srs Plugins (ABI v4)

Plugins are 64-bit DLLs placed in `plugins/` (or the directory in `SRS_PLUGINS`) that export `srs_plugin_register`.
They run inside `srs.exe` (separate from the game process), communicate with emulated devices and other plugins over the `bus`, and can be written in Rust (`srs-plugin` crate) or C/C++ (`include/srs_plugin.h`).

For the current runtime architecture, see [`docs/ARCHITECTURE.md`](./ARCHITECTURE.md). For design history, see [`docs/HISTORY.md`](./HISTORY.md).

## Core Concepts

Everything in `srs` is built from **3 orthogonal primitives** shared across both `Service` and `Device`:

| Primitive | Semantics |
|---|---|
| **`State`** | Multi-source slot (each plugin sets/releases its own value; merged by OR for buttons, or highest-priority / last-loaded wins for exclusive values like cards or analog axes). |
| **`Hook`** | Single ordered chain returning `Flow::Continue` (pass through) or `Flow::Stop` (handled). Handlers run in descending `PluginOrder` (built-in plugins naturally sit at the tail). |
| **`Event`** | Read-only broadcast with lock-free `has_subscribers()` fast path and three-segment names (`<domain>.<object>.<past_verb>`). |

### Two Layers, One Model

- **`Service` layer (semantic)**: Global capabilities (`devices`, `protocol.*`, `io4`, `nfc`, `net`, `led15070`, `vfd`, `nusec`, `hwmon`, `mai2`, `mu3`, `chusan`, `chuni`, `auto`, `config`, `launch`, plus custom plugin services). Plugin names carry namespaces (e.g. `emulate.handler.nfc`) for TOML config and cascading `enable`, while service names stay flat contracts. Provided by built-in plugins by default, or completely replaced by any plugin declaring `provide("<name>")`.
- **`Device` layer (wire protocol)**: Every device exposes two hooks (`on_command` and `on_reply`, using `Flow::{Continue, Stop}`), one broadcast (`command_event()` -> `device.<kind>.command`), and `claim(raw)` for full raw Win32 I/O takeover (built-in `emulate.protocol.*` plugins use `claim` to run the default protocol codecs inside `srs.exe`).

## Two-Phase Lifecycle: `register` + Token-Only `on_init`

`srs` scans **all** candidate plugins (built-in + external DLLs + loader-hosted plugins) by calling `srs_plugin_register` before running any `on_init`, then starts them in topological order:

1. **Registration phase (`register(reg)`)**: Declare metadata (`name`, `version`, `game`, `min_srs`) and service dependencies:
   - `provide("name")`: Declare a global service this plugin will provide; returns a `ProvideHandle` (or `uint32_t` token in C). An external provider overrides the built-in provider; if `on_init` fails or never opens the promised service, it rolls back and the built-in provider runs as fallback.
   - `uses("name")` / `uses_as::<T>()`: Required global service; returns a `ServiceHandle` / `TypedService<T>`. Starts only after a provider is running.
   - `optional("name")` / `optional_as::<T>()`: Soft dependency; waits if a provider exists, starts anyway if not.
   - `on_init(|host| ...)`: Register the initialization callback capturing the issued handles.
2. **Initialization phase (`on_init(host)`)**:
   - String-based service registration and lookup are **disallowed** during `on_init`. Services can only be opened or resolved using handles/tokens obtained during `register`.
   - Precedence (`PluginOrder`): External plugins always outrank all built-in plugins regardless of topological startup order; among external plugins, later files in `plugins/` (alphabetical) take precedence.
   - Only a service's provider may create slots on it. Consumers fail fast during `on_init` if a required slot does not exist (with a log message naming the active provider and how to disable it in `srs.toml`).

## Rust Example

```rust
use srs_plugin::{builtin::Nfc, Flow, Registrar};

srs_plugin::export!(register);

fn register(reg: &mut Registrar) {
    reg.name("my-plugin");
    let nfc = reg.uses_as::<Nfc>();
    let net = reg.uses("net");

    reg.on_init(move |host| {
        // 1. Simple State & Event on a typed Service
        let nfc = nfc.get(&host)?;
        nfc.on_led_changed(|r, g, b| println!("LED: {r},{g},{b}"))?;

        // 2. Service State / Hook (override or transform without replacing built-in net)
        let net = net.get(&host)?;
        net.state("dns_rules")?.set(b"naominet.jp=192.168.1.50\n");

        // 3. Device reply hook (patch one opcode without breaking built-in logic or broadcasts)
        host.device("nfc")?.on_reply(|cmd| {
            if cmd.opcode == 0x30 {
                cmd.clear_reply();
                cmd.reply(b"CUSTOM-FW");
            }
            Flow::Continue
        })?;

        Ok(())
    });
}
```

## C / C++ Plugins

Include `include/srs_plugin.h` and export `SRS_EXPORT HRESULT srs_plugin_register(srs_registrar *reg)`:

- Registration: `srs_reg_name`, `srs_reg_version`, `srs_reg_game`, `srs_reg_min_srs`, `srs_reg_provide_service`, `srs_reg_use_service`, `srs_reg_optional_service`, `srs_reg_on_init`
- Token-based service access in `init`: `srs_open_service(host, token)`, `srs_resolve_service(host, token)`
- Primitives: `srs_state_*`, `srs_add_hook` / `srs_get_hook` / `srs_hook_attach`, `srs_subscribe` / `srs_event_has_subscribers`
- Raw devices & command channels: `srs_register_transport`, `srs_get_device`, `srs_claim_device`, `srs_add_command_channel`, `srs_get_command_channel`, `srs_set_command_name`, `srs_on_command`, `srs_on_reply`, `srs_channel_event`, `srs_channel_dispatch`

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
| `auto` | `Hook`: `record_default`, `flush_defaults` *(replaceable via `provide("auto")`)* | — |
| `config` | `Hook`: `get` *(replaceable via `provide("config")`)* | — |
| `devices` | `Hook`: `resolve` (`Devices::get(name)` resolves aliases & on-demand `com<N>` ports; replaceable via `provide("devices")`) | — |
| `protocol.<dev>` | `CommandChannel`: `commands` (`Protocol::new(iface)` exposes `on_command`, `on_reply`, `command_event`, `dispatch_into` for `io4`, `nfc`, `led15070`, `vfd`) | `cmd.<dev>.<op>` |
| `mai2` / `mu3` / `chusan` / `chuni` | *(provided by `game.*` plugins; maps cabinet buttons/levers onto `io4`)* | — |
| `launch` | — | `launch.config.resolved`, `launch.process.started`, `launch.process.exited` |
| *(raw devices)* | `Device`: `claim` (pure raw OS transport; command channels live on `protocol.<dev>` or direct device services) | — |
