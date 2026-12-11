# Writing srs Plugins (ABI v6)

Plugins are 64-bit DLLs placed in `plugins/` (or the directory in `SRS_PLUGINS`) that export `srs_plugin_register` and `srs_plugin_abi`.
They run inside `srs.exe` (separate from the game process), communicate with emulated devices and other plugins over the `bus`, and can be written in Rust (`srs-plugin` crate) or C/C++ (`include/srs_plugin.h`).

`srs_plugin_abi` is the plugin API version, and the SDK and the C header export it for you. srs only loads plugins made for its own version and says so in the log otherwise, so rebuild your plugin when the version changes.

For the current runtime architecture, see [`docs/ARCHITECTURE.md`](./ARCHITECTURE.md). For design history, see [`docs/HISTORY.md`](./HISTORY.md).

## Core Concepts

Everything in `srs` is built from **3 orthogonal primitives** shared across both `Service` and `Device`:

| Primitive | Semantics |
|---|---|
| **`State`** | Multi-source slot (each plugin sets/releases its own value; merged by OR for buttons, or highest-priority / last-loaded wins for exclusive values like cards or analog axes). |
| **`Hook`** | Single ordered chain returning `Flow::Continue` (pass through) or `Flow::Stop` (handled). Handlers run in descending `PluginOrder` (built-in plugins naturally sit at the tail). |
| **`Event`** | Read-only broadcast with lock-free `has_subscribers()` fast path and three-segment names (`<domain>.<object>.<past_verb>`). |

Commands from the game additionally go through a **`CommandChannel`**, which is made for requests with a reply:

- `on_command` handlers answer commands. `Flow::Stop` means "answered"; `Flow::Continue` means "not mine", and **throws away** what the handler wrote to the reply. (This differs from `Hook`, where `Continue` keeps the changes.) The request cannot be changed.
- `on_reply` handlers change the reply once it is complete. Changes stay either way; `Flow::Stop` skips the remaining handlers.
- `command_event` publishes every command with its reply to whoever subscribes.

A panic in a callback of a Rust plugin is logged once and then treated as `Flow::Continue` (an error for raw devices); a panic in `on_init` means the plugin is not used. This needs unwinding, so don't build plugins with `panic = "abort"`.

### Two Layers, One Model

- **`Service` layer (semantic + protocol)**: Global capabilities (`devices`, `io4`, `nfc`, `net`, `led15070`, `vfd`, `nusec`, `hwmon`, `mai2`, `mu3`, `chusan`, `chuni`, `auto`, `config`, `launch`, plus custom plugin services). Plugin names carry namespaces (e.g. `emulate.nfc`) for TOML config and cascading `enable`, while service names stay flat contracts carrying both high-level `State`/`Hook`/`Event` slots and their `CommandChannel("commands")`. Provided by built-in plugins by default, or completely replaced by any plugin declaring `provide("<name>")`.
- **`Device` layer (pure raw transport)**: Every registered device in `devices` exposes `claim(raw)` for full raw Win32 I/O takeover (built-in `emulate.*` plugins use `claim` to run their wire codecs and dispatch decoded commands into their own service's `CommandChannel("commands")`).

## Two-Phase Lifecycle: `register` + Token-Only `on_init`

`srs` scans **all** candidate plugins (built-in + external DLLs + loader-hosted plugins) by calling `srs_plugin_register` before running any `on_init`, then starts them in topological order:

1. **Registration phase (`register(reg)`)**: Declare metadata (`name`, `version`, `game`, `min_srs`) and service dependencies:
   - `provide("name")`: Declare a global service this plugin will provide; returns a `ProvideHandle` (or `uint32_t` token in C). An external provider overrides the built-in provider; if `on_init` fails or never opens the promised service, it rolls back and the built-in provider runs as fallback.
   - `uses("name")` / `uses_as::<T>()`: Required global service; returns a `ServiceHandle` / `TypedService<T>`. Starts only after a provider is running.
   - `resident()`: For plugins that cannot start over, e.g. because of global state. They run until srs ends, and cannot use services except in `host.when` (below).
   - `on_init(|host| ...)`: Register the initialization callback capturing the issued handles.
2. **Initialization phase (`on_init(host)`)**:
   - String-based service registration and lookup are **disallowed** during `on_init`. Services can only be opened or resolved using handles/tokens obtained during `register`.
   - Precedence (`PluginOrder`): External plugins always outrank all built-in plugins regardless of topological startup order; among external plugins, later files in `plugins/` (alphabetical) take precedence.
   - Only a service's provider may create slots on it. Consumers fail fast during `on_init` if a required slot does not exist (with a log message naming the active provider and how to disable it in `srs.toml`).

## Services that Come and Go

A plugin runs while everything it `uses` is there. If one of these services goes away or gets another provider, the plugin is stopped and starts again once it can.

For services you can do without, use `host.when` in `on_init`. What you register in there is undone when the service goes away, and the closure runs again when it is back; the rest of your plugin does not notice:

```rust
host.when(|_, nfc: Nfc| nfc.on_led_changed(show))?;                 // one service
host.when(|host, (mai2, io4): (Mai2, Io4)| watch(host, mai2, io4))?; // all of them
host.when_service("my.service", |host, svc| { /* ... */ Ok(()) })?;  // without a type
```

Use the `host` and the services the closure gets, not those from outside, or what you register stays and piles up. In C this is `srs_when`.

Of several plugins that provide the same service, the one with the highest precedence runs, and the others stand by in case it stops or fails.

## Changing Settings while the Game Runs

srs follows `srs.toml`. Plugins whose section has changed are started again, and `enable` starts and stops them. Keep in mind:

- `[launch]`, `[platform]` and everything else outside `[plugin.*]` needs a restart of srs, as do resident plugins.
- The game only gets to know its devices when it starts. New or changed ones in `[plugin.devices.*]` need a restart of the game; the log says so.
- While a device is without a plugin, the game waits for up to half a second, and then gets no answer.

## Stopping

Plugins can be stopped at any time, and `on_init` may run again afterwards.

- Whatever you register through a handle (hooks, subscriptions, states, claims, services) belongs to your plugin and is undone for you. A value you have `set` is released.
- Start threads with `host.spawn("name", |stop| ...)` instead of `std::thread::spawn`. Use `stop.sleep(...)` to pause; it returns false once the thread has to return. Don't block without a timeout: make sockets non-blocking, and use `recv_timeout` for channels.
- `host.on_stop(|| ...)` is for everything else, such as turning off lights. It runs once nothing calls into the plugin any more; the last one added runs first. Services you use still work then, as plugins stop before those they depend on.
- A callback or thread that has not returned after 5 seconds is reported and given up on.
- Handles that are used too late do nothing, or return an error.

In C, use `srs_on_stop` to end threads (they can ask `srs_is_stopping`) and to free what your callbacks use.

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

        // 3. Protocol reply hook (patch one opcode without breaking built-in logic or broadcasts)
        srs_plugin::Protocol::new(nfc.interface)?.on_reply(|cmd| {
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

- Registration: `srs_reg_name`, `srs_reg_version`, `srs_reg_game`, `srs_reg_min_srs`, `srs_reg_provide_service`, `srs_reg_use_service`, `srs_reg_resident`, `srs_reg_on_init`
- Token-based service access in `init`: `srs_open_service(host, token)`, `srs_resolve_service(host, token)`
- Settings: `srs_config_bool`, `srs_config_int`, `srs_config_string`
- Primitives: `srs_state_*`, `srs_add_hook` / `srs_get_hook` / `srs_hook_attach` / `srs_hook_run`, `srs_subscribe` / `srs_get_event` / `srs_event_has_subscribers`, `srs_has_member`
- Services that come and go: `srs_when`
- Cleanup: `srs_on_stop`, `srs_is_stopping`
- Raw devices & command channels: `srs_register_transport`, `srs_get_device`, `srs_claim_device`, `srs_add_command_channel`, `srs_get_command_channel`, `srs_set_command_name`, `srs_on_command`, `srs_on_reply`, `srs_channel_event`, `srs_channel_dispatch`

## Built-in Services & Events

| Service | Key States / Hooks | Events |
|---|---|---|
| `io4` | `State`: `switch.<group>.<bit>`, `switches`, `test`, `service`, `active_low`, `adc.0..7`, `spinner.0..3`, `unique`; `Input`: `coin`; `Hook`: `poll` | `io4.button.changed`, `io4.coin.inserted`, `io4.gpio.changed`, `io4.pwm.changed`, `io4.unique.changed` |
| `nfc` | `State`: `card`; `Hook`: `detect`, `emulate`, `transact` | `nfc.polling.changed`, `nfc.card.detected`, `nfc.card.read`, `nfc.card.removed`, `nfc.led.changed`, `nfc.led.thinca`, `nfc.mode.normal` |
| `net` | `State`: `dns_rules`, `netenv`; `Hook`: `dns_resolve`, `get_netenv` | `net.dns.resolved`, `net.netenv.queried` |
| `led15070` | — | `led15070.fet.updated`, `led15070.dc.updated`, `led15070.gs.updated` |
| `vfd` | — | `vfd.state.changed`, `vfd.text.written`, `vfd.image.drawn` |
| `nusec` | — | `nusec.play_count.added` |
| `hwmon` | `State`: `cpu_temp` | — |
| `auto` | `Hook`: `record_default`, `flush_defaults` *(replaceable via `provide("auto")`)* | — |
| `config` | `Hook`: `get`, `keys`, `default` *(replaceable via `provide("config")`, see below)* | — |
| `devices` | `Hook`: `resolve` (`Devices::get(name)` resolves aliases & on-demand `com<N>` ports; replaceable via `provide("devices")`) | — |
| `mai2` / `mu3` / `chusan` / `chuni` | *(provided by `game.*` plugins; maps cabinet buttons/levers onto `io4`)* | — |
| `launch` | — | `launch.config.resolved`, `launch.process.started`, `launch.process.exited` |
| *(raw devices)* | `Device`: `claim` (pure raw OS transport; each `emulate.*` service exports `CommandChannel("commands")` via `Protocol::new(iface)`) | — |

## Payloads

Everything is little endian and without padding unless noted. The Rust SDK has types for most of these in `srs_plugin::builtin`.

**Card** (`State("card")` and `Hook("emulate")` of `nfc`):

| Kind | Bytes |
|---|---|
| MIFARE | `0x10`, UID length `u8` (0 to 7, 0 for the default UID), UID, sector 0 (64 bytes, blocks 0 to 3). An Aime access code is 10 BCD bytes at offset 38 of sector 0. |
| FeliCa | `0x20`, IDm (8 bytes), optionally PMm (8 bytes) |

**States and inputs**

| Name | Payload |
|---|---|
| `io4` `switch.<group>.<bit>`, `test`, `service`, and all buttons of `mai2` / `mu3` / `chusan` / `chuni` | `u8`: 1 = pressed |
| `io4` `switches`, `active_low` | `[u16; 2]`: one bit per switch of each group |
| `io4` `adc.<n>`, `spinner.<n>` | `u16` |
| `io4` `unique` | Up to 29 raw bytes of the report |
| `io4` input `coin` | chute `u8` (0 or 1), count `u16` |
| `mu3` `lever` | `i16`: left to right |
| `net` `dns_rules` | Text, one `from=to` per line. `from` may start with `*`; an empty `to` blocks, `*` leaves the name alone |
| `net` `netenv` | 23 bytes: local, router and subnet IP (4 each), whether there is a broadcast IP `u8`, broadcast IP (4), MAC (6). IPs are in the usual order |
| `hwmon` `cpu_temp` | `u32`, as the driver would return it |

**Hooks**

| Name | In | Out |
|---|---|---|
| `io4` `poll` | The 64-byte IN report | The same, changed |
| `nfc` `detect` | Nothing | With `Stop`: source plugin ID `u32`, revision `u64`, length `u16` of the next part, reply to `card_detect` without the leading count, optionally the card |
| `nfc` `transact` | Opcode `u32`, request data | With `Stop`: status `u32`, reply data |
| `net` `dns_resolve` | Host name | With `Stop`: status `u8` (0 = use target, 1 = leave the name alone, 2 = use `[dns]`), target (empty blocks) |
| `net` `get_netenv` | Nothing | With `Stop`: same as the state `netenv` |
| `devices` `resolve` | Device name | Device name |

**Events**

| Name | Payload |
|---|---|
| `nfc.polling.changed` | `u8`: 1 = started |
| `nfc.card.detected`, `nfc.card.read` | Source plugin ID `u32`, revision `u64`, card |
| `nfc.card.removed`, `nfc.mode.normal` | None |
| `nfc.led.changed` | R, G, B |
| `nfc.led.thinca` | Request data of command `0x82` |
| `io4.button.changed` | `[u16; 2]`: bits as the game sees them, so active-low ones are inverted |
| `io4.coin.inserted` | chute `u8`, added `u16`, total `u16` |
| `io4.gpio.changed`, `io4.pwm.changed`, `io4.unique.changed` | Report data after the opcode, up to 62 bytes |
| `led15070.fet.updated` | Board `u8`, 3 values |
| `led15070.dc.updated` | Board `u8`, R, G, B for each of 32 LEDs |
| `led15070.gs.updated` | Board `u8`, R, G, B, fade speed (0 = at once) for each of 32 LEDs |
| `vfd.state.changed` | 24-byte state, see `VfdState` in [builtin.rs](../crates/srs-plugin/src/builtin.rs) |
| `vfd.text.written` | The same state, then the text in the encoding the state names |
| `vfd.image.drawn` | x `u16`, first line `u8`, width `u16`, last line `u8`, pixels. **Big endian** |
| `nusec.play_count.added` | added `u32`, total `u32` |
| `net.dns.resolved` | status `u8` as above, host name, `0x00`, target |
| `net.netenv.queried` | Same as the state `netenv` |
| `launch.config.resolved` | Path |
| `launch.process.started` / `launch.process.exited` | `daemon`, `game` or `single`, a tab, command line / exit code in decimal |
| `command_event` of any `CommandChannel` | Opcode, unit, status (`u32` each), handled `u8`, request length `u16`, request, reply. See `CommandRecord` |

## Replacing or Overriding the Config

`config` values are tagged: `0x01` + `u8` for booleans, `0x02` + `i64` for numbers, `0x03` + UTF-8 for texts, `0x04` + (`u32` length, tagged value) per item for lists.

| Hook | What it does |
|---|---|
| `get` | Full key such as `plugin.example.port` in, tagged value out with `Flow::Stop`. `Flow::Continue` if it is not set |
| `keys` | Lists settings. The first line of the buffer is the prefix that is asked for; append one full key per line that starts with it, and return `Flow::Continue` |
| `default` | Optional. Told about settings that were read but are not set: key length `u16`, key, tagged default |

A plugin that provides `config` needs `get` and `keys`. Without `keys`, srs cannot find `[plugin.devices.*]`, nor pass `[platform]`, `[vfs]` and so on to the game process. [config_plugin.rs](../crates/srs/examples/config_plugin.rs) is a complete example.

A plugin that only attaches to `get` runs after built-in plugins such as `devices` and `emulate.*` have already read their settings, so it reaches `[launch]`, the system settings and plugins that start later. Provide `config` to reach everything.
