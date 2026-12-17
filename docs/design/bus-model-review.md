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

### 19. LED writes under load, and the rare extremes

Task list of this round, from section 18's *Left open*: the game's LED writes reach plugins 0.1-0.2 s late (p99) under load (A), and single io4_e2e samples of 9-22 ms under load (B).

**Measuring.** Per-hop QPC timestamps, temporary and not committed: a ring in named shared memory that the hook, srs.exe, the SDK's multiplexer, the DLL host and the bench all write to (QPC is the same clock in every process). One LED write or one input can then be followed across the processes. For B, a probe process ran next to the bench: three threads at `THREAD_PRIORITY_HIGHEST` doing 1 ms high-resolution timer waits, the same kind of wait as the legacy poller, writing into the same ring.

**A: where the LED writes wait.** `srs-mai2-native` at `a638ace`, 16 busy threads, 200 LED writes (`0x39`, 4 ms apart). The path: the game's write returns at once (the hook acknowledges it from the mirror), the hook's write-behind thread `srs-wb` sends it to srs, srs's IPC thread of the device runs the frame parser, the multiplexer's worker runs `emulate.led15070`, which sets `led15070.fet.updated`, and the consumer's delivery thread runs its callback. In us:

| Hop | p50 | p90 | p99 | max |
|---|---|---|---|---|
| game write -> hook acknowledges | 2.4 | 8.0 | 17 | 24 |
| hook -> `srs-wb` sends | 7.3 | 10.0 | **24285** | **28205** |
| `srs-wb` -> srs IPC thread | 14.2 | 21.0 | 35 | 107 |
| IPC thread -> handed to the multiplexer | 2.4 | 4.6 | 7.3 | 9.1 |
| -> multiplexer's worker runs it | 5.1 | 6.9 | 14 | 18 |
| -> `emulate` sets the state | 2.7 | 4.7 | 7.6 | 10 |
| -> worker done | 4.4 | 6.0 | 9.8 | 53 |
| -> IPC thread done | 5.5 | 7.5 | 19 | 21 |
| state set -> consumer's delivery thread runs | 2.3 | 32.5 | **17269** | **17304** |
| callback | 1.9 | 2.9 | 14 | 78 |
| total | 51 | 111 | **41611** | **45676** |

The slow samples were exactly writes 0-11 (and one of 1.75 ms later). Two threads did not exist yet. The hook started `srs-wb` at the first write behind, and the bus started the consumer's delivery thread at its first update. Their first instructions ran 28 ms and 46 ms after the first write, and every write meanwhile queued behind them. Under load a new thread takes tens of ms to run at all. Raising them did not change that: raised from the first instruction (by the thread itself) or right after the spawn (by its creator), they still started 34-60 ms late. Each of the two threads alone sets the p99, which is why raising either one alone changed nothing in section 18. In steady state the same hops, at normal priority, stalled for 1-2 ms now and then.

**What changed for A**

| Commit | Change |
|---|---|
| `338e8e6` | Threads that carry the game's I/O start with their path, not at their first use: the hook's write-behind sender with the device connection (when it has a mirror, the only thing that acknowledges writes behind), and a plugin's delivery thread when it subscribes. A flush only waits for the write-behind thread while writes are pending, so reads and ioctls that go to srs do not pay for a thread they do not use. The write-behind sender and srs's per-device IPC threads run at `THREAD_PRIORITY_HIGHEST` (`raise_input_thread` is now `raise_for_game`, as it covers these, too). A job posted by a thread that runs raised runs raised: the poster raises the receiving delivery thread before it wakes it, as at normal priority the game's busy threads keep the delivery thread from even getting to raise itself. |
| `795b270` | The mirror hub stays at normal priority. It only hands on records of what the game read and wrote from the mirrors, and keeps them alive within the 3 s; nothing the game waits for goes through it. Raised, it made the command log after it inherit the raised priority at 1 kHz (CPU outside the game +1-2 points on `srs-mai2-native`). A delivery thread raised for a job drops back to normal only before the next job that is not raised, not whenever its queue runs empty: waiting costs nothing at either priority, and a steady stream of raised jobs needs no priority changes. |
| `5fe3932` | The DLL host process runs a raised caller's calls raised. Its thread is the other half of the legacy poller and of the deliveries of game outputs to a legacy DLL. At normal priority it was the last hop that held up a legacy x86 DLL's LED updates under load (p99 0.4-1.5 ms, max 2.6 ms). A call says whether its caller runs raised. |

*Generic, and the rules:* nothing knows LEDs, devices or plugins. A thread is raised because of what it carries: the game's I/O, or a job from a thread on the game's path. No plugin's code moved to another plugin's thread, and no hop was merged. A plugin's delivery thread runs at normal priority for everything that does not come from such a thread.

Which part does what, LED e2e p99 under 16 busy threads in us (3 runs each; the threads start early in all four rows; `full` is `338e8e6`, with the hub still raised; three runs had no output, a scenario failed and its stderr was not kept, and are left out):

| | srs-mai2-legacy | srs-mai2-native | srs-chusan-native |
|---|---|---|---|
| full | 198, 97 | 275, 178 | 71, 82 |
| no inheritance | 15194, 730 | 1143, 647 | 163, 187 |
| I/O threads not raised | 377, 201, 108 | 8016, 198, 183 | 92, 131, 82 |
| neither | 943, 520 | 9350, 3438 | 328, 99 |

After the change the same trace shows no hop above 0.2 ms: total p50 90, p99 196, max 201 us.

**B: where the extremes come from.** Each outlier sample was looked at hop by hop (bench sets the input, srs sets it, the answer is rebuilt and published to the shared memory, the game's read takes it):

1. *The first input of a legacy run* (`srs-mai2-legacy`, 4-38 ms, in 14 of 16 instrumented runs, the first sample). The legacy poll thread ran at normal priority until its first change: it polled every ~30 ms under load, and the first input waited for a poll. A setting thread was raised only once its set marked an answer pending, which also needs the game to read mirrored answers already, and the mai2 poller set nothing until a button changed. Fixed in `49d64fb`: `set_with` raises the setting thread when the state has declared edges (forwards or feeding subscriptions). All edges in srs exist to rebuild answers, so this is by structure, from the first set, whether the game reads the answers yet or not. The mai2 legacy poller now publishes its buttons from its first poll, as the chuni and mu3 pollers already do. After it, 3 instrumented LONG runs: max 2.09, 2.32, 2.11 ms. The 21.8 ms maximum of section 18 fits this.
2. *A raised thread waking late* (5 samples in ~16 800, 5.8-13.6 ms): four times the raised poll thread missed several ms of polls, once the frame's delivery thread started a pending rebuild 5.1 ms after it was posted. The probe process, which has nothing to do with srs, saw the same: >3 ms late in 4 of ~250 000 waits within the bench runs and up to 11.4 ms over its whole runs. In the same windows srs's raised poll thread had no gap over 3 ms in ~87 000 waits. These come from the scheduler under this load (threads at `HIGHEST` in the game process spinning, the bench's pacing and the hook's spin tail; DPCs and interrupts were not traced), not from a lock or allocation in srs, which would not delay another process. Not patched around.
3. *The 8.9 ms native maximum* of section 18 did not come back: in 9 loaded LONG runs of `srs-mai2-native` (base and new, ~9450 samples) the maximum was 1.0-1.3 ms, and 2.7 ms once, which fits (2).
4. *Not explained:* one 35 ms legacy sample, in an instrumented run before the fix for (1): the poller saw the change at once and the rebuild ran within 60 us, but its answer was the old one. The new answer was published only after another thread's set of an io4 state 34 ms later. The likeliest reading is that the merged io4 value did not change at the poller's set, as another source held the bit; the trace did not record which source. It did not come back in the 12 later instrumented runs (~12 600 samples), nor in any run since.

segatools in the same runs (its polling runs inside the game process): io4_e2e p99.9 15-61 ms, max 21-162 ms under load.

**iobench, `a638ace` (base) vs `795b270` (new)**, one session with the same bench sources in both trees, in the order base idle, new idle, base loaded, new loaded, new loaded, base loaded; loaded = 16 busy threads, trials x7. segatools is the same code in both columns and shows the noise. `led_e2e` has 200 samples, so its p99.9 is its maximum.

| Scenario | Metric (us, p50 / p99 / p99.9 / max) | base idle | new idle | base loaded 1 | new loaded 1 | base loaded 2 | new loaded 2 |
|---|---|---|---|---|---|---|---|
| segatools-mai2 | io4_e2e | 502 / 1069 / 1082 / 1082 | 557 / 1027 / 1049 / 1049 | 689 / 3517 / 15122 / 21338 | 662 / 3707 / 39278 / 69822 | 752 / 4032 / 37820 / 60427 | 770 / 3490 / 61056 / 162413 |
|  | io4_read_rtt | 17 / 100 / 180 / 202 | 13 / 62 / 142 / 350 | 20 / 2035 / 6137 / 40160 | 20 / 1677 / 6568 / 70245 | 21 / 2732 / 8218 / 68431 | 20 / 2302 / 10127 / 170747 |
|  | conc_io4_read_rtt | 12 / 63 / 87 / 102 | 12 / 58 / 99 / 107 | 20 / 1777 / 4319 / 44743 | 20 / 2943 / 10926 / 59597 | 22 / 2971 / 9920 / 42751 | 20 / 2565 / 9658 / 78392 |
|  | led_e2e | 1 / 10 / 10 / 10 | 2 / 11 / 13 / 13 | 2 / 4 / 5 / 5 | 2 / 4 / 5 / 5 | 1 / 2 / 3 / 3 | 1 / 4 / 4 / 4 |
|  | led delivered | 200 | 200 | 200 | 200 | 200 | 200 |
|  | led_write p50 | 1.9 | 2.3 | 2.1 | 2.2 | 1.5 | 1.9 |
|  | legacy polls/s | 977.54 | 981.16 | 892.12 | 905.76 | 849.72 | 859.55 |
|  | CPU outside the game | 0.0 % | 0.0 % | 0.1 % | 0.1 % | 0.0 % | 0.1 % |
| srs-mai2-legacy | io4_e2e | 1114 / 2114 / 2344 / 2344 | 1047 / 2063 / 2375 / 2375 | 1090 / 2192 / 3752 / 5573 | 1054 / 2130 / 2338 / 2394 | 1047 / 2189 / 2519 / 2557 | 1076 / 2100 / 2343 / 2406 |
|  | io4_read_rtt | 1 / 6 / 56 / 241 | 1 / 8 / 48 / 60 | 1 / 5 / 57 / 228 | 1 / 4 / 44 / 128 | 1 / 4 / 36 / 60 | 1 / 5 / 39 / 101 |
|  | conc_io4_read_rtt | 1 / 5 / 36 / 40 | 2 / 5 / 48 / 72 | 1 / 4 / 54 / 308 | 1 / 3 / 39 / 67 | 1 / 3 / 36 / 49 | 1 / 3 / 31 / 187 |
|  | led_e2e | 57 / 341 / 1848 / 1848 | 52 / 194 / 303 / 303 | 19339 / 408132 / 416211 / 416211 | 51 / 114 / 274 / 274 | 145114 / 534161 / 542222 / 542222 | 56 / 176 / 269 / 269 |
|  | led delivered | 200 | 200 | 200 | 200 | 200 | 200 |
|  | led_write p50 | 6.0 | 5.1 | 6.0 | 5.4 | 6.0 | 6.5 |
|  | legacy polls/s | 990.14 | 987.39 | 995.36 | 999.44 | 999.88 | 998.11 |
|  | CPU outside the game | 6.1 % | 4.0 % | 3.4 % | 3.3 % | 3.7 % | 3.2 % |
| srs-mai2-native | io4_e2e | 527 / 1120 / 1122 / 1122 | 418 / 1000 / 1004 / 1004 | 527 / 999 / 1004 / 1207 | 526 / 1006 / 1128 / 2683 | 510 / 1004 / 1246 / 1256 | 554 / 998 / 1178 / 1215 |
|  | io4_read_rtt | 1 / 6 / 40 / 56 | 1 / 8 / 79 / 88 | 1 / 4 / 32 / 248 | 1 / 4 / 38 / 233 | 1 / 4 / 50 / 262 | 1 / 4 / 46 / 275 |
|  | conc_io4_read_rtt | 1 / 5 / 32 / 66 | 1 / 4 / 40 / 45 | 1 / 3 / 30 / 257 | 1 / 4 / 31 / 55 | 1 / 3 / 38 / 55 | 1 / 3 / 28 / 49 |
|  | led_e2e | 55 / 348 / 2686 / 2686 | 70 / 476 / 659 / 659 | 53 / 231995 / 240062 / 240062 | 64 / 100 / 483 / 483 | 165713 / 554525 / 562613 / 562613 | 64 / 121 / 309 / 309 |
|  | led delivered | 200 | 200 | 200 | 200 | 200 | 200 |
|  | led_write p50 | 5.6 | 7.1 | 6.0 | 6.1 | 5.7 | 6.1 |
|  | CPU outside the game | 5.0 % | 4.5 % | 2.0 % | 2.9 % | 2.7 % | 3.0 % |
| srs-chusan-native | io4_e2e | 574 / 999 / 1002 / 1002 | 558 / 1005 / 1015 / 1015 | 509 / 995 / 1146 / 1167 | 488 / 995 / 1006 / 1010 | 526 / 1002 / 1154 / 1234 | 497 / 998 / 1126 / 1187 |
|  | io4_read_rtt | 1 / 6 / 29 / 71 | 1 / 7 / 30 / 61 | 1 / 4 / 38 / 58 | 1 / 5 / 48 / 319 | 1 / 4 / 51 / 92 | 1 / 4 / 48 / 71 |
|  | slider_e2e | 563 / 1154 / 1564 / 1564 | 583 / 1344 / 1344 / 1344 | 506 / 1060 / 1226 / 1243 | 502 / 1030 / 1126 / 1216 | 515 / 1046 / 1234 / 1260 | 526 / 1008 / 1266 / 1282 |
|  | slider_interval | 1000 / 1655 / 1909 / 1990 | 1000 / 1649 / 2039 / 2148 | 1000 / 1174 / 1321 / 1422 | 1000 / 1146 / 1310 / 1577 | 1000 / 1144 / 1314 / 1403 | 1000 / 1156 / 1287 / 1447 |
|  | led_e2e | 63 / 172 / 263 / 263 | 72 / 328 / 452 / 452 | 28026 / 416832 / 424898 / 424898 | 37 / 73 / 220 / 220 | 128188 / 517755 / 525823 / 525823 | 39 / 218 / 341 / 341 |
|  | led delivered | 200 | 200 | 200 | 200 | 200 | 200 |
|  | led_write p50 | 7.9 | 6.9 | 6.2 | 6.2 | 7.6 | 6.4 |
|  | CPU outside the game | 3.3 % | 2.5 % | 2.1 % | 3.8 % | 2.3 % | 2.2 % |

Under load, base LED deliveries were late even at p50 in some runs (19-166 ms): once a burst queues behind a stalled thread, every write in it is late. CPU outside the game is within run-to-run noise (3 idle A/B pairs before the final runs: `srs-mai2-native` 432 vs 427 ms, `srs-chusan-native` 307 vs 333 ms).

The legacy x86 DLL (LED updates through the DLL host), loaded, trials x7, run right after the others:

| Scenario | Metric (us, p50 / p99 / p99.9 / max) | base loaded | new loaded |
|---|---|---|---|
| srs-chusan-legacy-x86 | io4_e2e | 1146 / 2259 / 2444 / 2542 | 1109 / 2239 / 2441 / 2458 |
|  | io4_read_rtt | 1 / 4 / 51 / 290 | 1 / 4 / 43 / 265 |
|  | slider_e2e | 539 / 1044 / 1275 / 1437 | 541 / 1022 / 1076 / 1150 |
|  | slider_interval | 1000 / 1218 / 1322 / 1557 | 1000 / 1163 / 1284 / 1420 |
|  | led_e2e | 77 / 258730 / 266686 / 266686 | 53 / 93 / 366 / 366 |
|  | led delivered | 200 | 200 |
|  | led_write p50 | 6.5 | 6.9 |
|  | legacy polls/s | 997.35 | 998.79 |
|  | CPU outside the game | 7.6 % | 7.5 % |

**LED delivery, summary** (game write to the consumer's callback, us):

| | idle p50 / p99 / max | loaded p50 / p99 / max |
|---|---|---|
| base (`a638ace`) | 55-63 / 172-348 / 263-2686 | 53-166 000 / 232 000-555 000 / 240 000-563 000 |
| new | 52-72 / 194-476 / 303-659 | 37-64 / 73-218 / 220-483 |
| new, legacy x86 DLL | - | 53 / 93 / 366 (base 77 / 258 730 / 266 686) |

**What holds, and what does not**

By construction:
- No thread that carries the game's I/O to srs, or a game output from srs to the plugin that consumes it, is created on that path: the write-behind sender starts with the device connection, a delivery thread when its plugin subscribes.
- Every hop of that path runs raised: the hook's write-behind sender and srs's IPC thread of the device for good, the multiplexer's worker (as before), and each delivery after it for as long as it delivers what a raised thread posted, down to the DLL host for legacy DLLs. This is decided by what a thread carries, so it holds for every device and every kind of write, and for a plugin that hands a game output on to another one.
- A thread that sets a state that answers are made from (declared forwards or feeding subscriptions) is raised from its first set.

Measured, not guaranteed: LED delivery under 16 busy threads p99 73-218 us, max 0.22-0.48 ms in the final runs (base p99 0.23-0.55 s). It rests on `THREAD_PRIORITY_HIGHEST` in a normal-priority process; what section 18 says about Windows holds here as well.

Left open:
1. A raised thread still wakes several ms late now and then under this load, srs's or any other process's (the probe: up to 11.4 ms). srs cannot do better without a real-time priority class, which section 18 ruled out with MMCSS.
2. A source that sets nothing before its first input still serves that first input at normal priority: an event-driven thread, such as the keyboard plugin's hook thread, is raised at its first set, after the input it carries. Pollers that publish their state from the start, as the legacy ones now do, are raised before.
3. Raising is inherited along the bus, so a plugin that gets updates from a thread on the game's path runs those deliveries raised, also where it only observes them (the command log after the multiplexer, say). CPU outside the game did not change measurably; a plugin that does heavy work in such a callback would now do it at `HIGHEST`.
4. Threads raised for good stay raised: a plugin's thread that once set an input, srs's IPC threads, the DLL host once a raised caller has called it.
5. The game process has one idle write-behind thread per device with a mirror, from the device connection on.
6. The 35 ms legacy sample of B (4) is not explained.
7. From section 18, item 3 (the idle timer) remains, and from section 17, items 1-2.

### 20. Pre-merge audit

An audit of the branch before merging found ten issues. All ten were real and are fixed; every fix but 7 has a test that fails without it.

| # | Finding | Outcome | Commit |
|---|---|---|---|
| 1 | A game write that srs answers itself (a HID output report, say) cleared the device's slots and their pending marks, dropped marks told meanwhile, and republished plain bytes: the next read of an answer being rebuilt got the old one without the bounded wait | Fixed. One way to bring a sink up to date, `MirrorState::sync_sink` (clear, claimed or not, the winner's answers through `MirrorEntry::publish`, which always tells pending), for a new sink, a handover, an open and the end of a write; `Device::with_mirrors` is gone. Test `a_game_write_keeps_the_answers_pending` | `69b361e` |
| 2 | The mirror hub, which keeps the mirrors of all devices alive, ran each claiming plugin's `on_mirror_event` | Fixed. The hub copies what it drains and posts it to the claiming plugin's queue (`Plugin::post`, one job per drain) and runs no plugin code. Test `a_plugin_blocked_in_its_mirror_events_holds_up_no_other_device` | `6438469`, `d8035dd` |
| 3 | `set_mirror` attached to the state before its entry existed; a change in between was dropped and the older value published | Fixed. The entry (a placeholder, for a new one) comes first; the value read when attaching counts only if not older; re-bound to another state, it forgets the old revisions. Test `a_change_while_a_mirror_is_bound_is_not_lost` (a test-only point after attaching) | `d9317ae` |
| 4 | `Subscription::feeds` counted a second edge after a fed state was dropped, and could count for a subscription that had ended | Fixed. Counted under the state's lock, as `unsubscribe` takes it back. Test `a_subscription_feeding_states_is_one_edge_until_it_ends` | `c0e5067` |
| 5 | The updater took `http://`, so anyone on the way could serve a DLL with its own hash | Fixed. `ParsedUrl::parse` takes `https://` only; plain HTTP under `#[cfg(test)]` alone (`PLAIN_HTTP`); HTTPS-to-HTTP redirects refused. In plugins.md and the `[update]` texts | `7019d09` |
| 6 | Any plugin, also a `.toml` data plugin or an `http` client, could set `srs.plugins.updatable`, whose `path` is the file that is replaced | Fixed structurally. `Srs::updatable` takes only the row of the plugin `srs` (the host); no other plugin may have that name | `71e0ffa` |
| 7 | `<plugin>.dll.tmp` / `.old` left in the plugins folder by an srs that died mid-swap were offered to loaders | Fixed. Downloads wait in `.srs-update` inside the plugins folder (same volume, not looked into for plugins); the DLL is replaced in one rename, with no `.old` | `4c63d4f` |
| 8 | With `allow_remote`, any `Host` passed, so DNS rebinding passed the origin check | Fixed. `Host` must be `localhost`, an address (a loopback one without `allow_remote`) or one of the new `[http] names` | `829c2cb` |
| 9 | HTTP connection threads were not tied to the plugin and could call into a stopped `http` | Fixed. Calls go through `Engine::enter`, which `shutdown` closes first; it waits for the calls under way and shuts the sockets down. Windows does not wake a blocked `recv` for a shutdown (checked), so a thread waiting for its client is not waited for: it leaves the plugin alone when it wakes. Test `a_connection_left_waiting_does_not_call_in_once_http_has_stopped` | `a4922ea` |
| 10 | A WebSocket read timeout mid-frame was taken as idle, which desynced the stream | Fixed. Only the first byte of a frame may time out; later, the socket closes with 1002. Test `a_frame_that_stalls_half_way_closes_the_socket` | `029827f` |

**Finding 2 and priorities.** The hub stays at normal priority (`795b270`). What it posts is not raised, but it runs on the frame parser's delivery thread, which is raised for good once it has rebuilt answers, so the records it sets (`mirror.commands`, `mux.<dev>.commands`) now reach their observers raised: section 19's open item 3, for one more observer. CPU outside the game did not change measurably (table below). A normal-priority thread now posts to a raised thread on the input path every 2 ms, and `post_marked` woke the delivery thread while holding the queue lock: woken that way, the raised thread can take the CPU from the poster and then wait for the lock until the busy threads let the poster run again. `d8035dd` wakes it after unlocking. Evidence, not proof: before it, single io4 input-to-read samples of 19-132 ms in 3 of 15 loaded runs of srs-chusan-native (two with a build running alongside); the base had one of 95 ms in 21 such runs; after it, at most 3.6 ms in 7 loaded runs.

**iobench**, `7bb14eb` (base) vs `d8035dd` (new), `srs-mai2-native` and `srs-chusan-native`, back to back in one session in the order base idle, new idle, base loaded, new loaded, new idle, base idle, new loaded, base loaded (16 busy threads). Two runs each, the plugin changes after `d8035dd` are off this path; cells p50 / p99 / p99.9 / max in us, the two runs as a range.

| Scenario | Metric | base idle | new idle | base loaded | new loaded |
|---|---|---|---|---|---|
| srs-mai2-native | io4_e2e | 480-502 / 973-1004 / 991-1004 / 991-1004 | 530-578 / 1002-1011 / 1006-1014 / 1006-1014 | 520-523 / 999 / 1000 / 1000 | 484-540 / 1006-1131 / 1273-3611 / 1273-3611 |
|  | io4_read_rtt | 1 / 9 / 44-45 / 64-69 | 1-2 / 8-12 / 59-77 / 85-196 | 1 / 7-9 / 41-51 / 50-271 | 1 / 8-9 / 46-57 / 73-100 |
|  | led_e2e | 60-67 / 117-126 / 139-326 | 67-71 / 144-201 / 154-321 | 72-74 / 105-179 / 170-370 | 75-77 / 149-151 / 187-353 |
|  | CPU outside the game | 3.7-4.1 % | 4.2-6.2 % | 2.8-2.9 % | 2.4-2.5 % |
| srs-chusan-native | io4_e2e | 528-556 / 994-996 / 1014-1174 / 1014-1174 | 493-536 / 1003-1006 / 1007-1008 / 1007-1008 | 419-550 / 981-1122 / 994-95452 / 994-95452 | 507-508 / 1000-1010 / 1120-1162 / 1120-1162 |
|  | io4_read_rtt | 1 / 8-10 / 42-44 / 55-81 | 1 / 8 / 32-50 / 51-70 | 1 / 9-10 / 38-51 / 46-62 | 1 / 8-10 / 48-52 / 56-63 |
|  | slider_e2e | 506-594 / 1058-1178 / 1184-1192 | 523-588 / 1156-1166 / 1448-1833 | 491-540 / 997-1006 / 1014-1252 | 496-559 / 1008-1020 / 1014-1031 |
|  | led_e2e | 62-71 / 156-329 / 258-380 | 62-77 / 137-156 / 260-633 | 44-49 / 82-107 / 123-198 | 46-54 / 80-117 / 240-265 |
|  | CPU outside the game | 3.3-6.9 % | 5.9-6.1 % | 5.9-9.0 % | 2.7-3.8 % |

(`led_e2e` and `slider_e2e` have 200 and 150 samples, so their p99.9 is their maximum and is given once.) No regression: the medians and p99 are within the run-to-run spread, as are the single maxima (3.6 ms new, 95 ms base).

**Left open**
1. Records of reads answered from a mirror before a game write now reach the command log through the frame parser's queue, while the write's own record is made on the IPC thread; the log may show the write first.
2. A connection thread that waits for its client goes on waiting after `http` stops, up to the read timeout (5 s for a request, a ping interval for a WebSocket), and then leaves without calling in.
3. The 95 ms base sample and the 19-132 ms samples before `d8035dd` are not located further.
