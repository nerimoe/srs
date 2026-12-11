# srs 架构说明

本文档描述 `segatools-rs` (`srs`) 当前的运行时架构、总线原语、插件生命周期（ABI v6）与配置模型。关于设计动机与历次重构脉络，见 [docs/HISTORY.md](./HISTORY.md)；插件开发接口见 [docs/plugins.md](./plugins.md)。

## 1. 进程模型与分层边界

`srs` 由两部分组成：注入目标游戏进程的轻量代理 DLL（`srs_hook.dll`），以及托管总线与全部插件的主进程（`srs.exe`）。所有游戏子进程共享同一个 `srs.exe` 实例，通过 Named Pipe IPC 通信。

```text
游戏进程 (amdaemon / game)
  │  srs_hook.dll：平台钩子 + 纯原始 Win32 I/O 代理 (COM / HID / IOCTL) + Named Pipe IPC
  ▼
srs.exe 总线 (bus)
  ├─► RawDevice 裸传输层 (纯 OS 通道：Serial / Hid / Ioctl / Net，仅支持 claim)
  │     ├─ 外部插件 claim（PluginOrder 更高，直接接管原始字节流 / IOCTL）
  │     ├─ 设备表 devices：从 [plugin.devices.*] 声明机台设备与 OS 通道映射
  │     └─ 内置模拟 emulate.*（7 个）：claim 裸设备、编解码协议帧并在自身 Service 上提供命令通道与业务抽象
  │           │  decode -> CommandChannel::dispatch_into(...) -> encode
  │           ▼
  ├─► Service CommandChannel 命令通道层 (各设备服务 io4 / nfc / led15070 / vfd / nusec / hwmon / net 的 "commands")
  │     ├─ on_command（执行前接管链，支持 Flow::Continue / Flow::Stop）
  │     │     └─ 链尾：内置硬件插件的默认命令处理器
  │     ├─ on_reply（执行后覆写链：拿到完整回复后修改字节，不破坏内置逻辑与广播）
  │     └─ channel_event 调试广播（仅在 has_subscribers() 时触发）
  │
  ▼ (由内置或外部服务提供方驱动)
Service 业务层 (全局能力服务：io4 / nfc / net / led15070 / vfd / nusec / hwmon / ...)
  ├─► State : 声明式多源状态槽（合并 / 覆盖）
  ├─► Hook  : 业务级单链拦截/接管（Flow::Continue / Flow::Stop）
  └─► Event : 三段式只读业务广播
```

内置模块与第三方插件在总线上完全平权：全部通过统一 ABI（`Host::register_transport`、`Devices::get`、`CommandChannel`、`State`、`Hook`、`Event`）协作，并受同样的启动检查约束。唯一的例外是内置 `config`：它额外把解析结果交给加载器，用于统计未使用的配置项。

## 2. 总线核心原语

内核 `bus` 不含任何具体硬件或业务特化逻辑，仅提供 **3 个正交原语**（外加一次性异步 `Input` 消息用于投币、一次性推卡等瞬时输入）：

| 原语 | 语义 | 典型用途 |
| :--- | :--- | :--- |
| **`State`** | 多源状态槽：每个插件写入独立槽位并支持 `release` 让位；读取方按字段语义做按位 OR 合并或取最高优先级活跃值 | `io4` 按钮/摇杆、`nfc` 虚拟卡片 `card`、`net` `dns_rules` |
| **`Hook`** | 单条有序链：回调返回 `Flow::Continue`（传递/改写）或 `Flow::Stop`（接管截断）；服务默认实现排在链尾 | `nfc` 的 `detect`/`emulate`/`transact`、`io4` 的 `poll`、`net` 的 `dns_resolve`、`config` 的 `get` |
| **`Event`** | 只读异步广播：统一三段式命名；仅在状态边沿或离散节点触发；发送前无锁检查 `has_subscribers()`，无订阅者零分配跳过 | `nfc.card.detected`、`io4.button.changed`、`net.dns.resolved`、`device.nfc.command` |

### 排序规则（`PluginOrder`）
- 运行时钩子与状态优先级由 `PluginOrder` 决定，与拓扑启动顺序解耦，不暴露手写数字优先级。
- 同一条 `Hook` 链内严格按 `PluginOrder` 倒序执行：外部插件永远优先于所有内置插件；多个外部插件按 `plugins/` 目录文件名顺序，后加载者先执行；内置插件天然排在链尾兜底。
- 启动时总线打印完整链条日志（如 `hook.nfc.detect -> my_reader.dll -> nfc`），便于排查执行顺序。

## 3. 设备层与服务层的协同

- **覆写单条命令回复**：在服务的 `CommandChannel` 上挂载 `on_reply`。注意 `on_command` 中返回 `Flow::Continue` 会丢弃已写入的回复，不能用来改写。内置逻辑完整执行，上层 `State` 抽象与 `Event` 广播保持正常。
- **完整接管裸设备（硬件透传）**：通过 `claim` 接管 `RawDevice` 原始字节流，或在 `on_command` 中全命令截断处理（返回 `Flow::Stop`）。
- **实机与简单抽象共存**：
  - `io4`：每帧先聚合所有 `State`（按钮 OR、摇杆覆盖、投币累加）生成栈上 64 字节 `Io4Frame`，再经 0-alloc 栈缓冲快路径执行 `Hook("poll")`。实体 IO4 钩子既可 OR 硬件按键返回 `Continue` 与键盘/手柄共存，也可覆写整帧返回 `Stop`。
  - `nfc`：`Hook("detect")` 与 `Hook("transact")` 链尾挂载内置 `SoftCardProvider`（读取 `State("card")` 并执行 `Hook("emulate")`）。实机插件有实体卡时返回 `Stop` 接管会话，无卡时返回 `Continue` 回落到软卡模拟；业务事件统一由 `nfc` 服务广播。
  - `net`：声明式规则写入 `State("dns_rules")`，动态拦截挂 `Hook("dns_resolve")`（改写后 `Continue` 或直接返回结果 `Stop`）。

## 4. 插件生命周期、依赖解析与覆盖裁决（ABI v6）

### 两阶段模型：`register` 发令牌 + `on_init` 仅认令牌

1. **登记期（`srs_plugin_register` / `Registrar`）**
   - 内置插件、外部原生 DLL（`srs_plugin::export!(register)`）以及托管加载器插件（`add_loader`）全部通过 `CRegistrar` 统一登记。
   - 插件在 `register(reg)` 中声明名称、版本、支持的游戏及服务依赖（`provides` / `uses`），并**当场拿回强类型令牌**（C ABI 中为 1-based `uint32_t` token）。
   - 插件在它 `uses` 的服务全部就绪时启动，缺少任何一个就等待，日志说明缺哪个。可有可无的服务写在 `Host::when` 里。
2. **初始化期（`on_init`）**
   - `Host` 在 `on_init` 中**禁止按字符串注册或查找服务**，只能持登记期颁发的令牌调用 `open_service` / `resolve_service`，从编译期和 ABI 层杜绝未声明的隐式依赖。
   - 插件（内置与外部一致）若声明了 `provides` 但在 `on_init` 中未实际 `open`，加载器判定初始化失败并回滚，以允许内置版回退。
   - **只有服务提供方可以创建 `state` / `hook` / `event` 槽位**；消费方查找不存在的槽位立即返回错误，不会隐式创建幽灵槽位。

### ABI 版本与故障隔离
- 插件通过导出的 `srs_plugin_abi` 声明自己的 ABI 版本（Rust SDK 与 C 头文件自动导出），加载器在调用任何插件函数之前校验，**只接受与自身完全一致的版本**；不一致时在日志中说明插件过旧还是 `srs` 过旧。任何 `#[repr(C)]` 布局或回调签名变化都必须提升版本，由 `abi.rs` 中的测试守护（同时校验与 C 头文件的字段顺序一致）。
- SDK 在每个回调边界捕获 panic：`on_init` 中的 panic 等同于初始化失败并回滚；其余回调记录一次日志后按 `Flow::Continue` 处理，裸设备回调则返回错误。C 插件的崩溃无法隔离。

### 停止与副作用归属
- 插件经句柄留下的一切（服务、`State` 值、`Hook`、订阅、设备接管、裸传输、加载器）都记在它名下。停止时依次：先停依赖它的插件 → 拒绝新的调用并撤销全部注册 → 等正在执行的回调返回（最多 5 秒）→ 按相反顺序执行 `on_stop`、结束 `Host::spawn` 的线程并释放回调 → 句柄失效。
- 初始化失败与 `srs` 退出走同一条路径。实现见 `bus::Plugin::stop` 与 `plugins::instances`。
- 游戏打开的设备通道与插件无关：每次请求现查当前接管者。
- 配置下发、多实例与热更新等后续计划见 [插件生命周期草案](./design/plugin-lifecycle.md)。

### 响应式依赖
由 `plugins::instances` 决定谁该运行：每当有变化，就重复"挑一个该启动或该让位的"直到稳定。
- 服务消失或换了提供者，使用它的插件随之停止，条件恢复后重新启动；`Host::when` 里的部分只影响它自己。
- 同一服务有多个提供者时，`PluginOrder` 最高的运行，其余候补；它停止或失败时自动接手。开机时低优先级的先等高优先级的出结果，避免来回切换。
- 替换自己所依赖的服务、相互等待等情况不会反复切换，只会停在等待状态。
- 内置 `config` 运行时监视 `srs.toml`：`[plugin.<name>]` 有变化的插件重新启动，`enable` 即时生效。补写默认值不算变化。
- 设备换手期间，写入与 IOCTL 最多等 500 毫秒；新的接管者会补收到一次 `on_open`。

### 服务覆盖与槽位缺失裁决
- 当外部插件 `custom_nfc` 与内置 `nfc` 同时声明 `provides = ["nfc"]` 时，`custom_nfc` 整块覆盖内置 `nfc`（内置版不启动）；仅当 `custom_nfc` 初始化失败并回滚时，内置版作为 fallback 启动。
- 若第三个插件依赖内置 `nfc` 独有的私有槽位 `stateA`，则**仅停用第三个插件自身**并精确报错提示如何在 `srs.toml` 中禁用 `custom_nfc`，绝不反向停用用户显式安装的主驱动。

## 5. 单轮平铺拓扑与内置插件组成

所有内置插件与外部 DLL 在同一轮 `start_in_order` 拓扑中平权调度，任一插件初始化失败均可独立 `remove_plugin` 回滚：

| 插件 / 服务 | 依赖 | 职责 |
| :--- | :--- | :--- |
| **`auto`** | `provides = ["auto"]` | 检测游戏目录并生成/无损补全 `srs.toml`；通过 `Hook("record_default")` / `Hook("flush_defaults")` 收集所有插件在 `Service("config")` 中未命中的非隐藏默认值并写回配置 |
| **`config`** | `provides = ["config"]`, `uses = ["auto"]` | 读取 `srs.toml` 并通过 `Service("config")` 的 `Hook("get")` / `Hook("keys")` 提供键值查询与枚举；外部插件可挂钩覆盖单项或整体替换配置源 |
| **`devices`** | `provides = ["devices"]`, `uses = ["config"]` | 按 `[plugin.devices.*]` 声明机台设备与 OS 通道映射（`serial` / `hid` / `ioctl` / `net`）；通过 `Host::register_transport` 注册裸传输；仅被 `claim` 的设备才通知 `hook` 拦截，其余直通真实硬件 |
| **`launch`** | `provides = ["launch"]`, `uses = ["config"]` | 只读生命周期事件服务，广播 `launch.config.resolved`、`launch.process.started`、`launch.process.exited` |
| **`emulate.*`（7 个）** | `provides = ["<dev>"]`, `uses = ["config", "devices"]` | 独立的 `io4`、`nfc`、`net`、`led15070`、`vfd`、`nusec`、`hwmon` 模拟插件，各自 `claim` 裸传输、在自身服务导出 `"commands"` `CommandChannel`、管理 `[plugin.emulate.<dev>.*]` 配置并提供业务抽象 |
| **`game.*`（4 个）** | `provides = ["<game>"]`, `uses = ["config", "io4"]` | `game.mai2`、`game.mu3`、`game.chusan`、`game.chuni`，提供机种按键/摇杆语义映射与默认键位 |
| **游戏与兼容插件** | 按需声明 | `mai2`、`mu3`、`chusan`、`chuni` 等游戏适配插件，以及加载传统 `aimeio.dll` / `mai2io.dll` 的 `legacy` 插件 |

### 配置命名空间与默认捕获
- 顶层保留平台与启动段，所有内置与外部插件统一使用 `[plugin.<name>]`（如 `[plugin.auto]`、`[plugin.devices.*]`、`[plugin.emulate.*]`、`[plugin.game.*]`），支持点号命名空间 `enable` 级联覆盖。
- `Service("config")` 是唯一的配置来源：插件全部启动后，`srs.exe` 对其做一次快照，并在 IPC 握手时下发给各游戏进程内的 `srs_hook.dll`，后者不再自行读取 `srs.toml`。
- 配置值类型不符时使用默认值，并在日志中指出该键。
- 插件通过 `Service("config")` 读取配置时，未命中的默认值会自动上报给 `auto` 并在启动收尾阶段无损补写进 `srs.toml`；不希望写入文件的内部/兼容键由插件调用 `Config::hidden()` 跳过捕获。

## 6. 全项目事件命名规范与性能红线

事件统一采用三段式 **`<域>.<对象>.<动词过去式>`**：

| 服务 / 域 | 事件名 | 触发时机与载荷 |
| :--- | :--- | :--- |
| `nfc` | `nfc.polling.changed` | `START_POLLING` (`1`) / `STOP_POLLING` (`0`) |
| `nfc` | `nfc.card.detected` | 边沿触发：卡片出现或更换 (`CardEvent`) |
| `nfc` | `nfc.card.read` | 每次 `CARD_DETECT` 向游戏返回卡片 (`CardEvent`) |
| `nfc` | `nfc.card.removed` | 边沿触发：卡片离开读卡器 |
| `nfc` | `nfc.led.changed` | RGB 灯光变更 (`r, g, b`) |
| `nfc` | `nfc.led.thinca` | 原始 `0x82` Thinca 灯光载荷 |
| `nfc` | `nfc.mode.normal` | 收到 `TO_NORMAL_MODE` (`0x62`) |
| `io4` | `io4.button.changed` | 边沿触发：开关位图变化 (`[u16; 2]` LE) |
| `io4` | `io4.coin.inserted` | 投币计数增加 (`chute: u8, added: u16, total: u16`) |
| `io4` | `io4.gpio.changed` | OUT 报告 `0x04` GPIO 载荷 |
| `io4` | `io4.pwm.changed` | OUT 报告 `0x05` PWM 载荷 |
| `io4` | `io4.unique.changed` | OUT 报告 `0x41` Unique 载荷 |
| `led15070` | `led15070.fet.updated` / `led15070.dc.updated` / `led15070.gs.updated` | 灯光板更新 |
| `vfd` | `vfd.state.changed` / `vfd.text.written` / `vfd.image.drawn` | VFD 显示更新 |
| `nusec` | `nusec.play_count.added` | 游玩次数增加 |
| `net` | `net.dns.resolved` / `net.netenv.queried` | DNS 解析结果与虚拟局域网参数查询 |
| `launch` | `launch.config.resolved` / `launch.process.started` / `launch.process.exited` | 配置解析完成与子进程启动/退出 |
| `device` | `device.<kind>.command` | 原始命令与回复快照（仅在有订阅者时构造与广播） |

**性能红线**：
1. 禁止对高频无变化轮询帧（如 1000Hz 空 `io4` poll）无条件广播，仅广播状态边沿变化。
2. 所有广播点在构造载荷前先检查 `has_subscribers()`（无锁原子计数），0 订阅者时零分配跳过。
3. C ABI (`include/srs_plugin.h`) 与 Rust SDK (`crates/srs-plugin`) 暴露对等的原语与载荷布局，载荷格式见 [docs/plugins.md](./plugins.md#payloads)。
