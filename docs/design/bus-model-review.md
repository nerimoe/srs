# Bus Model Architecture Review (Parts 1 & 2)

This log records architectural findings, friction points, and design resolutions observed while simplifying the core bus to **State + Hook** (Part 1) and implementing the `http` and `webui` built-in plugins strictly on top of the public SDK (`srs_plugin`, `std`, `serde_json`) (Part 2).

## Summary Verdict

The unified two-primitive model (**`State`** with core-executed merge modes + **`Hook`**) and declarative **`RefTransform`** (`Identity`, `BitRemap`, `IntConvert`) satisfy all requirements of `bus`, all built-in/legacy/example plugins, keyboard input, `http`, and `webui` **without violating the governing rule** (the core never runs one plugin's code on another plugin's thread outside explicit `Hook` chains) and without needing a third primitive or breaking `ABI_VERSION = 1`.

---

## Friction Log & Resolutions

### 1. Reusing unlabelled connections outside the SDK handle wrapper (`core::set_state`)
- **Observation**: Through `Interface::state(name)`, the host caches one shared `StateObject` (and one lazy `Connection`) per `(plugin, member, "")`. However, `crates/plugins/src/core.rs::set_state` directly called `bus.connect_state(&iface.owner, &iface, member, "")` on every update (`srs.hook.ready`, `srs.settings.declared`). Because `Bus::connect_state` intentionally allocates a fresh `ConnectionId` per call and `State` keys entries by `conn.id`, repeated calls created duplicate entries under `"srs"` for the same logical state.
- **Resolution**: Cached the unlabelled `Connection` handle per `(bus_ptr, member)` inside `core::set_state` (pruning when `!conn.is_alive()`). Keeps `core` aligned with SDK `Interface::state()` semantics without adding hidden deduplication heuristics into `Bus::connect_state`.

### 2. Lifecycle of `srs.settings.declared` after converting Event -> State
- **Observation**: Previously, `srs.settings.declared` was a fire-and-forget `Event` emitted once by `Host::start` to `auto`. As a `State(MergeMode::Latest)`, it leaves a registered source on `"srs"`, which is cleared if `"srs"` restarts (`instances::tests::built_in_plugins_leave_nothing_behind_and_come_back`). Conversely, unconditionally re-publishing `settings.declared` on every `settle_locked()` caused `auto` to rewrite `srs.toml` mid-game when `[emulate.nfc]` was toggled live (`settings_take_effect_while_the_game_runs`).
- **Resolution**: Added `Instances::refresh_declared` gated on `declared_published` AND `srs.srs.settings.declared` currently having `value == None`. Initial startup (`Host::start` -> `publish_declared`) runs once after `auto`'s initial file generation, live config edits to other plugins do not disturb `srs.toml`, and restarting `"srs"` repopulates `srs.settings.declared`.

### 3. Dynamic multi-service observation on the public SDK (`ctx.when_service`)
- **Observation**: `Ctx::service(name)` validates against static `Plugin::Uses`, so bus-wide observers (`keyboard`, `http`) must discover services via `ctx.graph().services()` and request access dynamically via `ctx.when_service(svc, ...)`, which enqueues a child `Scope` handled asynchronously by `instances::watch` (or `Instances::settle` in unit tests).
- **Resolution**: Both `keyboard` and `http` use `ctx.when_service` keyed by `watched_services` plus `Graph::wait_changed` topology wakeups. Although `when_service` adds an indirection compared to direct `Graph -> Interface` opening, tying each service mirror to a `when_service` child `Scope` automatically tears down subscriptions and labelled writer connections in the core the moment a target service stops or changes provider. That scoping safety outweighed adding a special-case "open undeclared service" API.

### 4. Read-only `http` mirroring without polluting `connections()` / `sources()`
- **Observation**: An API server needs to read `value()`, inspect `sources()`, and call `subscribe()` across every service on the bus without appearing as a contributor on any state.
- **Resolution**: Worked out of the box. Opening `iface.state(member)` creates a lazy unlabelled handle that never registers a `Connection` until `.set()` is called. Holding read/subscribe handles across all services leaves `connections()` and `sources()` completely clean.

### 5. Edge-triggered `Pulse` writes over labelled connections (`http` `POST /api/controls`)
- **Observation**: Internal plugins like `keyboard` can keep an unlabelled handle or reuse a bound key handle cleanly, whereas `http` serving a stateless REST `Pulse` must not leave a permanent `Connection` behind after firing. Calling `iface.state_as(member, label)` -> `set(&[])` -> `release()` emits two `StateUpdate` notifications to subscribers: `data: Some(&[])` followed by `data: None`.
- **Resolution**: Documented clearly that `StateUpdate.data == Some(&[])` triggers the pulse while `data == None` indicates connection release. Existing `io4.coin` subscribers already filter on `if let Some(d) = u.data`; updated `http::tests` to follow the same contract.

### 6. Async `State` publishers in spawned plugin threads vs immediate lifecycle assertions
- **Observation**: When `emulate.io4` spawns its background `"snapshot"` thread in `init`, its initial write to `mux.io4.snapshot` (and `mux.io4`'s subscriber write to `frame.io4.snapshot`) happens milliseconds after `Instances::settle` returns. Previously `Event::publish` left no state row behind, so `built_in_plugins_leave_nothing_behind_and_come_back` never noticed the async startup timing; now `State` rows make those async initial writes observable in `bus.registrations()`.
- **Resolution**: Wait briefly (polling up to 1s) in `built_in_plugins_leave_nothing_behind_and_come_back` for background plugin initialization writes to settle before asserting exact registration parity.

### 7. Custom HTTP route delegation over binary `Hook("request")` (`http` -> `webui`)
- **Observation**: `Hook` carries untyped `&[u8]` payloads with `Flow::Continue` / `Flow::Stop`. Using it for HTTP routing required defining a lightweight framing convention (normalized HTTP/1.1 request bytes in -> full HTTP/1.1 response bytes written via `HookCtx::set` + `Flow::Stop` out).
- **Resolution**: Worked cleanly on top of the existing `Hook` primitive with zero core changes, proving `Hook` doubles effectively for extension dispatch (`webui` attaches to `http.hook("request")` to serve `/` and `/index.html`, keeping `/api/*` owned by `http`). Static assets copy once per request through `HookBuf::set`; acceptable for local diagnostic UIs.

### 8. SSE vs WebSocket & preventing stuck inputs on client disconnect
- **Decision (SSE)**: Chose Server-Sent Events (`GET /api/events`) + standard `POST`/`DELETE /api/controls/<service>/<member>` over WebSocket. SSE works natively in browsers (`EventSource`), supports `?session=...&filter=...&replay=0|1`, needs zero extra crates (std `TcpStream` + workspace `serde_json`), and avoids WebSocket upgrade/masking/framing complexity.
- **Disconnect cleanup**: Each SSE connection spawns a blocking reader on a cloned `TcpStream` so TCP FIN/RST wakes teardown immediately even when the bus is idle, releasing all labelled connections bound to that `session`. Non-SSE REST writes receive a bounded lease (`lease_ms`, default 5s, max 60s) reaped on `REAP_INTERVAL` (`25ms`), and writes to non-described or `Hook` members are rejected with `403 Forbidden`.

### 9. Sufficiency of `Control` descriptors for a cabinet-agnostic `webui`
- **Observation**: Checked whether `Control` (`SRSC\x01`: `kind`, `level`, `group`, `order`, i18n `texts`) needed extra shape/XY layout hints.
- **Resolution**: Existing `group`, `order`, `kind`, `level`, and `en`/`zh`/`ja` `texts` — combined with `Graph`'s `ref_target` and `transform` metadata — proved sufficient to synthesize both **Game View** (grouped/ordered cards, localized names, live merged value, per-source `plugin [label]` attribution, ref chains, hold/latch/slider/pulse controls under `"webui"`) and **Hardware View** (root members -> incoming referrers + transforms + active sources) with zero cabinet-specific code in `webui`. Skipped speculative descriptor layout extensions.

### 10. Localized group display names without service descriptors or synthetic members
- **Observation**: Game controls use short group IDs (`"1P"`, `"2P"`, `"cabinet"`, `"ir"`, `"slider"`, `"lever"`), which rendered as raw uppercase IDs in the WebUI because `ServiceInfo` carries no descriptor and creating dummy `State` members per group would pollute `Graph`, `--describe`, and Hardware View.
- **Resolution**: Added optional `group_texts: Vec<Text>` to `Control` (`SRSC\x02` when non-empty, staying `SRSC\x01` when empty for backward compatibility) and exposed `group_texts` in `/api/graph` (`control_json`). Built-in games (`mai2`, `mu3`, `chusan`, `chuni`) and emulators (`io4`, `slider`, `nfc`) populate `en`/`zh`/`ja` group display names, and `webui` falls back to the raw `group` ID when absent. `bus` and `ABI_VERSION = 1` remain untouched.

### 11. Lean `topology` SSE events and resolving connections reaching a root
- **Observation**: Emitting the entire `graph_json` (including all `connections`) on every `topology` SSE frame caused large payloads on frequent connection changes (keyboard rebinds, card taps, WebUI holds). Separately, showing only `State::sources()` hid idle bindings (`keyboard [1]`) before a key was pressed.
- **Resolution**:
  - `http` now emits `{ "seq": <u64> }` on `topology` SSE frames and includes `"seq"` in `GET /api/graph` and `snapshot`; `webui` coalesces `/api/graph` fetches and reconciles DOM nodes by key so holds/drags survive both `state` and `topology` updates.
  - `/api/graph` already provides all data needed to resolve every connection reaching a control or root member (`members[].ref_target` + `connections[].{id, plugin_id, plugin_name, via_service, via_member, label}`), so `webui` resolves each member's root and merges reaching connections with live `sources` (`idle` vs live value) with zero core or API schema additions.
  - Minor note: `StateUpdate` in `ABI 1` delivers `(plugin_id, plugin_name, label)` without `conn_id`, which suffices unless a single plugin opens multiple distinct connections with identical labels onto the same root.
