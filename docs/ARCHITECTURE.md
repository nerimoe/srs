# srs 插件系统设计意图与架构说明

本文档记录 `segatools-rs` (`srs`) 插件系统的最终设计意图、核心原语、层级边界与冲突裁决规则。

## 1. 设计目标与问题来源

本架构围绕以下 7 条核心需求收口而成：

1. **`io4` 多源合并与替换**：多个输入源（键盘、手柄、网络、实体 IO4）同时写入按钮/投币时必须无冲突合并（按位 OR / 累加），而模拟量/摇杆等不可合并数据按确定性顺序覆盖并在释放后自动让位。
2. **读卡器简单抽象与流程化协议共存**：为 NFC 读卡器提供极简的声明式刷卡抽象（`State("card")`），同时允许实体读卡器接管底层流程化协议（`detect` / `transact`）而不破坏上层的简单输入抽象与事件广播。
3. **架构级统一，禁止模块特化补丁**：以上两个问题必须由同一套通用总线原语自然解决，内核 `bus` 中不写任何 `io4`、`nfc`、`net` 特化逻辑。
4. **未来模块可替换、可注入**：未来的网络（`net`）等模块同样作为普通服务挂在总线上，支持局部拦截改写或整块替换。
5. **插件完整接管设备**：支持硬件透传或整块替换内置设备实现。
6. **插件覆写单条设备命令的回复**：支持仅修改某条协议指令的回复字节，且**不破坏**内置实现的简单抽象与业务事件广播。
7. **全项目精准命名事件广播**：所有离散状态变化与协议节点均产生统一命名的广播，同时守住高频热路径（如 1000Hz `io4` 轮询）的零分配性能红线。

## 2. 反过度设计原则：极简三原语

`srs` 是随游戏进程启动与退出的低延迟运行时，而非长期运行的 JS 热重载容器。因此总线内核刻意做减法，**不引入**四阶段钩子（`Pre/Replace/Default/Post`）、手写数字优先级、`Effect` 热卸载回滚账本或复杂冲突策略状态机。

内核 `bus` 仅提供 **3 个正交原语**（外加一次性异步 `Input` 消息用于投币/一次性推卡）：

| 原语 | 语义 | 典型用途 |
| :--- | :--- | :--- |
| **`State`** | 多源状态槽：每个插件写入自己的独立槽位，支持 `release` 让位；读取方按字段语义做 OR 合并或取最新活跃值 | `io4` 按钮/摇杆、`nfc` 虚拟卡片 `card` |
| **`Hook`** | **单条有序链**，回调仅返回 `Flow::Continue`（传递/改写）或 `Flow::Stop`（接管截断）；服务自带的默认实现排在链尾 | `nfc` 的 `detect`/`emulate`/`transact`、`io4` 的 `poll`、未来的 `net.request` |
| **`Event`** | 只读异步广播：统一三段式命名；仅在状态变化或离散节点触发；发送前检查 `has_subscribers()`，无订阅者零开销跳过 | `nfc.card.detected`、`nfc.led.changed`、`io4.button.changed`、`device.nfc.command` |

### 钩子排序规则
- **无手写数字优先级**：插件代码不能自报优先级数字，避免互相攀比。
- 同一条 `Hook` 链内：严格按 `PluginOrder` 倒序执行——外部插件永远排在所有内置插件之前（多个外部插件按 `plugins/` 目录文件顺序，后加载者先执行），内置插件天然排在链尾兜底，且不受拓扑启动顺序影响。
- 启动时总线打印完整链条日志（如 `hook.nfc.detect -> hinata_srs.dll -> builtin`），让用户一眼看清执行顺序。

## 3. 两层边界：`Device` 层与 `Service` 层

不存在额外的“Shell 层”。内置模块（`builtin::nfc`、`builtin::io4`、`builtin::led15070` 等）在总线上与第三方插件完全平权，只承担两头衔接：往下给 `Device` 挂 1 个默认命令处理器，往上提供一个全局 `Service`。

```text
游戏进程 (amdaemon / game)
  │  srs_hook.dll 纯原始 Win32 I/O 代理 (COM/HID/IOCTL) + Named Pipe IPC
  ▼
srs.exe 总线
  ├─► RawDevice 认领层 (claim)
  │     ├─ 外部插件 claim (PluginOrder 更高，自动接管原始字节流/IOCTL 透传)
  │     └─ 内置 emulate 插件默认 claim：协议帧编解码 (nfc / led15070 / vfd / io4)
  │           │  decode -> device.dispatch(opcode, cmd) -> encode
  │           ▼
  ├─► Device 命令层
  │     ├─ on_command (执行前接管链，支持 Flow::Continue)
  │     │     └─ 链尾：内置插件 (nfc / io4 / led15070 / vfd) 的默认命令处理器
  │     ├─ on_reply (执行后覆写链：拿到完整回复后修改字节，不破坏内置状态与广播)
  │     └─ device.<kind>.command 调试广播 (仅在 has_subscribers() 时触发)
  │
  ▼ (由内置插件驱动)
Service 层 (全局能力服务：nfc / io4 / net / ...)
  ├─► State : 声明式多源简单输入 (合并 / 覆盖)
  ├─► Hook  : 业务级单链拦截/接管 (Flow::Continue / Flow::Stop)
  └─► Event : 精准命名的三段式业务广播
```

### 简单抽象与钩子注入的协同规则

- **覆写单条命令回复** → 挂 `Device` 的 `on_reply`（或在 `on_command` 中先 `Flow::Continue` 再改 `cmd.out`）。内置逻辑先完整跑完，简单 `State` 抽象与所有 `Event` 广播 100% 正常生效。
- **完整接管裸设备（硬件透传）** → 挂 `Device` 的 `on_command` 全命令直接处理（不调 `fallback`），或 `claim_device` 接管原始字节流。此时有意绕过内置模拟，但 `Device` 自身仍可发出 `device.<kind>.command` 广播。
- **实机接入且保留简单抽象**：
  - `io4`：每一帧先聚合所有简单 `State`（按钮 OR、摇杆覆盖、投币累加）生成栈上 64 字节 `Io4Frame`，再通过 **0-alloc 栈缓冲快路径**跑 `io4` 的 `Hook("poll")`。实体 IO4 钩子可直接 OR 硬件按键返回 `Continue`（与键盘共存），也可覆写整个帧后返回 `Stop`。
  - `nfc`：`Hook("detect")` 与 `Hook("transact")` 链尾挂着内置 `SoftCardProvider`（读取 `State("card")` 并执行 `Hook("emulate")`）。实机插件有实体卡时返回 `Stop` 接管本次会话，无卡时返回 `Continue` 自动落回软卡模拟；无论谁提供卡片，`nfc.card.detected` / `nfc.card.read` / `nfc.led.changed` 均由 `builtin::nfc` 统一广播。
  - `net`（未来）：简单规则（改 Host / 加 Header）在 `Hook("request")` 前段改写后返回 `Continue`，离线私服/自定义传输层直接填充响应返回 `Stop`。

## 4. 依赖解析与冲突裁决（Fail-Fast）

### 两阶段校验（`register` 发令牌 + `on_init` 仅认令牌，ABI v4）
1. **登记期（`srs_plugin_register` / `Registrar`，单一事实源 + DAG 拓扑排序）**：
   - 内置插件、外部 DLL（`srs_plugin::export!(register)`）与托管加载器插件全部统一通过 `register(reg)` 声明名称、版本、游戏列表及服务依赖（`provides` / `uses` / `optional`），并**当场拿回强类型令牌**（C ABI 中为 1-based `uint32_t` token）。
   - 加载器按 `provides -> uses / optional` 拓扑排序，确保服务提供方的 `on_init` 严格先于消费方执行；若某插件 `uses` 的服务没有任何插件提供，**加载期直接拒绝启动**。
2. **`on_init` 期（令牌强隔离 + 槽位严格查找）**：
   - `Host` 在 `on_init` 阶段**彻底禁止按字符串注册或导入服务**，只能通过 `register` 发出的令牌调用 `open_service` / `resolve_service`，从 API 和 ABI 层面杜绝“用了服务却忘声明”的隐式依赖。
   - 外部插件若声明了 `provides` 却在 `on_init` 中未实际打开该服务，加载器直接判定失败并回滚以允许内置版回退。
   - **只有服务提供方可以创建 `state` / `hook` / `event` 槽位**；消费方查找不存在的槽位必须立即返回 `Err`，严禁自动创建幽灵槽位。

### 服务覆盖与槽位缺失裁决
当外部插件 `custom_nfc` 与 `builtin::nfc` 同时声明 `provides: ["nfc"]` 时：
- `custom_nfc` 整块覆盖 `builtin::nfc`（`builtin::nfc` 不启动，不搞双实现缝合）。
- 若第三个插件依赖 `"nfc"` 上只有 `builtin::nfc` 才有的私有状态 `stateA`，则**停用第三个插件自身**，并在日志中精确报告：
  `Plugins: <file>: service 'nfc' (provided by 'custom_nfc') has no state 'stateA' — if you need builtin, disable 'custom_nfc' in srs.toml`。
- **绝不**为了迁就第三个插件而自动停用 `custom_nfc` 退回 `builtin::nfc`——防止边缘插件“政变”顶掉用户显式安装的主驱动或离线网络屏蔽插件，把覆盖权明确留给 `srs.toml`。

## 5. 全项目事件命名规范与性能红线

所有服务事件统一采用三段式 **`<域>.<对象>.<动词过去式>`**：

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
1. 禁止对 1000Hz 无变化轮询帧（如空 `io4` poll）无条件广播，只广播状态边沿变化。
2. 所有广播点在构造载荷前先检查 `has_subscribers()`（原子计数，无锁），0 订阅者时零分配跳过。
3. 跨语言 C ABI (`include/srs_plugin.h`) 与 Rust SDK (`crates/srs-plugin`) 同步暴露全部原语与载荷布局，保证 C/C++/Zig/Rust 平权。

## 6. 单轮平铺拓扑与全插件化启动（`auto` / `config` / `emulate` / 独立内置插件）

所有内置模块与外部 DLL 全部平铺在同一轮 `start_in_order` 拓扑中，不存在两阶段启动特判或 `builtin` 共享总句柄：

- **`auto`**（`provides = ["auto"]`，配置节 `[plugin.auto]`）：负责在 `config` 加载前检测游戏目录并生成/无损补全 `srs.toml`，同时通过 `Hook("record_default")` / `Hook("flush_defaults")` 统一收集所有内置与外部插件在 `Service("config")` 中未命中的非隐藏默认键值（不希望自动生成的键由插件自行标记 `.hidden()`），并在启动收尾阶段无损补写回 `srs.toml`；外部插件声明 `provides = ["auto"]` 可完整替换。
- **`config`**（`provides = ["config"]`，`optional = ["auto"]`）：默认读取 `srs.toml` 并通过 `Service("config")` 的 `Hook("get")` 提供配置查询；外部插件可挂 `Hook("get")` 覆盖单个配置项，或声明 `provides = ["config"]` 完整替换配置解析器/来源（如 INI/JSON/远端配置）。
- **`emulate`**（`provides = ["emulate"]`，`uses = ["config"]`，配置节 `[plugin.emulate.*]`）：按配置向总线注册启用的虚拟硬件 `Device`（端口、波特率、开关），并通过 `claim` 以内置 `RawDevice` 身份在 `srs.exe` 内运行 `nfc`/`led15070`/`vfd`/`io4` 协议帧编解码（`srs_hook.dll` 仅作为纯原始 Win32 I/O 代理；外部插件 `claim` 同设备时按 `PluginOrder` 自动胜出）。
- **`launch`**（`provides = ["launch"]`，`uses = ["config"]`）：纯只读生命周期事件服务，广播 `launch.config.resolved` / `launch.process.started` / `launch.process.exited`。
- **7 个独立内置硬件插件**（`io4`、`nfc`、`net`、`led15070`、`vfd`、`nusec`、`hwmon`，`uses = ["config", "emulate"]`，配置节扁平化为 `[plugin.io4.*]`、`[plugin.nfc.*]` 等）、游戏插件（`maimai`、`ongeki`、`chunithm`）、`legacy` 及所有外部插件全部平权参与同一拓扑；任一插件初始化失败均独立 `remove_plugin` 回滚。
