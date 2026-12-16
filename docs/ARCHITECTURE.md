# srs 架构说明

本文档描述 `segatools-rs` (`srs`) 当前的运行时架构、总线原语、插件生命周期（ABI 1）与配置模型。关于设计动机与历次重构脉络，见 [docs/HISTORY.md](./HISTORY.md)；插件开发接口见 [docs/plugins.md](./plugins.md)。

## 1. 进程模型与分层边界

`srs` 由两部分组成：注入目标游戏进程的轻量代理 DLL（`srs_hook.dll`），以及托管总线与全部插件的主进程（`srs.exe`）。`srs.exe` 内嵌 x64 和 x86 两份 hook，按游戏进程的位数注入对应的一份，所以同一个 `srs.exe` 能同时带 x64 的 amdaemon 和 x86 的中二本体；插件始终跑在 x64 的 `srs.exe` 里，与游戏位数无关。所有游戏子进程共享同一个 `srs.exe` 实例，通过 Named Pipe IPC 通信。

```text
游戏进程 (amdaemon / game)
  │  srs_hook.dll：平台钩子 + 纯原始 Win32 I/O 代理 (COM / HID / IOCTL) + Named Pipe IPC
  ▼
srs.exe 总线 (bus)，以下每一行都是平级的插件，彼此只通过服务相连
  │
  ├─ devices          声明机台有哪些设备，以及它们在 Windows 里的样子
  │     │ 独占
  ├─ frame.<设备>     帧解析：字节 ↔ 命令。懂怎么说话，不懂命令的含义
  │     │ 独占
  ├─ mux.<设备>       复用器：一条命令分给多个处理器，收回一个回复。不认识任何设备
  │     │ 共享
  ├─ emulate.<设备>   内置处理器，同时以服务 <设备> 提供简单抽象（State / Hook / Event）
  ├─ 外部处理器       与 emulate 平级，接口完全相同
  │     │
  └─ 其余插件         只使用简单抽象，例如按下按钮、放一张卡
```

内建模块与第三方插件在总线上完全平权：全部通过统一 ABI（`Ctx::register_transport`、`device::Devices::get`、`State`、`Hook`、`Event`）协作，并受同样的启动检查约束。配置由内核解析，不属于任何插件。

## 2. 总线核心原语与拓扑模型

内核 `bus` 保持完全的语义无关，只围绕 **Member / Ref / Connection / Value** 四要素组织服务成员，并提供状态、事件与钩子三种原语：

1. **`Member`**（`State` / `Event` / `Hook`）：挂载在服务的 `Interface` 上，可附带由服务提供方写入的不透明描述字节（`descriptor`）；总线原样存储与返回，不解析其内容。SDK 使用紧凑二进制 `Control`（`SRSC\x01`）在描述字节中编码控件类型（`Button` / `Pressure` / `Axis` / `Analog` / `Pulse`）、可见层级（`Normal` / `Advanced` / `Hidden`）、分组、排序与多语言文本。
2. **`Ref`**：把本服务的 `State` 或 `Event` 成员指向另一个服务的同类成员（替代旧的 `Mapped` / 回调转发），可由创建者附带可选的双向 `RefCodec`（写/发布时 `encode`，读/订阅时 `decode`；仅 `encode` 时为只写引用，通过它读取无返回值、订阅无消息且图谱标记 `readable = false`；`decode` 返回 `None` 时丢弃该条消息）。通过 `Ref` 写入或发布始终保留原始调用方身份、优先级与连接标签，没有中间转发跳。
3. **`Connection`**：插件通过 `Interface::writer(member, label)` 或 `Interface::publisher(member, label)` 获取句柄时登记在总线上，记录 `(plugin, via service.member, label)`。`State` 按 `Connection` 存储行（同一插件的不同连接如按键 `"W"` 与 `"Up"` 互不覆盖；先按 `PluginOrder`、同插件按创建顺序倒序）。丢弃带标签的连接句柄即自动撤回行与连接记录。`Interface::state(member)` / `Interface::event(member)` 则是插件自己在该成员上的句柄：多次获取都是同一个句柄，首次写入或发布时才登记连接（只读状态或只订阅事件不会成为写入/发布方），直到 `release()`（状态）或插件停止。插件或 `when` 作用域停止时全部清理。
4. **`Value`**：按连接存储的当前值，读出时可同时获得源插件 ID、连接 ID 与连接标签。

| 原语 | 语义 | 典型用途 |
| :--- | :--- | :--- |
| **`State`** | 按连接的多源状态槽：支持 `release` 让位与关闭句柄自动清理；读取方按语义做 OR 合并、取最大压力、或取最高优先级/最新改变值 | `io4` 开关/摇杆、`nfc` `card`/`scan`、`net` `dns_rules`、`devices` `declare` |
| **`Event`** | 异步一次性消息通道：任何人可发布（`publish` 返回投递到的订阅者数量）、任何人可订阅（接收 `(sender, label, data)`），支持所有者直接处理（`Export::on`）、`Ref` 转发/编解码与发布者连接追踪；发送前无锁检查 `has_subscribers()`，无订阅者零分配跳过 | `nfc.card.detected`、`io4.button.changed`、`io4` `coin`、各游戏转发的 `coin`、`srs` `exit`、`mux` `snapshot` |
| **`Hook`** | 单条有序链：返回 `Flow::Continue`（传递/改写）或 `Flow::Stop`（接管截断）；服务默认实现排在链尾。`Export::hook` / `exclusive_hook` 返回拥有调用与摘除权的 `Hook`，`Interface::hook` 返回只读的 `HookRef` | `mux.<设备>` `command`、`nfc` `emulate`、`io4` `poll`、`net` `dns_resolve` |

总线提供完整图谱枚举（服务、成员、引用边、描述字节、活跃连接）和 `topology_wait_changed` 变更通知；SDK 将其封装为只读 `Ctx::graph()`（`Graph`）。

### 排序规则（`PluginOrder`）
- 运行时钩子与状态优先级由 `PluginOrder` 决定，与拓扑启动顺序解耦，不暴露手写数字优先级。
- 同一条 `Hook` 链内严格按 `PluginOrder` 倒序执行：外部插件永远优先于所有内置插件；多个外部插件按 `srs_plugins` 目录文件名顺序，后加载者先执行；内置插件天然排在链尾兜底。
- 启动时总线打印完整链条日志（如 `hook.mux.nfc.command -> my_reader.dll -> emulate.nfc`），便于排查执行顺序。

## 3. 设备的四层与接管

### 每层的输出只有一个主人
设备和“独占 `Hook`”（`Export::exclusive_hook`）同一时刻只属于 `PluginOrder` 最高的申请者。申请的东西一样都没得到的插件会停下待命，依赖它的插件随之停止；占用者停止或归还（`Device::release`）后依次恢复。只有复用器把一份命令变成多份。

| 想做什么 | 接到哪里 | 结果 |
| :--- | :--- | :--- |
| 放一张卡、按一个按钮 | `emulate.*` 的服务 | 互不影响 |
| 回答一部分命令，或只改某条回复 | `mux.<设备>` | 与内置处理器并存 |
| 独自回答全部命令 | `frame.<设备>` | 复用器及其上的插件停止 |
| 自己解析字节，或直通真实硬件 | `devices` | 帧解析及其上的插件停止 |

替换者若同时提供被替换的服务（`provides = ["frame.nfc"]`、`["mux.nfc"]` 等），依赖这个服务的插件会自动恢复。帧解析与复用器的约定在 SDK 的 `command` 模块里：`Dispatcher` 是帧解析一侧，`Commands::claim` 独占全部命令，`Handlers` 是复用器一侧，`serve_mux` 是复用器本身。

### 复用器的规则
- **回复与传递是两回事**：`Flow::Stop` 表示到此为止；先回复再 `Flow::Continue` 表示“后面的也看看，有更好的答案就用它的”；什么都没做就 `Continue` 表示与自己无关。
- **接管**（`Request::hold`）：之后的命令先问接管者，直到它放手、别人接管、设备重新打开或插件停止。连续的流程因此不会中途被别人插进来，无论优先级多高。
- **没人回答就是错误**：由帧解析按自己的协议告诉游戏，不会假装成功。
- **游戏不应察觉插件来去，也不应被单个慢插件拖垮**：游戏在设备 2 秒没有回应后就可能放弃它，而且之后恢复了也没用。所以有插件正在启停时命令会等待；没人回答或处理器卡死（1.5 秒）时，重复处理器用 `Request::keep` 标记过的上一个回复，即设备空闲时的样子（没有卡、没有按钮按下）。
- **慢调用点名与卡死隔离**：`Hook` 层会为每次非独占回调计时，超过 50 ms 时按插件名和钩子名告警（限频）。若 `mux` 内的处理器卡住超过 1.5 秒，复用器会立刻将该插件从 `Hook` 摘除、清理它持有的 `hold`，并启用新的工作线程继续服务，同设备的内置模拟和其他正常插件不受阻塞；宿主同时在后台隔离该插件（若随后返回则标记为 `Failed`、一直不返则标记为 `Stuck`），直到改配置或热重载 DLL 时才重启。处理器在复用器自己的线程上运行，卡死的不会拖住游戏。

### 简单抽象与共享内存快照（`Device::set_snapshot`）
属于 `emulate.*` 自己，其他层都不知道它的存在：
- `io4`：同时支持按位开关（`switch.<group>.<bit>`）与整字开关掩码（`switches` / `games::ButtonMask`，单次原子更新不撕裂），并与 `active_low` 异或；摇杆等不能合并的值采用**最后变化**的那个，重复写入相同的值不算变化。生成 64 字节 `Io4Frame` 后再执行 `Hook("poll")`。
- **四层设备快照通道**：`Device` 与 IPC 携带通用的 `set_snapshot`（SeqLock 共享内存页，含心跳保活与写入代次检查），对内置与外部插件 100% 平权：`emulate` 通过 `Handlers::snapshot_publisher`（结合 `Export::change_seq` / `wait_changed`）在输入变更时经 `mux` → `frame` → `Device::set_snapshot` 发布快照；一旦 `io4.poll` 有钩子、`mux` 存在非单一命令处理器（`HookRef::len() != 1`）、`reply` 钩子、`on_done` 订阅者、`holder` 接管或开启 `SRS_LOG_COMMANDS=1`，缓存会立即退化并透传每次实时读取；设备切换持有者或撤回认领时 `Device` 在 0 ms 内清空旧快照。
- `nfc`：`State("card")` 或 `card_file` 给出一张卡，经 `Hook("emulate")` 改写后模拟成完整的卡。因此提供改写的插件对所有只给卡号的插件都有效。
- `net`：声明式规则写入 `State("dns_rules")`，动态拦截挂 `Hook("dns_resolve")`（改写后 `Continue` 或直接返回结果 `Stop`）。

## 4. 插件生命周期、依赖解析与覆盖裁决（ABI 1）

### 登记与启动

1. **登记（`srs_plugin_register`）**：内置插件、外部 DLL 与加载器插件产出的插件都经 `CRegistrar` 说明自己：名称、版本、支持的游戏、提供与使用的服务、设置项（键、类型、默认值、注释）、是否常驻。Rust 插件只需实现 `Plugin` trait，SDK 据此登记。
2. **启动**：插件在它 `Uses` 的服务全部就绪时启动，缺少任何一个就等待，日志说明缺哪个。宿主把检查过的设置和服务直接传入 `start`。可有可无的服务写在 `Ctx::when` 里。
   - 只能打开或取得登记过的服务，否则报错。声明提供却没有打开的，视为启动失败。
   - **只有服务提供方可以创建 `state` / `hook` / `event` 槽位**；消费方查找不存在的槽位立即返回错误。创建 `hook` 返回的 `Hook`（C ABI 为 `srs_hook *`）与消费端 `HookRef`（`srs_hook_ref *`）类型分离，在编译期即约束只有创建者能运行或摘除 `Hook`（底层 C ABI 仍保留运行时校验以防强转）。

### ABI 版本与故障隔离
- 插件通过导出的 `srs_plugin_abi` 声明自己的 ABI 版本（Rust SDK 与 C 头文件自动导出），加载器在调用任何插件函数之前校验，**只接受与自身完全一致的版本**；不一致时在日志中说明插件过旧还是 `srs` 过旧。任何 `#[repr(C)]` 布局或回调签名变化都必须提升版本，由 `abi.rs` 中的测试守护（同时校验与 C 头文件的字段顺序一致）。
- SDK 在每个回调边界捕获 panic：`start` 中的 panic 等同于初始化失败并回滚；其余回调记录一次日志后按 `Flow::Continue` 处理，裸设备回调则返回错误。C 插件的崩溃无法隔离。

### 停止与副作用归属
- 插件经句柄留下的一切（服务、`State` 值、`Hook`、订阅、设备接管、裸传输、加载器）都记在它名下。停止时依次：先停依赖它的插件 → 拒绝新的调用并撤销全部注册 → 等正在执行的回调返回（最多 5 秒）→ 按相反顺序执行 `on_stop`、结束 `Ctx::spawn` 的线程并释放回调 → 句柄失效。
- 初始化失败与 `srs` 退出走同一条路径。实现见 `bus::Plugin::stop` 与 `plugins::instances`。
- 游戏打开的设备通道与插件无关：每次请求现查当前接管者。
- 热更新等后续计划见 [插件生命周期草案](./design/plugin-lifecycle.md)。

### 响应式依赖
由 `plugins::instances` 决定谁该运行：每当有变化，就重复"挑一个该启动或该让位的"直到稳定。
- 服务消失或换了提供者，使用它的插件随之停止，条件恢复后重新启动；`Ctx::when` 里的部分只影响它自己。
- 同一服务有多个提供者时，`PluginOrder` 最高的运行，其余候补；它停止或失败时自动接手。开机时低优先级的先等高优先级的出结果，避免来回切换。
- 替换自己所依赖的服务、相互等待等情况不会反复切换，只会停在等待状态。
- 设备换手期间，写入与 IOCTL 最多等 1.5 秒；新的接管者会补收到一次 `on_open`。

### 服务覆盖与槽位缺失裁决
- 当外部插件 `custom_nfc` 与内置 `nfc` 同时声明 `provides = ["nfc"]` 时，`custom_nfc` 整块覆盖内置 `nfc`（内置版不启动）；仅当 `custom_nfc` 初始化失败并回滚时，内置版作为 fallback 启动。
- 若第三个插件依赖内置 `nfc` 独有的私有槽位 `stateA`，则**仅停用第三个插件自身**并精确报错提示如何在 `srs.toml` 中禁用 `custom_nfc`，绝不反向停用用户显式安装的主驱动。

## 5. 单轮平铺拓扑与内置插件组成

所有内置插件与外部 DLL 在同一轮 `start_in_order` 拓扑中平权调度，任一插件初始化失败均可独立 `remove_plugin` 回滚：

| 插件 / 服务 | 依赖 | 职责 |
| :--- | :--- | :--- |
| **`srs`** | `provides = ["srs"]` | 内核对插件的出口：配置路径、命令行、hook DLL 路径（`hooks`，x64 与 x86 各一）、调试开关、配置语言（`State`），`exit` 事件，`srs.hook.ready`、`srs.settings.declared` 事件；`dipsw.1`..`dipsw.8` 状态（机台的 DIP 开关，由插件设置，hook 握手时读）；`handshake` 钩子，游戏进程连上、拿到设备和设置之前运行 |
| **`auto`** | `provides = ["auto"]`, `uses = ["srs"]` | 识别游戏目录。找到的游戏（带参数）写进 `launch` 的状态 `game`，amdaemon 的位置写进 `amdaemon` 的状态 `path`；只往文件里写游戏与平台 ID、vfs 目录和 `segatools.ini` 里玩家的设置；每次启动收到 `srs.settings.declared` 时都按声明把整个文件重写一遍：顺序与多语言说明来自声明，值保留用户写的，缺的补默认值；没有运行中插件声明的项及其注释、文件开头用户自己的注释都原样保留；有读不懂的内容时不动文件 |
| **`devices`** | `provides = ["devices"]`, `uses = ["srs"]` | 设备由插件经状态 `declare` 声明（`device::Devices::declare`，每行 `<id> serial <口> <速率> [throttled]` / `hid` / `ioctl` / `net` / `off`），同一设备取最后加载的插件的；每台机台都有的 io4、读卡器、VFD、keychip、hwmon、网络是它自己声明的。玩家只能写 `[devices.<id>] enable = false`，表示接了真设备、srs 别管。游戏握手时（`srs` 的 `handshake`）按当时的声明注册裸传输，插件可以在声明之前就 `claim`；仅被 `claim` 的设备才通知 `hook` 拦截，其余直通真实硬件 |
| **`launch`** | `provides = ["launch"]`, `uses = ["srs"]`，`amdaemon` 可有可无 | 按命令行或 `[launch]` 启动 daemon 与游戏、注入 hook（进程注入本身在 `winhook::inject`，x64 / x86 都由它处理）、游戏结束时让 srs 退出；`game` 留空时用状态 `game`（`auto` 找到的），`daemon` 留空时运行自己的钩子 `daemon`（`amdaemon` 在上面填命令行），游戏本体是否加载 hook 看状态 `game_hook`（游戏插件给的）；`game_dlls` / `daemon_dlls`（配置加上插件经同名状态添加的）按角色注入、按位数筛选；广播 `launch.process.started`、`launch.process.exited`。关掉它，srs 只托管设备 |
| **`data`** | 加载器 | 插件目录里的每个 `.toml` 是一个不写代码的插件 `data.<文件名>`：表是服务，键是状态，原样写到总线上（字符串、字符串列表按行、`true`/`false`、字节或字节列表）；`games = [...]` 限定游戏。它在内置插件之后加载，所以它的值优先；放进去就生效，删掉就恢复 |
| **`duolinguo`** | 加载器 | 在插件目录里认出 duolinguo（中二的 mod，没有导出、含 `duolinguo_init`，不看文件名），把它加进 `launch` 的 `game_dlls`，注入游戏本体，不在 srs 里加载 |
| **`amdaemon`** | `provides = ["amdaemon"]` | 设置只有 `delivery`（server / client → dipsw1）。状态 `path`（`auto` 给）、`change`（游戏插件给，每行 `key = <JSON>`）。amdaemon 旁边的 JSON 全部交给它，由文件里的 `condition.dipsw` 自己挑；改动写成 JSON 放到 `%LOCALAPPDATA%\srs`、排在最后，经 `launch` 的钩子 `daemon` 交出命令行；游戏握手时按当时的 DIP 开关算出生效的配置，把读卡器的口与速率声明给 `devices`。srs 不往游戏目录写文件 |
| **`frame.*`（9 个）** | `provides = ["frame.<dev>"]`, `uses = ["devices"]` | 申请设备，在字节与命令之间转换。`nusec`、`hwmon`、`net` 没有帧，原样转发 |
| **`mux.*`（9 个）** | `provides = ["mux.<dev>"]`, `uses = ["frame.<dev>"]` | 同一份实现，把命令分给任意多个插件 |
| **`emulate.*`（9 个）** | `provides = ["<dev>"]`, `uses = ["mux.<dev>"]` | 内置处理器，管理 `[emulate.<dev>.*]` 配置并提供简单抽象 |
| **`game.*`（4 个）** | `provides = ["<game>"]`, `uses = ["io4"]`（`game.chusan` 另加 `slider`） | `game.mai2`、`game.mu3`、`game.chusan`、`game.chuni`：机台知识。给机台的输入起名字（硬件地址 → 名字），包括 `test`、`service`、事件 `coin`、摇杆、滑条的列，不碰键盘；把灯板、滑条等设备声明给 `devices`，DIP 开关交给 `srs`，amdaemon 的改动交给 `amdaemon`，游戏本体要不要 hook 交给 `launch`。`[game.chusan] cabinet = "sp" / "cvt"` 决定其中的差别 |
| **`keyboard.*`（4 个）** | `uses = ["<game>"]` | `keyboard.mai2` 等：用键盘（音击的摇杆用鼠标）玩，配置就是名字 → 键位；和手柄、手台插件地位相同 |
| **游戏与兼容插件** | 按需声明 | `mai2`、`mu3`、`chusan`、`chuni` 等游戏适配插件，以及加载 segatools 的 `aimeio` / `mai2io` / `mu3io` / `chuniio` DLL 的 `legacy` 插件（DLL 导出的每一组都会初始化，与游戏无关，因为 DLL 内部可能互相依赖）。各适配器只通过 `dllhost` 按名字调用函数：x64 DLL 在 srs.exe 里调用；x86 DLL 由 SysWOW64 的 rundll32 加载 x86 hook（入口 `DllHostW`）作宿主，经两条命名管道（调用 / 回调）转发，宿主随 srs 退出 |

### 配置
- 来源只有 `srs.toml`，由内核读取，不可替换。`[srs.*]` 是 srs 自己（游戏进程里的 hook）的设置，其余每一段都属于同名插件，内置和第三方没有区别；插件不能叫 `srs`。插件启动时可以写这个文件（如 `auto`）：全部启动之后内核若发现它变了，就重新读一次再配置，此时游戏还没启动，什么都可以变。
- 每个 `[<name>]` 对应插件的一个实例；`use = "<插件>"` 为同一插件再开一份。与插件同名的服务随实例改名，其他服务仍只有一份，后来者候补。
- `plugins::config` 按插件登记的设置项检查配置：类型或范围不符时用默认值并指出该键，拼错的键给出最接近的候选。
- 配置变化时，受影响的实例先收到 `update`，不能就地应用才重新启动。补写默认值不算变化。
- 默认值只在声明处写一次：插件的 `config!`，以及内核 `srs` 插件为 `[srs.*]` 声明的设置。hook 拿到的是 `srs` 填好默认值的设置，不再有自己的一份。
- 平台等段在插件之外。IPC 服务先于插件启动，hook 连接时拿到的是当时的配置，在 IPC 握手时下发给各游戏进程内的 `srs_hook.dll`，后者不自行读取 `srs.toml`；这些段改动后需要重启 `srs`。
- 点号前缀按组级联 `enable`，例如 `[emulate]`。

## 6. 配置与状态

> 已经实现。

srs 里的每个值只属于两层之一，判断标准只有一条：**谁有资格决定它**。

| 层 | 是什么 | 谁来定 | 在哪里 | 例子 |
| :--- | :--- | :--- | :--- | :--- |
| **配置** | 玩家的意图：只有玩家知道、要玩家拍板的事 | 只有玩家 | `srs.toml`，一次运行中不变 | 服务器、keychip、游戏 exe、`[game.chusan] cabinet = "sp"`、`[amdaemon] delivery = "client"`、键位、开关插件、"用的是真读卡器" |
| **状态** | 其余一切：由意图和知识推出来的、或者玩的过程中在变的 | 只有插件 | 总线，随时可变 | 设备与 COM 口、dipsw、amdaemon 读哪些 JSON 及其改动、往哪个进程注入哪些 DLL、按键、滑条、灯光、卡片 |

dipsw 和一个 io4 按键在总线看来是同一种东西：某个插件以自己的身份写下的值。它们的区别不在值本身，而在**读的一方什么时候读**（见下）。

### 规则

1. **配置只表达意图。** `srs.toml` 里只有插件用 `config!` / `Setting` 声明过、带多语言说明的项。能由插件推出来的值不是配置，不在 `srs.toml` 里，也不能在那里指定。
2. **插件不写配置。** 包括 `auto`：它认出游戏，把结果作为状态发布。唯一的例外是第一次生成 `srs.toml` 时，`auto` 替玩家填好游戏与平台 ID、vfs 目录和 `segatools.ini` 里的设置：这些本就是玩家的选择，只是先给个起点，之后归玩家改。`srs.toml` 只有玩家会写；srs 只在里面生成说明，并以注释形式列出可设置的项和它们的默认值，只有没被注释掉的行才是玩家的设置。
3. **状态只能由插件改。** 想改某个状态就写插件（或装一个现成的）。每个插件以自己的身份写值，取值规则是总线已有的那套，不另设"配置覆盖插件"的规矩：
   - 单个值：取优先级最高的来源（外部插件排在内置插件之后，优先级更高；同类按 `order` 与加载顺序）。
   - 列表：所有来源的并集。
4. **插件停掉，它写的状态由总线撤回**，下一个来源的值接上；再加载就回来。状态因此始终一致，不会残留旧值。
5. **读状态的一方写明自己什么时候读。** 有的持续读（io4 每次轮询读按键，立即生效）；有的只在某个时刻读一次（launch 在启动进程时读命令与注入的 DLL，hook 在握手时读设备端口与 dipsw，游戏在启动时读 dipsw）。只读一次的，之后的变化记一条日志"下次启动生效"，和真机拨了 DIP 开关要重启一样。
6. **改写状态的插件读的是它自己的数据，不是配置。** 不写代码也能用的改写插件，数据文件跟插件放在一起（如 `srs_plugins` 里的 `.toml`），不进 `srs.toml`：放进去就生效，删掉就恢复。

### 机台描述

机台描述不是静态文档，而是各服务下的成员、引用关系与按连接记录的活跃状态。`srs.exe --describe` 启动全部插件、不启动外部游戏进程，按服务打印所有状态值、引用边（`ref name -> target`）、每条连接的插件名与标签（`<- keyboard [F1]`）以及钩子链：

```
[devices]  (devices)
  declare = led15093.0 serial 22 115200 throttled  <- data.my-cabinet
  declare  <- game.chusan
    led15093.0 serial 20 115200 throttled
    slider serial 1 115200 throttled
  declare = nfc serial 4 115200  <- amdaemon
[mai2]  (game.mai2)
  p1_button1 -> io4.switch.0.2
  event coin -> io4.coin
[srs]  (srs)
  dipsw.1 = 00  <- data.my-cabinet
  dipsw.1 = 01  <- amdaemon
  dipsw.2 = 00  <- game.chusan
  hook handshake: amdaemon -> devices
  conn test <- keyboard [F1]
[nfc]  (emulate.nfc)
  conn scan <- keyboard [Enter]
```

### 各插件的分工

- **`auto`**：认出游戏，以状态发布 amdaemon 的位置和默认的游戏 exe（`[launch] game` 留空时用它）。第一次生成 `srs.toml` 时替玩家填好游戏与平台 ID、vfs 目录（见规则 2）。
- **游戏插件**（如 `game.chusan`）：机台知识。由 `cabinet` 推出 dipsw2/3、LED 板的端口、有没有 VFD、滑条、游戏本体要不要 hook；把这个游戏需要的 amdaemon 改动（如 2.55 的旧版认证）交给 `amdaemon`；把设备登记给 `devices`。
- **`amdaemon`**：amdaemon 的知识，不认识任何具体游戏。由 `delivery` 推出 dipsw1；JSON 文件全部交给 amdaemon，每个文件按自己的 `condition.dipsw` 生效（sp / cvt 看开关 3，server / client 看开关 1），所以游戏插件不必挑文件。合并生效的 JSON 与各插件交来的改动，从中读出读卡器的口与速率交给 `devices`；拼出启动命令。
- **`devices`**：内置每台机台都有的设备（io4、读卡器、keychip 等），加上插件登记的设备，注册为传输通道。
- **`srs`（内核）**：dipsw 等发给 hook 的值，由插件经总线交给内核，在 IPC 握手时下发。

### 输入：地址、名字与按键

三件事分属三个地方：

| 映射 | 是什么 | 归谁 |
| :--- | :--- | :--- |
| 硬件地址 → 名字与控件描述 | 机台知识，固定不变：`chusan.ir1` 是 `io4.switch.0.13` | 游戏插件，用 `Export::control` / `control_with` 一步定义引用与 `Control` 描述 |
| 名字 → 按键 | 玩家的意图 | 单一 `keyboard` 插件的配置 `[keyboard]`（如 `chusan.ir1 = "1"`、`io4.switch.0.2 = "Space"`、`nfc.scan = "Enter"`） |
| 输入设备本身 | 键盘、鼠标、手柄、网页面板、手台 | 各自独立的插件，通过 `Graph` 发现控件并打开带标签的 `writer` / `publisher` 连接 |

- `emulate.io4`、`emulate.slider` 将硬件引脚/滑条列描述为 `Advanced` 控件；`emulate.nfc` 提供 `Normal` 级别的 `scan` 状态供 `card_file` 触发，彻底不再直接读键盘。
- 游戏插件用 `control` / `control_with` 在单一真值表上声明玩家按键（`Normal` 级别，含多语言、分组、顺序）、`test`/`service`/`coin`（作为到 `io4` 的透明 `Ref`）、`mu3.lever`（双向编解码 `Axis`）以及 `chusan.slider.1..16`；旧式字节位图 `buttons`（双向）和 `touch` 保留为无描述的内部引用供 `legacy/*` 使用。
- 单一 `keyboard` 插件通过 `Ctx::graph()` 发现活跃控件，为需要的服务动态挂载 `ctx.when_service` 并维持不可变快照供 1 ms 轮询线程使用；服务或拓扑变更时重建并释放消失的连接，保证不卡键。

### 和现状相比要改的

- ~~`devices`、`launch`、内核从总线读结构类的值；`auto` 不再写；`game.chusan` 的 `cabinet`、`amdaemon` 的 `delivery`。~~ 已完成。`[launch] daemon` 和 `game` 一样留作玩家的选择，留空时用插件给的。
- ~~键盘移到 `keyboard` 插件；`emulate.slider` 按列的状态。~~ 已完成。
- ~~刷新时没被玩家设置的项以注释列出；`srs.exe --describe`；`srs_plugins` 里的 `.toml` 数据插件（`data`）；`io4` 的 `active_low` 改成状态，取最后加载的插件的，`[emulate.io4.switch]` 去掉。~~ 已完成。

## 7. 全项目事件命名规范与性能红线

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
| `io4` | `io4.coin` | 投币事件（空载荷为 0 号投币口 1 枚，或 `chute: u8, count: u16`） |
| `io4` | `io4.button.changed` | 边沿触发：开关位图变化 (`[u16; 2]` LE) |
| `io4` | `io4.coin.inserted` | 投币计数增加 (`chute: u8, added: u16, total: u16`) |
| `io4` | `io4.gpio.changed` | OUT 报告 `0x04` GPIO 载荷 |
| `io4` | `io4.pwm.changed` | OUT 报告 `0x05` PWM 载荷 |
| `io4` | `io4.unique.changed` | OUT 报告 `0x41` Unique 载荷 |
| `led15070` | `led15070.fet.updated` / `led15070.dc.updated` / `led15070.gs.updated` | 灯光板更新 |
| `led15093` | `led15093.updated` | 中二灯光板（看板、AIR 塔）更新 |
| `slider` | `slider.lights` | 中二滑条灯光更新 |
| `vfd` | `vfd.state.changed` / `vfd.text.written` / `vfd.image.drawn` | VFD 显示更新 |
| `nusec` | `nusec.play_count.added` | 游玩次数增加 |
| `net` | `net.dns.resolved` / `net.netenv.queried` | DNS 解析结果与虚拟局域网参数查询 |
| `srs` | `srs.hook.ready` / `srs.settings.declared` / `exit` | 带 hook 的进程已读到配置；运行中插件声明的设置与段；退出请求（`code: u32`） |
| `launch` | `launch.process.started` / `launch.process.exited` | 子进程启动/退出 |
| `mux.<device>` | `commands` | 原始命令与回复快照（仅在有订阅者时构造与广播） |

**性能红线**：
1. 禁止对高频无变化轮询帧（如 1000Hz 空 `io4` poll）无条件广播，仅广播状态边沿变化。
2. 所有广播点在构造载荷前先检查 `has_subscribers()`（无锁原子计数），0 订阅者时零分配跳过。
3. C ABI (`include/srs_plugin.h`) 与 Rust SDK (`crates/srs-plugin`) 暴露对等的原语与载荷布局，载荷格式见 [docs/plugins.md](./plugins.md#payloads)。
