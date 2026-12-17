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
### 12. The "subscribing is a signal" coupling (`has_subscribers()`) & generic bus mirrors (`http` vs `mux.*.commands`)
- **Observation**: `http` originally subscribed to every `State` member of every service at startup (`sync_topology` / `watch_service` -> `subscribe_state`), even with zero HTTP/SSE clients connected. That subscribed to `mux.<device>.commands` as well, triggering `mux`'s `!self.log.has_subscribers()` check in `crates/srs-plugin/src/mux.rs::can_snapshot()`, disabling the shared-memory snapshot fast path (`frame.io4.snapshot = 00`) for every device, forcing 1000+ Hz game I/O reads back onto IPC, and JSON-encoding command records for nobody.
- **Complete `has_subscribers()` inventory across the workspace**:
  - **Behaviour-changing couplings** (presence of a subscriber changes control flow, protocol mode, or return values):
    1. `crates/srs-plugin/src/mux.rs` (`!self.log.has_subscribers()` in `can_snapshot()`): disables `Device::set_snapshot` fast-path caching whenever `mux.<device>.commands` has any subscriber, because `mux` treats subscribing to `commands` as a promise to observe every command.
    2. `crates/srs-plugin/src/builtin.rs` (`Io4::insert_coin`): checks `coin.has_subscribers()` and returns `Err("no subscriber for 'coin'")` when nobody is subscribed, rather than silently dropping coin pulses.
    3. `crates/srs-plugin/src/builtin.rs` (`Srs::exit`): checks `state.has_subscribers()` and returns `Err("no subscriber for 'exit'")` when no exit handler is subscribed.
    *(Note: `crates/bus/src/interface.rs` forwards `StateKind::Ref::has_subscribers()` to its root `target`, so subscribing to a `Ref` such as `game.coin` increments the root `io4.coin` subscriber count.)*
  - **Pure allocation / work-skipping guards** (no external semantic change; skip payload construction when 0 subscribers):
    - `crates/srs-plugin/src/mux.rs` (`answered()`): skips `CommandRecord::to_bytes()` and `self.log.set()` when `self.log` has 0 subscribers.
    - `crates/plugins/src/emulate/io4/mod.rs`: `button_changed`, `coin_ev` (`io4.coin.inserted`), `gpio_changed`, `pwm_changed`, `unique_changed`.
    - `crates/plugins/src/emulate/net.rs`: `dns_resolved_ev` (`net.dns.resolved`), `netenv_queried_ev` (`net.netenv.queried`).
    - `crates/plugins/src/emulate/nfc/mod.rs`: `card_read` (`nfc.card.read`).
    - `crates/plugins/src/emulate/nusec.rs`: `play_count_added` (`nusec.play_count.added`).
    - `crates/plugins/src/emulate/vfd.rs`: `text_written` (`vfd.text.written`).
    - `crates/plugins/src/launch.rs`: `launch.process.started` / `launch.process.exited`.
    - `crates/plugins/src/core.rs`: `srs.hook.ready`.
- **Resolution (since unified into a single `subscribe`)**:
  - Initially introduced `state_subscribe_scoped` / `state_unsubscribe` alongside `state_subscribe`, then unified them so there is **one** way to subscribe everywhere: `bus::State::subscribe(...) -> Option<bus::Subscription>` (ends on drop, `Gate` stops deliveries and waits for any in-flight callback on another thread, `HandleToken` reclaims stop-time bookkeeping), C ABI `state_subscribe(state, replay, cb, user_data, drop_user_data) -> srs_subscription*` + `state_unsubscribe(sub)`, and SDK `State::subscribe(replay, f) -> Result<Subscription>` (drop keeps alive until plugin stop; `Subscription::cancel(self)` ends it early and frees `Callback<F>` / `user_data` only after no callback can run).
  - `http` holds **zero** bus subscriptions when no WebSocket client is connected, reference-counts subscriptions per member across clients, cancels immediately when the last client leaves or unsubscribes, and excludes high-rate internal logs (`mux.*.commands`) from `prefixes` matches unless explicitly named in `ids`.
  - `webui` subscribes only to what it currently displays: visible controls + their ref roots in Game View, described roots in Hardware View, and internal states only when Advanced is enabled in Hardware View. With `http` + `webui` active in Game View, `mux.io4.commands` stays unsubscribed and `frame.io4.snapshot` stays enabled.
- **Proposal for future Core / SDK evolution** (`crates/bus` `Subscription` done):
  1. **Native `State::unsubscribe` in `bus`** *(done: `bus::State::subscribe -> Option<bus::Subscription>`)*: Eliminated per-subscription `bus::Bus::add_scope` child `Plugin` objects and threads.
  2. **Explicit observer intent vs best-effort mirror**: `mux` treating `commands.has_subscribers()` as "must disable shared-memory snapshots so every poll is observed" assumes every subscriber wants lossless per-command capture. If future tools ever want best-effort command monitoring without disabling snapshots, either `mux` should expose a separate lossless hook/toggle state or `subscribe` should distinguish passive monitors from snapshot-inhibiting observers; until then, keeping `commands` off generic prefix lists and subscribing strictly on demand avoids the conflict cleanly.

### 13. Consolidating SSE + leased REST writes onto a single RFC 6455 WebSocket (`GET /api/ws`)
- **Supersedes item #8's transport choice**: Replaced `GET /api/events` (SSE), `POST`/`PUT`/`DELETE /api/controls`, `session` query/body fields, `lease_ms`, and the 25 ms reaper loop with a single RFC 6455 WebSocket endpoint (`GET /api/ws`). REST (`GET /api/graph`, `GET /api/states[/<svc>/<mem>]`) is now strictly read-only.
- **Implementation**: Kept zero external dependencies by adding a minimal `std`-only SHA-1 + Base64 handshake (`Sec-WebSocket-Key` -> `Sec-WebSocket-Accept`) and RFC 6455 frame codec (masked client frames, 7/16/64-bit payload lengths, continuation reassembly, Ping/Pong keepalive with configurable ping timeout, Close echo, and a 256 KiB `MAX_WS_MESSAGE_BYTES` cap).
- **Security & Lifecycle**: The WebSocket upgrade enforces the same `check_origin` (`Origin`, `Sec-Fetch-Site`, `Host`) rules because WebSocket is not covered by CORS. Every control connection opened on a socket is held for the socket's lifetime and released immediately on close frame, TCP reset, read error, or ping timeout — removing all lease timers and polling.

### 14. Replacing `io4.poll` per-read hook with `io4.frame` assembly hook + `io4.refresh`
- **Observation**: Previously `emulate.io4` exposed `Hook("poll")` and explicitly cleared the shared-memory snapshot (`snapshots.clear()`) whenever `poll_hook` was non-empty, forcing every game read back over IPC even for frame transforms (remapping, deadzones, macros) that only depend on `io4`'s own inputs and do not need per-read execution.
- **Resolution**:
  - Replaced `io4.poll` with `io4.frame`, which runs whenever `emulate.io4` assembles a 64-byte `Io4Frame` — both when publishing the shared-memory snapshot and on the fallback per-read `OP_POLL` path — so hooking `io4.frame` leaves the shared-memory snapshot fast path enabled.
  - Added the command-type state `io4.refresh` (`Io4::refresh()`): any `set` on `refresh` notifies `io4`'s `Export` `ChangeWatch` and triggers a snapshot rebuild for hook plugins whose output depends on external state (clocks, other services). Time-varying inputs such as autofire are documented to use a plugin's own timer writing `io4`/game `State`s rather than polling `frame`.
  - Audited all other built-in devices (`slider`, `nfc`, `net`, `led15070`, `led15093`, `vfd`, `nusec`, `hwmon`): see item #15 for the structural keyed-`State` mirror, SHM observation ring, and full-mux prebuild generalization.

### 15. Generalizing SHM mirroring onto keyed `State`s, async ring observation & full-mux prebuild
- **Observation & Resolution**:
  1. **Keyed `State` mirror (`Device::mirror`)**: Replaced the io4-only `Device::set_snapshot` with up to 16 generic keyed mirror slots (`MirrorSpec` with request key/mask/exact_len, declarative `WireFraming` (sync/escape bytes, length field, checksum kind and range; it replaced the first `WireCodec::{Raw, Sg, Led15070, Slider}`, see 16.1), declarative request->reply byte patches, and `MirrorKind::{HidRead, IoctlReply, SerialReqReply, SerialStream, WriteBehind}`). Core mirrors the bound `frame.<dev>::answer.<name>` `State` directly into the game process SeqLock SHM without introducing a separate cache primitive (`ABI_VERSION` remains `1`).
  2. **Async per-read observation (`ring_events`)**: Added a 512-entry lock-free SPSC event ring alongside the SeqLock slots so locally mirrored reads and write-behinds are drained asynchronously by `srs.exe`, logged as `CommandRecord { mirrored: true }` (`[mirror]`), and counted on overflow into `mux.<dev>.commands.dropped` (with 5 s rate-limited log warnings). Subscribing to `mux.<dev>.commands` and setting `SRS_LOG_COMMANDS=1` no longer disable mirroring.
  3. **Full `mux` prebuild & explicit opt-out**: `mux.<dev>` watches `command.rev()`, `reply.rev()`, `holders_rev`, and `<dev>.refresh` / `mux.<dev>.refresh` to prebuild answers cleanly through the full mux chain (`command`, holder routing, `reply`, `emulate`). Stateful handlers that must remain read-only on speculative builds inspect `Request::is_prebuild()` (backed by `CCommand::prebuild` / `srs_command::prebuild`) so `emulate.nfc` only prebuilds idle no-card `0x42 card_detect` replies and never consumes a pending card tap during prebuild. All inferred mirror disables were removed from `mux::can_snapshot()`, leaving only explicit `Handlers::require_per_read(ctx, reason)` visible on `mux.<dev>.mirror.per_read`.
  4. **Generalized devices & skips**: Enabled mirroring/streaming/write-behind on `io4`, `hwmon`, `nfc` (idle `0x42` + LED `0x80..=0x82` write-behind), `slider` (`scan` streaming paced in-hook via high-resolution waitable timer + spin tail on absolute deadlines + `0x02` LED write-behind), `led15070`, and `led15093`. Structurally skipped `nusec` (stateful billing NVRAM/log mutations and >256 B transfers), `vfd` (unframed variable-length text stream and >256 B image draws), and `net` (unbounded hostname lookup keys and startup-only `get_netenv`).
  5. **Input sources**: Converted `keyboard` to a dedicated event-driven `WH_KEYBOARD_LL`/`WH_MOUSE_LL` thread with minimal queuing hook callbacks and automatic 1 ms polling fallback on hook install failure, higher-integrity foreground windows (UIPI), or periodic `GetAsyncKeyState`/cursor cross-check mismatches; made legacy polled IO DLLs configurable via `[legacy].poll_rate_hz` (default 1000 Hz, 60..=4000 Hz).

### 16. Core cleanup after the layering review (findings 1-11)
The read-only layering review of `8551b68..776cd25` found special-case patches and layer leaks, mostly in the new mirror fast path. Final status:

| # | Finding | Status | Where |
|---|---|---|---|
| 1 | Device protocol names in core (`WireCodec::{Sg, Led15070, Slider}` in `bus`, ABI and header) | Done: generic declarative `WireFraming` (`srs_wire_framing`); frame plugins supply the parameters, `bus`/`hook` hold no protocol names. Broken fragments surface as `MalformedFrame` | `3770af9`, `c8d9e18` |
| 2 | `finish_write` disabled every slot of a device when a sync write did not bump a mirror | Done: slots are republished from the current valid states. Test `finish_write_preserves_valid_slots_when_write_does_not_bump_mirror_rev` | `3770af9` |
| 3 | `srs.settings.declared` special code, global connection cache, subscriber-gated `srs.hook.ready` | Done: the `srs` plugin owns its SDK handles; `hook.ready` is always written | `c8927bc` |
| 4 | Flags packed into `handled`, fake opcode `0xFFFF_FF03` for drop counts | Done: dedicated fields and telemetry states (`mux.<dev>.commands.dropped`, mirrored records) | `05a1af2`, `750429c` |
| 5 | SEGA device and game wrappers in the core SDK | Done: moved to `srs-sega` | `865b078` |
| 6 | IO4 constants and the net protocol hardcoded in the transport | Done: HID transport parameters come from the declaring side; net control uses a generic request/answer protocol | `dde0c73` |
| 7 | Fixed sleeps hiding asynchronous initial publication in tests | Done: explicit conditions and barriers. Remaining sleeps are deliberate (stuck-handler age, editor/linker debounce, negative "no extra rebuild" windows) | `05a1af2`, `9f3c057` |
| 8 | Two refresh mechanisms and two snapshot threads (one polling at 50 ms); a present nfc card disabled the whole device | Done: one event-driven refresh; a present card releases only the `card_detect` slot, LED write-behind stays | `05a1af2`, `f445f68` |
| 9 | `http` excluded `mux.*.commands` by name | Done: no name special case; command logs come from the ring, so observing does not affect the fast path | `6e9dfac` |
| 10 | Host called `devices`'s `resolve` hook by name; default game id `SDEZ` in core; stale header comments | Done: the SDK passes the resolver hook name, the host knows none; no default game id in core, loader or hook | `6e9dfac` |
| 11 | Duplicated mirror code across frame plugins | Done: shared `frame::mirror` (lifecycle, answers, ring recording) | `f445f68` |

Remaining `has_subscribers()` uses in `emulate.io4` only skip producing an event nobody reads; they do not change observable behaviour.

`iobench`, `ee0d78c` vs `c8d9e18`, run back to back on the same machine (µs, p50 / p99): no regression. Single io4 read on native srs 1.0 / 938.6 -> 0.9 / 6.1 (mai2) and 0.9 / 947.8 -> 0.9 / 5.7 (chusan); io4 input-to-read 515 / 1093 -> 537 / 1081; slider report rate 985 -> 983 Hz. The concurrent-read p99 (~950 on both) and the slider input-to-read p99 (1.7-4.0 ms on both) are the open tail for the latency round.


### 17. Latency round: forwards, pending answers, wake-ups and pacing

Measured first, on this machine (i5-12600KF, 6P+4E cores, Balanced power plan), with an in-process test (`emulate::io4::tests::propagation_latency`, `--ignored`: input `set` -> mirror slot published, 2000 inputs at random 0.5-2 ms gaps) and with temporary counters in the hook (not committed). Baseline `7383ccb`: set -> mirror p50 107-172 us, p99 381-1005 us, max 0.8-3.9 ms. Per hop, the queue wake of `emulate.io4` alone was p50 23 / p99 89 us, `mux.io4` 17 / 60, `frame.io4` 10 / 54, plus the mux worker round trip. Two of those three wakes only passed a "rebuild" signal on.

**What changed**

| Commit | Change |
|---|---|
| `95a2bac` | `State::forward` (C `srs_state_forward`): every change of a state writes a fixed payload to another state of the declaring plugin, synchronously and by the core (`Handlers::refresh_on`; the mux forwards `refresh` to the frame parser's `snapshot` while mirroring is on). `Subscription::feeds` (C `srs_subscription_feeds`): a callback may set that state (`Handlers::refresh_after`; `Dispatcher::on_snapshot(answers, f)` feeds the answer states). A `set` walks these declared edges to the mirrored answers it leads to and marks them pending before it returns; the mark rides on each feeding delivery and ends when its callback has run or the delivery is dropped. The game-side slot carries `pending_until` (QPC); a read of a pending answer waits at most `MIRROR_PENDING_WAIT` (100 us), then serves what is current. |
| `a2359a3`, `66ef81e` | Threads on the rebuild path run at `THREAD_PRIORITY_HIGHEST`: a plugin delivery thread once it runs a job carrying a pending mark, and the mux worker. `srs.exe` opts out of Windows power throttling (EcoQoS, ignored timer resolution). Spins before blocking were tried and dropped, see below. |
| `38451da` | The hook's pacing wait (`sleep_until`, every SerialStream read and paced HID read) runs at a raised priority and restores the thread's own priority. |
| `093c3a4` | `IOBENCH_ONLY=<scenario>,...` runs a subset of iobench. |

**Why it is generic.** Which states feed which answers is declared through the SDK, never derived from names: forwards and feeding subscriptions are edges between `State`s, and the pending walk follows only those edges to states that have a device mirror attached. No device, protocol or plugin is named in `bus`, `hook` or the SDK. Every `emulate.*` plugin moved from "subscribe and call `refresh()`" to `refresh_on` (one way); io4's coin counter is the one subscription with logic before the rebuild and declares it with `refresh_after`. No plugin code runs on another plugin's thread: forwards are core writes like a `Ref`'s, and the rebuild still runs on the frame parser's thread and the mux worker.

**Pending always clears**: the mark is an RAII guard owned by a queued delivery, so it ends when the callback returns (also when it republishes identical bytes), when the delivery is dropped (queue overflow, producer stops: test `pending_lasts_from_the_change_until_the_feeding_callback_has_run`), when the slot is cleared (mirror released, handover, device closed: `deactivate` zeroes `pending_until`), and in the game process by the deadline alone if `srs.exe` is gone (test `reads_of_a_pending_answer_wait_a_bounded_time_and_do_not_allocate`, which also checks that reads with nothing pending allocate nothing). `pending_until` is a plain `AtomicI64` outside the sequence lock, so the x86 hook reads it the same way (x86 tests pass).

**Propagation after the changes (in-process, same test).** With forwards: p50 55-64 us, p99 246-594 us. With the process opted out of power throttling (what `srs.exe` now does): p50 67-80, p99 210-264 us, max < 0.5 ms (was 1.2-7 ms). Remaining: two wakes (frame delivery thread, mux worker) of threads that slept for milliseconds, ~25 us each on this CPU.

**Spins were measured and dropped.** 3 runs each, set -> mirror p50 / p99 us: spin 50 us after a rebuild and 100 us for the mux answer 72-87 / 436-564; without the first 83-89 / 462-529; without the second 77-110 / 424-571; neither 71-78 / 403-535. The threads to be woken have been asleep for milliseconds, which a spin after the previous job does not reach. The cost is real: a legacy DLL polled at 1 kHz sets its inputs every millisecond, so the spin after each rebuild alone was up to 5 % of a core.

**Slider input-to-read tail (task 3).** Not answer staleness and not the benchmark: the hook counters showed no stream read that missed its mirror or fell back to IPC, but 6 % of the 1 kHz stream wake-ups were > 200 us late and 1 % were 1-5 ms late. In isolation the high-resolution waitable timer is coarse here (to the deadline: p50 0.35-0.5 ms, p99 1-3 ms late; `timeBeginPeriod(1)`, which games and bench_game call, makes it no better), so the 750 us spin tail of `sleep_until` cannot always cover it, and a normal-priority thread then waits for a CPU. Raising the waiting thread's priority took the isolated `sleep_until` p99 from 354-739 us to 53-69 us. In iobench: slider input-to-read p99 1.5-3.3 ms -> 1.2 ms, report rate 991-1000 -> 1000.0 Hz.

**Concurrent io4 read RTT p99 ~950 us (task 4).** No read misses the mirror under concurrency (hook counters: `hid_miss_snapshot` 0, IPC fallbacks 0). The slow reads are paced: the hook gives one HID report per 1 ms like the hardware, and the bench's 20 back-to-back warm-up reads leave the cadence a period ahead of the reader. A reader that then reads every 1000 us stays "early" (`early_by` 0.5-2 ms) until a scheduling hiccup breaks the phase, ~10 of ~870 reads, which is > 1 % only in the shorter concurrent run. Evidence: the same scenario with the warm-up reads paced at 1 ms (temporary bench change) gives conc RTT p99 29.5 us, max 98 us, instead of 994 / 1914 us. The HID pacing is intended (games must not spin at 50 kHz), so nothing was changed; the bench's warm-up is what to fix if the number matters.

**Legacy DLLs ~1150 us vs ~550 us native (task 4).** Inherent to the poll: the legacy DLL is sampled every 1 ms by srs and the answer every 1 ms by the game, two independent samplers in series (expected ~1000 us + propagation). Evidence: the same scenario with `[legacy] poll_rate_hz = 4000` gives p50 735 us instead of 1098 us. segatools calls the IO DLL inside the game's read instead, which srs cannot do without running the DLL per read (`require_per_read`, no mirror).

**iobench, `7383ccb` (base) vs `66ef81e` (new)**, back to back in the same session, two rounds (A, B), each cell p50 / p99 / mean in us. segatools is unchanged code and shows the run-to-run noise.

| Scenario | Metric | base A | new A | base B | new B |
|---|---|---|---|---|---|
| segatools-mai2 | io4_read_rtt | 13 / 60 / 19 | 14 / 104 / 22 | 11 / 53 / 14 | 11 / 71 / 15 |
| | conc_io4_read_rtt | 28 / 971 / 71 | 34 / 3066 / 207 | 30 / 807 / 67 | 27 / 1305 / 93 |
| | io4_e2e | 536 / 1002 / 533 | 472 / 1004 / 480 | 450 / 998 / 476 | 463 / 996 / 491 |
| | conc_io4_e2e | 474 / 1844 / 528 | 544 / 4472 / 779 | 536 / 1341 / 568 | 472 / 1016 / 573 |
| | led_write | 4 / 20 / 5 | 4 / 20 / 5 | 5 / 21 / 6 | 5 / 22 / 16 |
| srs-mai2-legacy | io4_read_rtt | 1 / 817 / 14 | 1 / 924 / 45 | 1 / 8 / 8 | 1 / 12 / 6 |
| | conc_io4_read_rtt | 3 / 893 / 22 | 2 / 958 / 48 | 3 / 924 / 30 | 2 / 901 / 16 |
| | io4_e2e | 1136 / 2072 / 1132 | 1176 / 2226 / 1173 | 1101 / 2517 / 1150 | 1126 / 2041 / 1164 |
| | conc_io4_e2e | 1041 / 2712 / 1087 | 1044 / 1882 / 1060 | 1254 / 2858 / 1233 | 1072 / 1814 / 1051 |
| | led_write | 12 / 288 / 25 | 13 / 169 / 24 | 14 / 103 / 25 | 20 / 227 / 37 |
| srs-mai2-native | io4_read_rtt | 1 / 9 / 6 | 1 / 15 / 8 | 1 / 7 / 5 | 1 / 18 / 4 |
| | conc_io4_read_rtt | 3 / 22 / 6 | 2 / 984 / 61 | 2 / 957 / 55 | 2 / 52 / 6 |
| | io4_e2e | 575 / 1066 / 565 | 484 / 1002 / 510 | 570 / 1078 / 556 | 471 / 999 / 478 |
| | conc_io4_e2e | 615 / 1102 / 612 | 492 / 981 / 505 | 772 / 1204 / 668 | 555 / 1056 / 541 |
| | led_write | 12 / 216 / 22 | 13 / 113 / 23 | 14 / 172 / 32 | 27 / 438 / 44 |
| srs-mai2-fastread | io4_read_rtt | 1 / 974 / 27 | 1 / 925 / 33 | 1 / 917 / 14 | 1 / 9 / 5 |
| | conc_io4_read_rtt | 3 / 15 / 10 | 2 / 18 / 6 | 3 / 13 / 5 | 2 / 944 / 17 |
| | io4_e2e | 612 / 1093 / 586 | 543 / 1039 / 534 | 614 / 1100 / 604 | 455 / 1167 / 495 |
| | conc_io4_e2e | 592 / 1078 / 594 | 525 / 1243 / 548 | 626 / 1242 / 635 | 581 / 1105 / 559 |
| | led_write | 17 / 165 / 31 | 18 / 275 / 34 | 16 / 130 / 28 | 18 / 104 / 26 |
| srs-chusan-legacy-x86 | io4_read_rtt | 1 / 878 / 47 | 1 / 48 / 10 | 1 / 821 / 32 | 1 / 8 / 5 |
| | io4_e2e | 1105 / 2514 / 1131 | 1100 / 2438 / 1158 | 1185 / 2113 / 1170 | 1178 / 2211 / 1160 |
| | slider_e2e | 703 / 2058 / 731 | 552 / 1271 / 578 | 762 / 3284 / 787 | 608 / 1225 / 587 |
| | led_write | 15 / 108 / 21 | 14 / 84 / 17 | 15 / 130 / 27 | 14 / 98 / 19 |
| srs-chusan-native | io4_read_rtt | 1 / 12 / 9 | 1 / 8 / 4 | 1 / 846 / 12 | 1 / 14 / 6 |
| | io4_e2e | 558 / 1126 / 562 | 492 / 981 / 500 | 581 / 1076 / 585 | 515 / 997 / 513 |
| | slider_e2e | 652 / 1538 / 660 | 675 / 1202 / 629 | 838 / 2925 / 862 | 579 / 1182 / 604 |
| | led_write | 13 / 104 / 21 | 24 / 522 / 49 | 15 / 97 / 24 | 25 / 202 / 42 |

| Scenario | slider_report_hz (base A / new A / base B / new B) | game_sleep_1ms_us | wall ms / CPU ms (CPU %) base A / new A / base B / new B |
|---|---|---|---|
| segatools-mai2 | - | 1309 / 1504 / 1535 / 1479 | 9460/4984 (53) / 9528/4594 (48) / 9500/4781 (50) / 9500/4859 (51) |
| srs-mai2-legacy | - | 1025 / 1543 / 1536 / 1545 | 9856/6312 (64) / 9835/5188 (53) / 9922/5344 (54) / 9878/6000 (61) |
| srs-mai2-native | - | 1537 / 1517 / 1533 / 1535 | 9700/5469 (56) / 9694/5719 (59) / 9779/5688 (58) / 9764/5656 (58) |
| srs-mai2-fastread | - | 1518 / 1505 / 1537 / 1541 | 8039/5359 (67) / 8024/5609 (70) / 8019/5797 (72) / 8048/5734 (71) |
| srs-chusan-legacy-x86 | 1000.02 / 1000.03 / 1000.06 / 1000.02 | 1162 / 1062 / 1117 / 1103 | 6396/5516 (86) / 6410/5516 (86) / 6399/5172 (81) / 6391/5547 (87) |
| srs-chusan-native | 999.84 / 999.99 / 991.35 / 1000.03 | 1544 / 1534 / 1536 / 1525 | 6229/4188 (67) / 6344/4734 (75) / 6289/4828 (77) / 6310/4609 (73) |

CPU (whole job: srs, game, DLL host) stays within the run-to-run spread; bench_game's own busy-wait pacing dominates it. Idle `srs.exe` hosting a game that does no I/O for 10 s: 172-375 ms CPU base vs 219-250 ms new (nothing spins while nothing changes).

**Left open**

1. A source that sets the same bytes again still forwards and rebuilds (a legacy DLL at 1 kHz), and each such rebuild marks the answer pending for its ~60 us; reads landing then wait up to that long for an identical answer. This was already a rebuild per `set` before; forwarding only on a real change would break `refresh()` pulses, which carry no data. A forward could carry "on change only" as a declared flag if this matters.
2. `MIRROR_PENDING_WAIT` is 100 us, between p50 and p99 of the remaining propagation; a read in the tail still gets the previous answer after 100 us. A per-mirror bound would be a field of `MirrorSpec`.
3. Re-binding a mirror while its answer is pending does not mark the new slot until the next change.
4. `led_write` p50 on `srs-chusan-native` rose from 13-15 to 24-25 us (a non-blocking write-behind in the game process; the other scenarios moved within noise). Likely the raised-priority srs threads now take the P-cores more often, so the game thread lands on an E-core more often; not investigated further.
5. The concurrent io4 RTT number measures the bench's warm-up burst, see above; pacing the warm-up in `bench_game` would make it a mirror measurement again.


### 18. Under load, and the rest of the open items

Task list of this round: make the latency hold when the game keeps every core busy (1), measure concurrent reads again (2), legacy DLL input-to-read (3), `led_write` on `srs-chusan-native` (4), pending on re-bind (5), connection identity in state updates (6), webui language (7).

**Measuring under load (`6ff5eaa`, `01529dd`, `6a3e733`, `564a670`).** iobench got the options the round needed, run the same for segatools and srs:

| Option / metric | What |
|---|---|
| `IOBENCH_LOAD=<n>` / `cores` | n busy threads in the game process, alternately at normal and above-normal priority, the way a game's render and worker threads compete for every core. Their CPU time is left out of the CPU figures. |
| `IOBENCH_LONG=<k>` | k times the trials of the latency measurements (k = 7: 1050 input changes per scenario, enough for p99.9). |
| `p999`, tails table | p50 / p99 / p99.9 / max of io4_e2e, io4_read_rtt, conc_io4_read_rtt, slider_e2e and `slider_interval_us` (time between two scan reports the game got; the cadence behind slider_report_hz). |
| `slider_reader_cpu_pct` | CPU of the thread reading the scan reports. It does nothing but block in the game's `ReadFile`, so this is what the hook's paced wait costs in the game. |
| `cpu_outside_game` | CPU of the job minus the game process (srs.exe and its DLL host, or inject.exe). The job total was dominated by the bench's own spinning. |
| `led_write_{p,e}core_us` | LED writes split by the type of core they started on. |
| `IOBENCH_IO_PRIORITY`, `IOBENCH_THROTTLED`, `IOBENCH_SRS_EXTRA` | Old behaviour of the bench's I/O threads (normal priority) and of power throttling (see task 4); extra `srs.toml` lines. |

The bench's I/O threads now run at `THREAD_PRIORITY_HIGHEST`: they stand for the game's input thread, and under load a reader at normal priority measures how the load starves the reader itself. Warm-up reads are paced at 1 ms (task 2), and every HID read is paced 1 ms from the *end* of the previous read instead of its start: counted from the start, a reader whose read once waited for the next report (one per ms, like the hardware) stayed a period early, and every read waited ~0.8 ms until a scheduling hiccup broke the phase. Under load whole runs went like that, in both builds (io4_read_rtt p99 ~860 us); counted from the end, no read is early. Comparisons below are made with the same bench sources in both trees (the baseline worktree got this round's `tools/iobench`; `bench_srs_plugin` is built against each tree's own SDK, as the update struct changed).

**What the load showed at `2abc46c`.** Native srs held (io4_e2e p99.9 ~1.2 ms, segatools 25 ms in the same run), but:
- `srs-mai2-legacy`: 58 polls/s instead of 1000, io4_e2e p50 14.6 ms, p99 29.9 ms. The legacy poll thread runs at normal priority and waits on a timer; above-normal busy threads on every core keep it from running.
- Paced HID reads were completed (report copied, game's event set) by a hook thread that was raised only during the pacing wait.
- LED writes reach plugins 0.1-0.2 s late (p99), see *Left open*.

**What changed**

| Commit | Change |
|---|---|
| `bb2089c` | A thread whose `set` marks a mirrored answer pending is on the game's input path, like the rebuild threads, and is raised to `THREAD_PRIORITY_HIGHEST` the first time (`State::set_with` walks the declared forward and feeding edges for the pending marks anyway; `plugin::raise_input_thread`). Generic: it covers legacy pollers, the keyboard fallback and any plugin's input thread by the edges they set along, never by name, and it changes nothing for threads that do not feed a mirror. The hook's own HID threads (fetch, completion of paced reads) run raised for their lifetime instead of only during the wait. |
| `48c269f`, `bdffb0e` | The spin tail of the hook's pacing wait is a running estimate of the 99.5th percentile of how late the timer wakes (shared by the pacing threads of the process, 50-750 us) instead of a fixed 750 us. |

*Generic and rule 3:* no new code runs on another plugin's thread; only the priority of threads already on the path changes, decided by declared edges.

**MMCSS was measured and rejected.** A probe thread (high-resolution waitable timer, 2000 waits each of 250/500/900 us, with `timeBeginPeriod(1)`, 16 busy threads as above) registered with `AvSetMmThreadCharacteristicsW("Games")` or `"Pro Audio"` woke late by p99 1.4-37 ms and **max 2-17 s**: MMCSS demotes its threads while the reserve for other work runs, and the busy normal threads then starve them. At plain `THREAD_PRIORITY_HIGHEST` the same probe stayed at p99 0.8-1.3 ms, max 2.0 ms; at normal priority p99 1.3-5 ms, max 28 ms. A set+revert costs 3-6 us, cheap enough per pacing wait, but the stalls rule it out for srs's threads and the hook alike.

**The timer, and the adaptive spin tail.** On this machine the high-resolution waitable timer wakes 0.15-0.6 ms late at p50 and up to 1-2 ms at p99 when idle (from deep C-states), regardless of priority; under load the CPUs are awake and it is punctual. A fixed 750 us tail is too short idle and too long under load. Measured on the chusan scenarios (trials x7, report interval p99 / p99.9 us, CPU of the reading thread):

| Spin tail | idle | 16 busy threads |
|---|---|---|
| fixed 750 us (`bb2089c`) | 1327-1342 / 1880-2019, 39-46 % | 1065-1079 / 1227-1243, 41-49 % |
| p98, up to 1.5 ms | 1011-1012 / 1158-1183, **98-100 %** | 1082-1141 / 1223-1378, 25-33 % |
| p99.5, up to 750 us (kept) | 1164-1300 / 1795-1893, 40-41 % | 1078-1107 / 1234-1239, 36-37 % |

Uncapped, the tail followed the idle timer to 1.5 ms and spun a whole core of the game for a p99 of 1012 instead of ~1330 us; that is not worth a core. Capped at 750 us nothing changes idle, and under load the game gets 6-12 % of a core back at the same p99.9. On a machine with a punctual timer the tail falls toward 50 us.

**Fewer hops.** Not done: the two remaining wakes on the rebuild path are the frame parser's delivery thread (its code builds the requests and publishes the answers) and the mux worker (handler chain of other plugins). Either merge would run one plugin's code on another's thread. Both are raised, and under load the propagation is no longer what the tail is made of (native io4_e2e p99.9 1.13-1.21 ms against a 1 ms read period).

**Task 2, concurrent io4 read RTT.** Paced warm-up and end-of-read pacing, see above: conc_io4_read_rtt p99 3-5 us (was ~950), p99.9 33-62 us, idle and loaded, in both builds.

**Task 3, legacy input-to-read (~1100 vs ~500 us).** Neither option is worth it here, by data:
- (b) Higher `poll_rate_hz`: the SDK's periodic wait is a timer wait, and with this timer `2000` gives 1070-1120 polls/s and `4000` gives 1720-1760. At "4000": io4_e2e p50 1030-1160 -> 750-890 us, p99 2.2-2.4 -> 1.6-1.8 ms; CPU outside the game 10-14 % -> 16-19 % for the x86 DLL (hosted, a pipe round trip per poll), x64 within noise. A real 4 kHz needs a spinning wait. Raising the default also calls a real hardware DLL's poll (which may do blocking I/O) 1.75 times as often for everyone. The setting stays at 1000; users who want it can raise it.
- (a) Aligning the poll to the game's read: the poll would have to happen within ~100-200 us before the read to gain (delay = time to the next poll + the lead; a lead of 0.75 ms is worse than today's random phase on average). With a timer that wakes 0.25-1 ms late, srs can only hit that by spinning the poller, which costs more than (b). No thread is awake at that moment otherwise: the io4 reads that legacy inputs feed are served inline without any wait in the hook. Not implemented.

**Task 4, `led_write` p50 13-15 -> 24-25 us on `srs-chusan-native`.** Not caused by srs. With the bench's thread at normal priority as before, 161 of 200 writes started on an E-core (p50 14.8 us) and 39 on a P-core (p50 8.7 us). Windows treats the windowless bench game as a background process and power-throttles it onto the E-cores; since srs.exe opted out of throttling in `66ef81e`, its threads win the P-cores. A game runs in the foreground with a visible window and is not throttled: with bench_game opted out as such a game would be, all 200 writes ran on P-cores, p50 8.1-8.3 us. bench_game now does that (`IOBENCH_THROTTLED` for the old behaviour); led_write p50 is 5-11 us in all srs scenarios below.

**Task 5 (`b6169c3`).** Publishing a slot marks it pending if its state is, under the `mirrors` lock that pending changes are told under: re-binding after a clear, binding under another name, a handover, and a game process that attaches its sink while a rebuild runs. Test `a_mirror_bound_while_its_answer_is_pending_is_pending` (fails without the fix at "bound again").

**Task 6 (`68be0ee`).** `StateUpdate` carries the connection id that `sources()` and `connections()` use: `bus::StateUpdate::conn_id`, `uint64_t conn` after the plugin name in `srs_state_update_fn` (where `srs_source_fn` has it), and the SDK's `StateUpdate { plugin_id, plugin_name, conn, label, .. }` like `StateSource` instead of a tuple. http sends `source.conn`; webui matches updates to sources and sources to connections by it only. `ABI_VERSION` stays 1 (layouts change freely before release). Tests: `state_updates_tell_connections_with_the_same_label_apart`, and the http WebSocket test checks the event's `conn` against `/api/graph`.

**Task 7 (`496bc50`).** The page's own words are `settings::Text` lists in en/zh/ja in `webui.rs`, served in the `{ lang: { name, doc } }` shape `/api/graph` uses for control texts, and picked by the page with the same `pickTextMap`. The page subscribes to `srs.language` instead of fetching it once, so it follows a change of `[srs] language` live. Checked in a browser against srs: zh from `srs.toml`, a live switch to ja (Game and Hardware View), en picked in the page.

**iobench, `2abc46c` (base) vs `564a670` (new)**, back to back in one session: base idle, new idle, base loaded (16 busy threads), new loaded. Trials x7. Cells p50 / p99 / p99.9 / max in us unless noted. segatools is the same code in both columns and shows the noise.

| Scenario | Metric (us, p50 / p99 / p99.9 / max) | base idle | new idle | base loaded | new loaded |
|---|---|---|---|---|---|
| segatools-mai2 | io4_e2e | 492 / 1016 / 1034 / 1126 | 501 / 1014 / 1048 / 1081 | 682 / 3841 / 25260 / 50894 | 550 / 1030 / 6701 / 24611 |
|  | io4_read_rtt | 13 / 62 / 151 / 450 | 11 / 56 / 124 / 557 | 17 / 1588 / 6201 / 55530 | 17 / 205 / 1379 / 24184 |
|  | conc_io4_read_rtt | 12 / 55 / 131 / 223 | 12 / 55 / 123 / 180 | 22 / 2928 / 6458 / 7982 | 22 / 2839 / 7144 / 17129 |
| | legacy polls/s | 982.47 | 985.51 | 907.71 | 969.76 |
| | CPU outside the game | 0.0 % | 0.1 % | 0.1 % | 0.1 % |
| | led_write p50 | 1.9 | 1.8 | 1.6 | 1.5 |
| | led_e2e p50 / p99 | 1 / 9 | 1 / 6 | 1 / 3 | 1 / 3 |
| srs-mai2-legacy | io4_e2e | 1096 / 2141 / 2488 / 2545 | 1031 / 2384 / 2716 / 3023 | 14596 / 29930 / 55793 / 57883 | 1020 / 2216 / 2394 / 21841 |
|  | io4_read_rtt | 1 / 6 / 43 / 188 | 1 / 6 / 46 / 95 | 1 / 4 / 56 / 437 | 1 / 4 / 43 / 319 |
|  | conc_io4_read_rtt | 1 / 4 / 39 / 100 | 1 / 5 / 52 / 182 | 1 / 3 / 52 / 96 | 1 / 3 / 33 / 59 |
| | legacy polls/s | 986.88 | 988.79 | 57.96 | 997.47 |
| | CPU outside the game | 5.6 % | 5.4 % | 2.8 % | 2.6 % |
| | led_write p50 | 5.5 | 5.4 | 5.9 | 5.5 |
| | led_e2e p50 / p99 | 58 / 185 | 55 / 304 | 41 / 90946 | 50 / 87586 |
| srs-mai2-native | io4_e2e | 520 / 994 / 1027 / 1109 | 484 / 1002 / 1143 / 1226 | 496 / 1007 / 1218 / 1398 | 519 / 1003 / 1170 / 8850 |
|  | io4_read_rtt | 1 / 6 / 56 / 103 | 1 / 6 / 53 / 98 | 1 / 4 / 49 / 88 | 1 / 4 / 51 / 93 |
|  | conc_io4_read_rtt | 1 / 5 / 46 / 86 | 1 / 4 / 33 / 64 | 1 / 3 / 55 / 98 | 1 / 4 / 37 / 73 |
| | CPU outside the game | 4.5 % | 3.8 % | 2.8 % | 2.1 % |
| | led_write p50 | 5.7 | 6.5 | 5.4 | 5.7 |
| | led_e2e p50 / p99 | 58 / 295 | 61 / 282 | 46 / 105514 | 48 / 145104 |
| srs-mai2-fastread | io4_e2e | 489 / 995 / 1004 / 1010 | 537 / 996 / 1120 / 1148 | 551 / 1008 / 1415 / 2266 | 518 / 1000 / 1211 / 1231 |
|  | io4_read_rtt | 1 / 5 / 48 / 255 | 1 / 5 / 43 / 75 | 1 / 4 / 64 / 278 | 1 / 4 / 39 / 245 |
|  | conc_io4_read_rtt | 1 / 4 / 42 / 77 | 1 / 4 / 32 / 98 | 1 / 4 / 62 / 185 | 1 / 4 / 48 / 66 |
| | CPU outside the game | 4.1 % | 4.3 % | 3.3 % | 3.2 % |
| | led_write p50 | 5.2 | 7.4 | 6.1 | 6.2 |
| | led_e2e p50 / p99 | 50 / 128 | 72 / 322 | 50 / 155507 | 48 / 23602 |
| srs-chusan-legacy-x86 | io4_e2e | 1117 / 2356 / 2659 / 3064 | 1095 / 2299 / 2807 / 2939 | 1151 / 2303 / 2503 / 2828 | 1127 / 2172 / 2449 / 2456 |
|  | io4_read_rtt | 1 / 5 / 33 / 62 | 1 / 5 / 36 / 101 | 1 / 4 / 66 / 100 | 1 / 4 / 63 / 100 |
|  | slider_e2e | 536 / 1196 / 1358 / 1589 | 588 / 1242 / 1564 / 1800 | 507 / 1029 / 1202 / 1246 | 533 / 1028 / 1295 / 1334 |
|  | slider_interval | 1000 / 1254 / 2053 / 2347 | 1000 / 1298 / 2034 / 2484 | 1000 / 1142 / 1246 / 1329 | 1000 / 1066 / 1222 / 1519 |
| | slider_report_hz | 1000.01 | 999.94 | 1000.00 | 1000.00 |
| | slider reader CPU % | 48.9 | 42.1 | 43.6 | 34.7 |
| | legacy polls/s | 988.27 | 985.99 | 997.41 | 999.70 |
| | CPU outside the game | 10.9 % | 11.4 % | 10.4 % | 10.3 % |
| | led_write p50 | 5.1 | 5.8 | 6.1 | 7.2 |
| | led_e2e p50 / p99 | 68 / 254 | 70 / 322 | 66 / 103352 | 80 / 209402 |
| srs-chusan-native | io4_e2e | 504 / 998 / 1121 / 1272 | 525 / 1003 / 1119 / 1192 | 518 / 1004 / 1208 / 1220 | 513 / 998 / 1132 / 1219 |
|  | io4_read_rtt | 1 / 5 / 44 / 94 | 1 / 5 / 38 / 88 | 1 / 4 / 43 / 328 | 1 / 4 / 48 / 88 |
|  | slider_e2e | 555 / 1196 / 1541 / 1657 | 582 / 1212 / 1633 / 1768 | 518 / 1000 / 1016 / 1066 | 520 / 1000 / 1023 / 1089 |
|  | slider_interval | 1000 / 1589 / 1917 / 2254 | 1000 / 1560 / 1928 / 2282 | 1000 / 1067 / 1228 / 1425 | 1000 / 1012 / 1090 / 1232 |
| | slider_report_hz | 1000.00 | 1000.01 | 1000.00 | 1000.00 |
| | slider reader CPU % | 40.6 | 41.7 | 44.8 | 31.8 |
| | CPU outside the game | 3.7 % | 4.0 % | 1.7 % | 3.1 % |
| | led_write p50 | 11.2 | 5.6 | 6.3 | 5.9 |
| | led_e2e p50 / p99 | 90 / 559 | 54 / 365 | 54 / 193089 | 48 / 158233 |

CPU outside the game under load is lower than idle because the busy threads keep the cores out of idle states. Native io4_e2e has one 8.9 ms and mai2-legacy one 21.8 ms maximum in the loaded run (single samples, p99.9 1.2 / 2.4 ms); not located.

**What holds, and what does not**

By construction, independent of scheduling:
- A game read of a mirrored answer does not call srs: it copies from shared memory. While the answer is being rebuilt it waits at most `MIRROR_PENDING_WAIT` (100 us, a QPC deadline), then takes what is there. Measured read RTT, all srs scenarios, idle and loaded: p99.9 33-66 us, max 62-437 us.
- A paced read (HID at the declared period, serial streams) waits for its report like the hardware: at most one period plus how late the timer wakes, with a spin tail of up to 750 us covering 99.5 % of the wakes.
- A mirrored answer that srs has not kept alive for `STALE` (3 s) is not served; the read falls back to IPC.

Measured, not guaranteed: an input reaches the next read within one read period plus the propagation. Native io4_e2e p99.9 1.0-1.2 ms, idle and with 16 busy threads at normal and above-normal priority (segatools in the same runs: 1.0 ms idle, 6.7-25 ms loaded); legacy p99.9 2.4-2.8 ms (two samplers in series, task 3). This rests on srs's threads on the input path running at `THREAD_PRIORITY_HIGHEST` in a normal-priority process. Windows is not a real-time OS: game threads at `HIGHEST` or `TIME_CRITICAL` busy on every core, a realtime-class process, a driver holding a core (DPCs) or the machine hibernating can delay them without bound, and the maxima above show that single samples do get delayed by several ms. What srs can promise then is the first part: the game's read never blocks on srs for more than 100 us, and it gets the last answer srs managed to publish.

**Left open**

1. LED writes reach plugins 0.1-0.2 s late (p99) under load, in both builds (p99 0.2-0.6 ms idle). The game's write returns at once (led_write p50 5-11 us). Ruled out: the hook's write-behind sender thread and the consumer plugin's delivery thread (raising either changed nothing). Left: the dispatch of game writes to the frame parser in srs.exe, which runs on threads at normal priority; not located further. Outputs feed no mirrored answer, so `raise_input_thread` does not apply, and raising every plugin thread that handles game writes needs its own reasoning.
2. Single maxima of 8.9 and 21.8 ms in loaded runs (see the table), not located.
3. Idle, the timer wakes up to 1-2 ms late from deep C-states: slider report interval p99 ~1.3-1.6 ms, p99.9 ~1.9-2.0 ms idle (better under load). Covering it costs a spinning core (measured above).
4. From section 17: items 1 (a source that sets the same bytes again still rebuilds) and 2 (`MIRROR_PENDING_WAIT` per mirror) remain; 3 (re-bind) is done, 4 (`led_write`) is explained, 5 (concurrent RTT) is done.
