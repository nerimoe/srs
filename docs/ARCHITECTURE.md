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
  ├─ emulate.<设备>   内置处理器，同时以服务 <设备> 提供简单抽象（State / Hook）
  ├─ 外部处理器       与 emulate 平级，接口完全相同
  │     │
  └─ 其余插件         只使用简单抽象，例如按下按钮、放一张卡
```

内建模块与第三方插件在总线上完全平权：全部通过统一 ABI（`State`、`Hook`，设备也是钩子）协作，并受同样的启动检查约束。配置由内核解析，不属于任何插件。

## 2. 总线核心原语与拓扑模型

核心原则：**总线内核绝不在另一个插件的线程上运行插件代码，唯一例外是显式使用、有序串联的 `Hook`**。行为异常的插件只能伤害它自己和主动依赖其数据的消费者。

内核 `bus` 保持完全的语义无关，只围绕 **Member / Ref / Connection / Value** 四要素组织服务成员，并只提供 **`State`** 与 **`Hook`** 两种原语（原 `Event` 已并入 `State` 并移除）：

1. **`Member`**（`State` / `Hook`）：挂载在服务的 `Interface` 上，可附带由服务提供方写入的不透明描述字节（`descriptor`）；总线原样存储与返回，不解析其内容。SDK 使用紧凑二进制 `Control`（`SRSC\x01`）在描述字节中编码控件类型（`Button` / `Pressure` / `Axis` / `Analog`）、可见层级（`Normal` / `Advanced` / `Hidden`）、分组、排序与多语言文本。
2. **`Ref`**：把本服务的 `State` 成员指向另一个服务的 `State`（替代旧的回调转发与代码编解码），由创建者附带内核执行的**声明式 `RefTransform`**：`Identity`（透传）、`BitRemap`（按位重映射表；内置插件目前不用，按键一律逐键写）、`IntConvert`（带偏移与反转的 `i16` ↔ `u16` 整数转换，用于 `mu3.lever` ↔ `io4.adc.0`）。写入时 `encode`，读取、`sources`、`value` 与订阅更新时 `decode`，始终保留原始调用方身份、优先级与连接标签。
3. **`Connection`**：插件通过 `Interface::state_as(member, label)` 获取带标签句柄时立即登记在总线上，记录 `(plugin, via service.member, label)`，丢弃最后一份克隆即自动关闭连接并撤回其源。`Interface::state(member)` 则是插件自己在该成员上的共享句柄：多次获取都是同一个句柄，仅在首次 `set()` 时惰性连接（只读或订阅不建立连接），也不因句柄 `drop` 关闭，直到插件或 `when` 作用域停止；`release()` 撤回当前源并通知订阅者但保持句柄可用。
4. **`Sources` 与同步 `Value`**：`State` 在内核中按连接保存各源 `(plugin_id, plugin_name, label, data, rev, changed_rev)`（`changed_rev` 记录该源数据最后真正变化的版本），并按服务提供方在创建 `State` 时选定（随后固定）的 **`MergeMode`** 在内核内同步计算并缓存合并结果 `value`：
   - **`Highest`**（默认）：按 `PluginOrder` 取最高优先级、同插件取最新连接；用于配置与fallback。
   - **`Or`**：逐字节按位或（OR）；用于按钮。
   - **`Max`**：逐字节取最大值；用于压感 / 滑条压力。
   - **`Latest`**：取 `changed_rev` 最新变化的一条源（写入相同字节不夺取 `Latest`）；用于脉冲、卡片事件通知、最后变化状态。
   - **`Keyed`**：按每行首个空白分隔键合并文本行，每个键取最高优先级源的行；用于 `devices.declare`、`amdaemon.change`。

| 原语 | 语义 | 典型用途 |
| :--- | :--- | :--- |
| **`State`** | 多源状态 + 内核同步合并 + 异步更新：提供 `set(data)`、`release()`、零分配 `value()` 与 `sources()` 枚举，以及 `subscribe(replay, cb) -> Subscription`（投递 `StateUpdate { plugin_id, plugin_name, conn, label, data, value, changed }`（`conn` 即 `sources()` 与 `connections()` 中的连接 ID，同一插件同名标签的多个连接也能区分）到订阅方自带队列，有界丢最旧；`replay = true` 先补发当前每个源；每次 `set` 都会投递并附带 `changed` 标记供只关心结果变化者过滤；丢弃 `Subscription` 不取消，仅 `cancel()` 或插件停止时结束并安全释放回调；无订阅者时零通知开销） | `io4` 开关/摇杆/投币/按键边沿/快照触发 `refresh`、`nfc` `card`/`scan`/通知、`srs` `names`、`devices` `declare`、灯光、`srs.hook.ready`、`srs.settings.declared`、`exit`、`mux` `snapshot` |
| **`Hook`** | 单条有序链：返回 `Flow::Continue`（传递/改写）或 `Flow::Stop`（接管截断）；服务默认实现排在链尾。`Export::hook` / `exclusive_hook` 返回拥有调用与摘除权的 `Hook`，`Interface::hook` 返回只读的 `HookRef` | `mux.<设备>` `command`、`nfc` `emulate`、`io4` `frame`、`http` `request` |

总线提供完整图谱枚举（服务、成员、`merge_mode`、引用边与声明式 `RefTransform`、描述字节、活跃连接）和 `on_topology` 变更回调（服务、成员、引用、连接、订阅者与钩子处理者有变化时，在插件自己的队列上调用，没有任何等待式接口）；SDK 将其封装为只读 `Ctx::graph()`（`Graph`）与 `Ctx::on_topology`。

### 不采用的来源（`Ignore`）

总线可以让一个 `State` 不采用某个来源：规则是“状态名 + 插件名 + 可选的标签”（`Bus::set_ignored`）。被规则命中的连接照常可以 `set`，值也留着，但对合并结果、订阅者、`sources()` 和镜像应答都如同它已经 `release`；规则撤掉时如同它刚刚 `set`。总线只做这一件事，不知道状态是什么，也不知道为什么不要这个来源。

- **按最终状态生效**：规则里的名字是引用时，命中的是它指向的那个状态，所以来源不论用哪个名字写入都算（`chusan.test` 与 `io4.test` 是同一个）。规则写的名字还不存在时，等它出现的那一刻起生效。
- **规则是一张表**：`srs` 服务的 `ignored` 状态，每行 `<状态> <插件> [<标签>]`，所有插件写的行合在一起、立即生效；`[srs] ignore` 是玩家写的那一份。
- **看得见**：`srs.exe --describe` 在被命中的来源后标 `(ignored)`，日志在命中和恢复时各记一行。
- **粒度是状态**：每个按键、`test`、`service`、`coin` 各是单独的状态，`legacy` 也逐键写（`srs_sega::Buttons`），所以任何来源的任何一个键都可以单独不采用。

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

### 简单抽象与共享内存镜像（Keyed `State` Mirror）
属于设备四层的声明式传输镜像，内核与 hook 不理解具体设备语义：
- **`State` 镜像映射（最多 16 槽位）**：`frame.<设备>` 通过 `Device::mirror(key, &MirrorSpec, &answer_state)`（SDK 侧用 `Dispatcher::answer_state` + `Device::mirror`）声明“请求键/掩码 + 通用声明式 `WireFraming`（帧界/转义/校验参数）+ 请求→应答字节补丁（`with_patch`）→ 响应 `State`”。内核把每个活跃响应 `State` 与心跳、写入代次同步镜像进游戏进程共享内存的 SeqLock 槽位；`frame.<dev>::answer.<name>` 作为普通 `State` 直接出现在 Graph、`--describe` 与 WebUI 中，任何插件都能提供并随停止自动撤回。缺值、心跳过期或 `srs` 退出时 hook 立即退回 Named Pipe IPC。
- **异步观测环（`mux.<dev>.commands` & `SRS_LOG_COMMANDS`）**：hook 在本地通过镜像直接应答读请求或执行写入后滞（write-behind）时，将请求与应答摘要写入同页无锁 SPSC 环形缓冲区；`srs` 的心跳线程异步排空，在认领设备的插件自己的线程上交付（与状态更新相同，心跳线程从不运行插件代码，卡住的插件不会让其他设备的镜像过期），并标记 `[mirror]` 送入 `mux.<dev>.commands`（`CommandRecord::mirrored`）与 `SRS_LOG_COMMANDS`，环形满时丢弃并累计写入 `mux.<dev>.commands.dropped`（日志按 5 秒限频告警）。因此开启 `commands` 订阅或 `SRS_LOG_COMMANDS` **不再**关闭快路径。
- **经完整 `mux` 链预构建 + 显式退出开关**：只要 `mux.<dev>.mirror.per_read` 为空，当上游 `emulate`、`mux.<dev>.refresh` 信号、以及 `mux.<dev>` 的 `command` 链、`reply` 链、持有人（`holders`）变化时，`frame` 通过 `mux` 完整链路（所有 `command` 处理器、holder 路由、`reply` 钩子、`emulate` 与 `io4.frame`）以只读预构建（`Request::is_prebuild()`）提前生成应答并写入对应 `answer.<name>` `State`。只有真正需要每次读取实时执行的处理器才需显式调用 `Handlers::require_per_read(ctx, reason)`，这只禁用对应设备的镜像，并把 `<plugin> <reason>` 写进可见状态 `mux.<dev>.mirror.per_read`；原有的多种推断式关闭条件已全部移除。
- **泛化设备覆盖与跳过说明**：
  - 已启用镜像/流式/write-behind：`io4`（HID 读报告，1 kHz 节拍）、`hwmon`（CPU 温度 IOCTL `0x8000_6000`）、`nfc`（仅在轮询中且无卡/无扫卡/无卡会话时镜像空闲 `0x42 card_detect` 并按声明式字节位置修补序号，LED `0x80`/`0x81`/`0x82` 走有序 write-behind；预构建严格不消耗刷卡事件）、`slider`（扫条开启后以协议流周期本地按 1 kHz 生成 36 字节扫描报告，`0x02 set_led` 走 write-behind）、`led15070` / `led15093`（应答标志/地址就绪后的灯光更新包走固定应答补丁 write-behind，后续任意同步控制指令自动先刷空异步队列）。
  - 跳过镜像的设备与原因：`nusec`（计费 NVRAM/日志读取带状态变更、多 KB 载荷超 256 B 上限、低频启动调用）、`vfd`（无帧头内联文本流 + 大图位图写入、无高频热循环）。
- **转发与待定应答（`State::forward_to`、`Subscription::feeds`）**：应答由哪些 `State` 生成一律显式声明，不靠名字推断。`Handlers::refresh_on(&state)` 让内核在该状态每次变化时同步写入 `mux.<dev>.refresh`（不经过任何线程），镜像开启时 `mux` 再把 `refresh` 转发到 `frame.<dev>.snapshot`；回调需先算出结果再刷新的订阅（如投币计数）用 `Handlers::refresh_after(&subscription)` 声明；`frame` 的 `Dispatcher::on_snapshot(answers, f)` 声明它重建哪些 `answer.<name>`。状态变化时，内核沿这些转发与供给订阅找到受影响的镜像应答，在 `set` 返回前把它们标为“待定”，直到每个供给回调处理完这次变化（或其投递被丢弃）为止。游戏读到待定应答时最多等待 `MIRROR_PENDING_WAIT`（100 µs）取新应答，之后照读当前值，因此不会读到变化发生前的旧应答，`srs` 卡住或退出也只让一次读取多等这么久；无待定时读取仍约 1 µs 且零分配。
- **线程优先级（按线程承载什么决定，不看插件名）**：游戏会等的线程以 `THREAD_PRIORITY_HIGHEST` 运行，否则游戏自己的忙线程（普通与高于普通）能让它们几十毫秒得不到 CPU。它们是：承载游戏 I/O 的线程（hook 的 write-behind 转发线程、`srs` 每个设备连接的 IPC 线程），以及输入路径上的线程——设置带有转发或供给订阅的 `State` 的线程（从第一次设置起，无论游戏是否已在读应答）、运行待定投递的线程、复用器的工作线程。这类线程投递给其他插件的消息按投递者的优先级运行：接收插件的投递线程在被唤醒前提升，到下一条普通消息运行前才回到普通优先级，所以游戏写出的灯光等沿途每一跳都按游戏的路径运行，而观察者插件平时仍是普通优先级。DLL 宿主进程替提升了的调用者运行调用时同样提升。这些线程在路径建立时就已创建（设备连接时、订阅时），不在游戏第一次读写时才创建：负载下新线程要几十毫秒才能执行第一条指令。
- **外部时变输入说明**：`mux.<dev>` 提供单一 `refresh` 状态（`Handlers::refresh()`），任何依赖时间或外部状态的 `frame`/`command`/`reply` 处理器可在值变化时写入 `mux.<dev>.refresh`；纯连发/宏推荐直接在插件定时器线程写入 `io4`/游戏 `State`。
- `nfc`：`State("card")` 或 `card_file` 给出一张卡，经 `Hook("emulate")` 改写后模拟成完整的卡。因此提供改写的插件对所有只给卡号的插件都有效。

## 4. 插件生命周期、依赖解析与覆盖裁决（ABI 1）

### 登记与启动

1. **登记（`srs_plugin_register`）**：内置插件、外部 DLL 与加载器插件产出的插件都经 `CRegistrar` 说明自己：名称、版本、支持的游戏、提供与使用的服务、设置项（键、类型、默认值、注释）、是否常驻。Rust 插件只需实现 `Plugin` trait，SDK 据此登记。
2. **启动**：插件在它 `Uses` 的服务全部就绪时启动，缺少任何一个就等待，日志说明缺哪个。宿主把检查过的设置和服务直接传入 `start`。可有可无的服务写在 `Ctx::when` 里。
   - 只能打开或取得登记过的服务，否则报错。**服务在它被打开的期间存在**，不看插件是否在运行：插件可以在启动时打开，也可以在只随其他服务运行的那一部分（`Ctx::when`）里打开，那部分停了服务就没了。登记时名字以 `.*` 结尾的（如 `raw.*`）代表这一前缀下的任意服务，插件运行中知道有哪些才逐个打开（`Ctx::provide`），不再有时收回（`Export::withdraw`）。服务出现或消失时，依赖它的插件按同一套规则启动或停止。
   - **只有服务提供方可以创建 `state` / `hook` 槽位**；消费方查找不存在的槽位立即返回错误。创建 `hook` 返回的 `Hook`（C ABI 为 `srs_hook *`）与消费端 `HookRef`（`srs_hook_ref *`）类型分离，在编译期即约束只有创建者能运行或摘除 `Hook`（底层 C ABI 仍保留运行时校验以防强转）。

### ABI 版本与故障隔离
- 插件 DLL 通过导出的数据 `srs_plugin_interface` 说明自己是按哪一版接口编译的（Rust SDK 与 C 头文件自动导出，见 `srs_plugin::interface`）。接口是两张函数表（`Api`、`CRegistrar`）加上在两边之间传递的结构体与函数类型；插件说的是"两张表各认识前 N 项、这 N 项是什么"以及"其余部分是什么"，都是由名字和类型算出的数，注释不算。加载器**从文件里读出这段数据，在加载 DLL、运行它的任何代码之前比对**：srs 自己两张表的前 N 项与之相同、其余部分也相同才加载。所以只在表尾追加时，旧插件不用重新编译；表中间有增删改、或其余部分有变化时，旧插件被跳过，日志说明原因，srs 照常运行。没有任何地方保存这些数：它们编在 `srs.exe`、每个 DLL 和 C 头文件里，头文件里的由测试保证与 `abi.rs` 一致。`ABI_VERSION` 混在每个数里，只在"看起来一样但含义变了"时才改。srs 不加载的插件 DLL 会交给各加载器插件（`Ctx::add_loader`），由它们决定能否代为运行另一版接口的插件；没有加载器接手才跳过。`legacy` 不接手导出 `srs_plugin_register` 的 DLL。
- **接口只有原语，描述性的内容都是文本**：函数和结构体只用于服务、状态、钩子，以及插件的启动和停止。插件是什么（注册时给出的清单，TOML，见 `srs_plugin::manifest`）、有哪些设置、游戏怎样连到一个设备、srs 替它自动应答什么、引用怎样变换数值、总线上谁和谁有关系（`graph`），都以文本传递：要多说一件事就多一个键或一个词，不改接口。srs 对文本里不认识的内容忽略并在日志里说明；已有内容的含义改变时才改 `ABI_VERSION`。插件 DLL 的名字、版本和更新地址写在 `srs_plugin_interface` 里，srs 不运行它的任何代码就能读到，清单里若也写了则必须一致。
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
| **`srs`** | `provides = ["srs"]` | 内核对插件的出口：配置路径、命令行、hook DLL 路径（`hooks`，x64 与 x86 各一）、调试开关、配置语言、`exit`、`srs.hook.ready`、`srs.settings.declared`、`srs.settings.unused`（配置里没有任何插件使用的键，每行一个；判断时算上已登记但没在运行的插件，所以被关掉的插件的设置不在其中）、`srs.settings.dropped`（要从配置里删掉的键，每行一个：所在段的插件用 `unused_settings` 说它不可能是自己的设置）、`srs.plugins.updatable`（声明了更新地址的插件 DLL，每行一个：名字、版本、更新清单地址、DLL 路径）（均已统一为 `State`）；`dipsw.1`..`dipsw.8` 状态（机台的 DIP 开关，由插件设置，插件 `system` 在游戏握手时写给游戏）；`game_id`、`platform_id`（`[srs.platform]` 的值）；`registry` 状态（`MergeMode::Keyed`，游戏在 Windows 注册表里读到的虚拟键值，每行一个 `<根>\<键>\<值名> <类型> <数据>`，由插件写，hook 握手时整张取走；hook 只有"按表回答"的机制，自己不认识任何键）；`paths` 状态（同样是 `Keyed`，游戏访问的路径实际落在哪里，每行一个 `<原路径前缀> <目标>`，匹配最长的前缀，同样由插件写、hook 握手时取走）；`names` 状态（`Keyed`，游戏查询的域名指向哪里，每行一个 `<域名> <目标>`，只有域名表示不存在，目标为 `*` 表示交给 Windows，域名以 `*` 开头表示所有以其余部分结尾的域名）；`network` 状态（`Keyed`，游戏以为这台电脑所在的网络，`local`、`router`、`subnet`、`mac`、`broadcast` 各一行）；`addresses` 状态（`Keyed`，游戏到某个地址的连接实际连到哪个地址，每行一个 `<原地址> <目标地址>`，端口不变）；`pc` 状态（`Keyed`，这台电脑在游戏眼里的样子：`name`、`timezone`、`day`、`set_clock`、`restart`、`hidden` 各一行）；`functions` 状态（`Keyed`，某个 DLL 的某个函数回答什么，每行一个 `<DLL>!<函数>[@<序号>] <类型> <值>`，DLL 名以 `$` 开头表示它本来就不存在）；这些表同样由插件写、hook 握手时取走；`ignored` 状态（`Latest`，状态不采用的来源，每行一个 `<状态> <插件> [<标签>]`，所有插件写的行合在一起，立即生效，见第 2 节）；`handshake` 钩子，游戏进程连上、拿到设备和设置之前运行 |
| **`auto`** | `provides = ["auto"]`, `uses = ["srs"]` | 按游戏插件对自己文件的描述（`srs` 的状态 `srs.games`）识别游戏目录，自己不认识任何游戏。找到的游戏（带参数）写进 `launch` 的状态 `game`，amdaemon 的位置写进 `amdaemon` 的状态 `path`，游戏版本写进 `srs` 的状态 `game_version`。游戏 ID 与版本先看描述所指的文件（`dump.rs` 会读 `conf`、`xml` 和 .NET 代码里的字符串这几种），读不到再看 `ICF1`：全新的 dump 没有 `ICF1`，游戏换了它也不会跟着变。描述是插件登记时给的数据（`Plugin::GAME_FILES` / `srs_reg_game_files`），不需要插件在运行：内核要先知道 ID 才知道该运行哪个 `game.*`；所以新游戏只要放进一个插件就能被认出来，外部插件的描述先于内置的；只往文件里写游戏与平台 ID 和 `segatools.ini` 里玩家的设置；每次启动收到 `srs.settings.declared` 时都按声明把整个文件重写一遍：顺序与多语言说明来自声明，值保留用户写的，缺的补默认值；没有运行中插件声明的项及其注释、文件开头用户自己的注释都原样保留；`srs.settings.unused` 里的键（拼错的、插件已不在的）不删除，而是停用：挪到文件末尾写成 `#~ <完整键> = <值>`，对其他一切而言它只是注释；之后只要有插件认得它（例如插件放回来了），就自动恢复成原来的设置；登记了 `*` 的插件自己管这一节有哪些键：它用 `unused_settings` 指出的键同样停用，停用后只有它按名字描述了这个键才恢复，光靠 `*` 不恢复；`srs.settings.dropped` 里的键直接从文件里删除；有读不懂的内容时不动文件 |
| **`update`** | `provides = ["update"]`, `uses = ["srs"]` | 启动几秒后在后台依次检查 `srs.exe`（`[update] url`）和每个声明了更新地址的插件 DLL（`Plugin::UPDATE_URL` / `srs_reg_update_url`，经 `srs.plugins.updatable` 得知），方法完全相同：取 JSON 清单、按版本比较（插件用它自己登记的版本）、下载、校验 SHA-256 与 x64 PE；`srs.exe` 再跑 `--self-check`，插件 DLL 须导出 `srs_plugin_register` 并且接口与当前 srs 相符，并从一份副本登记（不启动）出同样的名字与清单里的版本；最后先存下再改名换掉原文件，下次启动生效：`srs.exe` 存为旁边的 `.tmp`，插件 DLL 存在插件目录下的 `.srs-update` 文件夹里（srs 只从插件目录本层的文件加载插件，srs 中途退出留下的下载不会被当成插件或交给加载器）。插件 DLL 换的是插件目录里的原文件，运行中的副本不动，内核也不为它热重载（`loader::defer`）。`[update]` 的 `enable = false` 全关，`skip` 按名字跳过（`srs` 指 `srs.exe`），`mirror` 加在每个下载地址前。`[update.urls]` 按插件名指定清单地址，代替插件自己声明的（例如测试版通道）；每个声明了更新地址的插件都在那里列出一项，默认值是它声明的地址（运行时用 `describe_settings` 说明，随 `srs.plugins.updatable` 变化）。内核只知道 DLL 与地址，不懂插件的业务 每一项的状态写在状态 `items` 里（每行 `<名称>\t<版本>\t<状态>\t<备注>`）；有 `http` 和 `webui` 时自己登记“更新”页，页上可以要求重新检查（`POST /pages/update/check`）。有失败的项目时自己再试：先等 1 分钟，之后每次加倍，最长 1 小时；有人要求重新检查时从头算。网络类的失败按语言说明原因。下载时发现新版先说一声，进度写在 `items` 的备注里；30 秒内收不到 32 KB 就算太慢而放弃，已收到的部分留在暂存位置旁的 `.part` 文件里，下次（包括重启之后）用 `Range` 从断点接着下。各个项目同时检查；1 MB 以上的文件在服务器支持 `Range` 时分成 8 段同时下，每段各有自己的 `.part` 文件 |
| **`patch`** | `provides = ["patch"]`, `uses = ["srs"]` | 用户打开的补丁，在游戏启动时写进内存，游戏文件不动，srs 自己不带任何补丁。补丁文件放在插件目录旁的 `srs_patches`，一个程序的一个版本一份，名字是“程序文件名 + PE 头里的时间戳”，全小写，例如 `chusanapp.exe-6ad0af0b.json`（时间戳在同一版本的各份脱壳文件里相同，入口点不一定）。可以手动放进去，也可以在 `[patch] url` 里填一个地址：srs 每次启动为它要启动的每个程序取一次 `<url>/<文件名>`，页面上的“重新获取”再取一次；取到的替换本地那份，取不到则本地那份照用。游戏启动不等下载，用的是启动那一刻本地已有的文件。文件内容是 spice2x 的 `patches.json` 格式，目前只取 `memory` 类型，区别在于 `offset` 规定为模块加载后的内存位置（相对模块起始），不是文件偏移：同一版本的不同脱壳文件布局不同，加载后的位置相同。要给哪些程序找补丁，取自 `launch` 的状态 `programs`（它要启动的程序，不论是 `[launch]` 里写的还是插件找到的）。每个补丁是 `[patch.set]` 里的一个开关，默认值就是游戏文件现在的状态，所以文件里已经打上的补丁也能关掉；各处字节既不是原字节也不是新字节的补丁不属于这个版本，不提供并记入日志。结果经 `srs` 的 `patches` 写出，每个游戏进程握手时现读一遍文件。BemaniPatcher 的网页用 `tools/patches/from_bemanipatcher.py` 转成这种文件 |
| **`devices`** | `provides = ["devices", "raw.*"]`, `uses = ["srs"]` | **每一类由 srs 接管的设备对应一个服务 `raw.<种类>`**（如 `raw.nfc`、`raw.led15093`），只在机台有这类设备且没被玩家全部关掉时存在。**设备就是这个服务上的钩子**：每台设备一个，以设备名为名，只归一个插件（独占钩子），挂上去就是认领（`device::Device::of(&服务, 名字)` 后 `claim`，C 里是 `srs_device` 与 `srs_claim_device`），优先级最高的插件拿到，其余的照独占钩子的规矩停下等待。游戏对设备的每次打开、关闭、读、写、ioctl 都是一条消息（首字节是操作码，格式见 `abi::Api::add_device` 与头文件的 `srs_add_device`），内核把它交给钩子，把处理者写回的内容交还游戏；游戏进程自己用预先应答答掉的请求，事后在插件自己的线程上以同一个钩子的 `DEVICE_MIRROR_EVENT` 消息告知。内核里设备专用的接口只剩两个：给服务加一台带连接方式的设备（`add_device`，只有 `devices` 用），和把一个状态绑成某台设备的预先应答（`hook_mirror`）。服务的状态 `devices` 列出这一类的各台设备（格式同 `declare`）；玩家开关设备在下一次游戏握手时生效。设备由插件经状态 `declare` 声明（`device::Devices::declare`，每行 `<id> serial <口> <速率>` / `hid` / `ioctl` / `off`。机台上同类有多块的设备（如两块灯光板）各有玩家认得的名字，名字后跟 `<种类>.<序号>` 说明它是什么：`led_1p led15070.0 serial 21 115200`；序号由 `Devices::declare` 按声明顺序给，只有与这类设备通信的插件用；没写种类的设备，种类就是它的名字、序号为 0，如 `nfc`）。`frame.*` 一律按种类认领：声明里种类是自己的设备全部接管，声明晚到的也一样，同一设备取最后加载的插件的；每台机台都有的 io4、读卡器、VFD、keychip、hwmon 是它自己声明的。玩家只能在 `[devices]` 里写 `<id> = false`，表示接了真设备、srs 别管；机台上声明了的每台设备各有一项（运行时按声明描述，默认 `true`），`[devices]` 下没有以设备命名的小节；这一节里凡不是已声明设备名的键，`devices` 在游戏握手时（那时该声明的都已声明）各提示一次，并用 `Ctx::unused_settings` 交代去向：不是任何设备的名字暂存到文件末尾，等有人声明了这台设备再回来；根本不是名字的（如设备名下的小节）直接删除。游戏握手时（`srs` 的 `handshake`）按当时的声明更新各服务里的设备，没人声明的名字不是设备：插件要一台自己的设备（如游戏会打开的某个 COM 口），就自己声明它，再用 `Devices::when_device` 按名字取；仅被认领的设备才通知 `hook` 拦截，其余直通真实硬件 |
| **`launch`** | `provides = ["launch"]`, `uses = ["srs"]`，`amdaemon` 可有可无 | 按命令行或 `[launch]` 启动 daemon 与游戏、注入 hook（进程注入本身在 `winhook::inject`，x64 / x86 都由它处理）、游戏结束时让 srs 退出；`game` 留空时用状态 `game`（`auto` 找到的），`daemon` 留空时运行自己的钩子 `daemon`（`amdaemon` 在上面填命令行），游戏本体是否加载 hook 看状态 `game_devices`（游戏插件给的：游戏主程序自己打开的设备，只给它挂这些；没给则和 amdaemon 一样全挂）、`game_args`（游戏插件给的启动参数，例如画面大小）；`game_dlls` / `daemon_dlls`（配置加上插件经同名状态添加的）按角色注入、按位数筛选；启动前在状态 `programs` 里说明要启动什么（每行“角色、制表符、命令行”，`srs.exe --setup` 时也说，只是不启动），广播 `launch.process.started`、`launch.process.exited`。**加壳的程序**（CrackProof）由它解开再运行：创建进程后读程序文件，用 `third_party/senbei`（Senbei 的解包引擎，AGPL，原样复制，只加了一个保留 EXE 重定位表的入口）识别并当场解包，在进程一条指令都没执行之前把解出的 PE 头和各段写进已映射的映像（`winhook::inject::fill_image`），映像不在首选基址时按重定位表修正，并把主线程的起始地址改成真正的入口；之后导入表、TLS 都由 Windows 的加载器按解出的映像处理，壳的代码从不运行，不需要机台上的驱动，游戏文件不动，也不落盘、不缓存（几十毫秒）。要看程序代码的插件（如 `patch`）经 `unpack.rs` 看到的是同一份解出的映像。关掉它，srs 只托管设备 玩家可以打开 `[launch] game_without_srs` 让 srs 完全不进游戏本体的进程 |
| **`data`** | 加载器 | 插件目录里的每个 `.toml` 是一个不写代码的插件 `data.<文件名>`：表是服务，键是状态，原样写到总线上（字符串、字符串列表按行、`true`/`false`、字节或字节列表）；`games = [...]` 限定游戏。它在内置插件之后加载，所以它的值优先；放进去就生效，删掉就恢复 |
| **`duolinguo`** | 加载器 | 在插件目录里认出 duolinguo（中二的 mod，没有导出、含 `duolinguo_init`，不看文件名），把它加进 `launch` 的 `game_dlls`，注入游戏本体，不在 srs 里加载 |
| **`real`** | `provides = ["real"]`, `uses = ["devices"]` | 机台上哪些设备接了实体、接在哪，玩家在 `[real]` 里按设备名（与 `devices` 相同）填写：串口设备填 COM 口号，0 为不使用，说明里带上机台上的口号；按硬件标识自动找到的设备（IO4）填开或关，默认开。它自己不和任何设备通信：驱动插件用状态 `kinds`（`Keyed`）报自己会的设备种类（`Real::speaks`），它为机台上属于这些种类的每台设备列出一项设置（运行时描述），并在状态 `attached` 里给出玩家接了实体的那些设备（格式同 `devices.declare`，位置换成实体所在处）。驱动因此不用自己区分同类的多台设备，也没有自己的设置；`[real] enable = false` 关掉全部 `real.*` |
| **`real.io4`** | `io4`、`real` | 接在这台电脑上的真实 IO4 板或兼容板的驱动，`[real] io4 = false` 时不使用（HID `0CA3:0021`，64 字节输入报告）。游戏仍然只和 `emulate.io4` 通信，看不到真实的板；本插件读板子的报告，把每个开关、ADC、旋钮、投币按原样写成 `io4` 上各自状态的一个来源（标签 `board`），和键盘等来源一起合并，也能被 `Ignore` 单独排除；游戏写给板子的输出（`io4.gpio/pwm/unique.changed`）转发给真实的板。板子可以随时插拔：每秒找一次，插上时才建立来源并补发最近的输出，拔掉时来源随之撤回。开关按板子的电平读入，与 `io4.active_low` 异或成“按下”再写入，`emulate.io4` 再翻回去，所以游戏看到的和板子给的一致。与 `[devices.io4] enable = false`（游戏自己直连真实的板，srs 不经手）是两回事 |
| **`real.led15070`** / **`real.led15093`** | `mux.led15070` / `mux.led15093`、`real` | 接在这台电脑上的真实串口灯板的驱动，没有自己的设置。游戏仍和模拟灯板通信；本插件在每条命令处理完时（`Handlers::on_done`）把它按游戏的原样写给真实灯板。有哪些板、各在哪个串口由 `real` 给出（`Real::attached`）；串口在该板的第一条命令到来时才打开，打开后先问它是什么（`0xF0`），回答里没有型号的不再发任何东西；进入 boot loader 和写固件的命令（`0xFD`、`0xF3` 及以后）从不转发 |
| **`amdaemon`** | `provides = ["amdaemon"]` | 设置只有 `delivery`（server / client → dipsw1）。状态 `path`（`auto` 给）、`files`（游戏插件给：这个游戏给 amdaemon 的 JSON 文件名，每行一个，按游戏让它读的顺序，文件在 amdaemon 旁边）、`change`（游戏插件给，每行 `key = <JSON>`）。srs 自己把这些文件合成一份：按文件里的 `condition` 挑出适用于本机的（`dipsw` 对照 DIP 开关，`region` 的 `JPN` / `EXP` / `CHN` 对照 `keychip` 的状态 `region`；含有 srs 判断不了的条件的文件不用，并记入日志），表逐项合并、后面的盖过前面的，数组整个替换，最后套上各插件的改动，写到 `%LOCALAPPDATA%\srs`，amdaemon 只读这一份，所以 srs 认为的配置就是 amdaemon 实际读到的配置。游戏插件没有列出的文件（如 `config_hook.json`）不读，想改的内容写进 `change`。amdaemon 自己读多份文件时也几乎如此（读自它的 `ConfigJson::merge`，并用它实测过），不同之处在已知游戏的文件里都没有出现：某个文件里关掉（`enable: false`）的小节，它不取该文件这一节的其他内容，后面的文件若只写一句打开，必填项就缺了，它会拒绝启动，而 srs 这里那些内容照常算数；某个文件的小节里没写 `enable`，它就当作打开，哪怕前面的文件关了它，而 srs 这里保持原样；`input`、`output`、`jvs`、`credit.coin_selector_AS6DB` 里的数组它另有合并方式。它另外声明注册表里 `HKLM\SOFTWARE\TFPaymentService` 整棵子树归游戏自己（e-money 打开时 amdaemon 要在那里建键写值，非管理员会被系统拒绝，随后既不收币也不扣点），经 `launch` 的钩子 `daemon` 交出命令行；游戏握手时按当时的机台算出生效的配置，把读卡器的口与速率声明给 `devices`。srs 不往游戏目录写文件 |
| **`dns`** | `uses = ["srs"]` | SEGA 各类服务器的域名表。按 `[dns]`（`default`、`router`、`startup`、`billing`、`aimedb`）经 `srs` 的 `names` 写出；hook 握手时取走，改动在游戏下次启动时生效（游戏本体的服务器地址本来就是启动认证时拿到的，运行中只换域名会让查卡和游戏数据分属两个服务器）。关掉它，游戏连真实的服务器 |
| **`netenv`** | `uses = ["srs"]` | 店内局域网。按 `[netenv]`（本机与路由器编号、MAC、广播转发）经 `srs` 的 `network` 写出，网段取 `keychip` 的 `subnet`（没有 `keychip` 插件时用自己的 `subnet` 设置）；hook 握手时取走，改动在游戏下次启动时生效。关掉它，游戏看到的是这台电脑真实的网络 |
| **`relay`** | `provides = ["relay"]`, `uses = ["srs"]`（默认关闭） | 转发：让游戏发往服务器的流量都经过 srs 并记入日志。它不往 `names` 里写，而是挂在 `srs` 的 Hook `tables` 上改写各插件合并之后的结果，所以无论是谁、以什么优先级写的域名都经过它。对其中指向服务器的每个域名，在本机 `127.83.82.x` 上监听（首次见到时指向同一服务器的域名共用一个地址，因为 amdaemon 要求其中一些解析结果相同，例如两个路由器域名；端口取 `[relay] ports`），收到的连接原样转发给该域名当前指向的服务器；HTTP 请求会把 `Host` 改回服务器的名字，并且每个请求一条连接，所以每个请求都在日志里。amdaemon 不接受本机地址作为服务器，所以域名实际指向没有人使用的 `192.0.2.x`，再由 `addresses` 把到那里的连接转到监听地址。它不懂任何协议内容；别的插件可以通过它的服务 `relay` 看到并改写 HTTP 回复，还能用它的一个固定地址顶替回复里提到的另一台服务器（`srs_sega::relay::Exchange`），例如下面的 `allnet`。**在线换服**：游戏运行中 `names` 的指向变了（例如改了 `[dns] default`），之后到达的连接就转发给新服务器；凡是引出过另一台服务器的请求，它会向新服务器原样再问一次，换成新服务器给的那台，游戏不知情。只应在两局之间换；游戏启动时从旧服务器拿到的设置和活动要到重启游戏才更新；游戏本体服务器是 `https://` 的不接管。关掉它，一切和没有它时一样 |
| **`allnet`** | 有 `relay` 时用它 | SEGA 启动认证（PowerOn）的知识：回复里有游戏本体服务器的地址，游戏之后不再解析域名，所以把它换成转发的地址，否则游戏会绕过转发。没开转发时什么都不做 |
| **`vfs`** | `uses = ["srs"]` | 机台的各个盘在这台电脑上是哪些文件夹：按 `[vfs]`（`amfs`、`appdata`、`option`）经 `srs` 的 `paths` 写出 `E:`、`Y:`、`C:\Mount\Option` 和 AppUser 目录的去向，并在 `registry` 里写出盘符；缺的文件夹在游戏握手时由它创建，`amfs` 里没有 `ICF1` / `ICF2` 时也由它按游戏 ID 与 `game_version` 生成一份（已有的绝不改动；不知道版本时只提示）；三个文件夹的默认值就是游戏旁边的 `amfs`、`appdata`、`option`。关掉它，游戏去找机台上的盘。amdaemon 自己的 API 里说这些盘在哪的两个函数，也由它经 `functions` 按同一张表回答 |
| **`keychip`** | `provides = ["keychip"]`, `uses = ["srs"]` | 机台系统告诉游戏的 keychip 信息，是注册表里的一组值：按 `[keychip]`（序列号、游戏与平台 ID、店铺网段、地区、系统标志）经 `srs` 的 `registry` 写出；状态 `subnet` 把店铺网段、`region` 把地区告诉其他插件。关掉它，游戏去找真实的 keychip。keychip 的安全功能是设备 `nusec`：`emulate.nusec` 内置 segatools 的那组计费证书与公钥（开着 accounting 的游戏要向 keychip 取这两样，取不到就报 949），`[emulate.nusec]` 的 `billing_ca`、`billing_pub` 可以另指文件 |
| **`system_info`** | `uses = ["srs"]` | 机台系统关于自己的信息（系统版本、平台名、温度阈值等），游戏要在注册表里读到；没有设置，经 `srs` 的 `registry` 写出 |
| **`system`** | `uses = ["srs"]` | 机台主板保存的设置，游戏从系统文件盘上的 `sysfile.dat` 读：免费游玩（`[system] freeplay`）和 DIP 开关（`srs` 的 `dipsw.*`）。游戏握手时由它改写这个文件，文件在哪里按 `srs` 的 `paths` 查；文件由游戏第一次启动时自己生成，所以从第二次启动起生效。关掉它，文件保持原样 |
| **`amvideo`** | `uses = ["srs"]` | 经 `srs` 的 `registry` 告诉游戏用哪个 DLL 设置屏幕、屏幕是什么样。指向的 `$amvideo` 并不存在，它的几个函数由这个插件经 `functions` 写出，什么都不做；关掉它，游戏去找真实的 amvideo.dll |
| **`pcbid`** | `uses = ["srs"]` | 机台主板的序列号（`[pcbid] serial_no`），游戏把电脑名当作它，经 `srs` 的 `pc` 写出。关掉它，游戏看到真实的电脑名 |
| **`clock`** | `uses = ["srs"]` | 游戏看到的时间：日本时区、把每天压缩成 19 小时以跳过维护、拦下改时间，经 `srs` 的 `pc` 写出。关掉它，游戏直接用 Windows 的时间 |
| **`dvd`** | `uses = ["srs"]` | 对游戏隐藏光驱，经 `srs` 的 `pc` 写出 |
| **`display`** | `uses = ["srs"]` | 游戏画面的显示方式（窗口或全屏、边框、大小、显示器），经 `srs` 的 `display` 写出。它不认识任何游戏：每个游戏的插件读出后用自己游戏吃的方式落实——Unity 游戏翻译成启动参数（`launch` 的 `game_args`），Direct3D 9 游戏写进 `srs` 的 `d3d9`，由游戏进程里的钩子照着改窗口。关掉它则游戏按自身方式显示 |
| **`windows`** | `uses = ["srs"]` | 游戏可以对 Windows 做什么：默认拦下重启，经 `srs` 的 `pc` 写出 |
| **`frame.*`（8 个）** | `provides = ["frame.<dev>"]`, `uses = ["devices", "raw.<dev>"]` | 申请 `raw.<dev>` 列出的这一类全部设备，在字节与命令之间转换。机台没有这一类设备、或玩家把它们都留给了游戏时，`raw.<dev>` 不存在，本插件连同其上的 `mux.*`、`emulate.*` 和所有依赖该设备服务的插件都不运行。`nusec`、`hwmon` 没有帧，原样转发 |
| **`mux.*`（8 个）** | `provides = ["mux.<dev>"]`, `uses = ["frame.<dev>"]` | 同一份实现，把命令分给任意多个插件 |
| **`emulate.*`（8 个）** | `provides = ["<dev>"]`, `uses = ["mux.<dev>"]` | 内置处理器，管理 `[emulate.<dev>.*]` 配置并提供简单抽象 |
| **`game.*`（4 个）** | `provides = ["<game>"]`, `uses = ["io4"]`（`game.chusan` 另加 `slider`） | `game.mai2`、`game.mu3`、`game.chusan`、`game.chuni`：机台知识。说明游戏的文件长什么样，好让 `auto` 认出它；给机台的输入起名字（硬件地址 → 名字），包括 `test`、`service`、脉冲 `coin`、摇杆、滑条的列，不碰键盘；把灯板、滑条等设备声明给 `devices`，DIP 开关交给 `srs`，给 amdaemon 的文件清单和改动交给 `amdaemon`，游戏本体要不要 hook 交给 `launch`。`[game.chusan] cabinet = "sp" / "cvt"` 决定其中的差别 |
| **`keyboard`** | `RESIDENT`，按需 `when_service` | 单一内置键盘/鼠标映射插件，根据 `[keyboard]` 与 `Graph` 中的已描述控件动态建立绑定，使用带按键标签的连接写入 `State` |
| **`http`** | `provides = ["http"]` | 仅基于公共 SDK 与 `std::net` 实现的只读 HTTP + RFC 6455 WebSocket API：提供只读 `/api/graph`、`/api/states`，以及唯一实时/输入通道 `GET /api/ws`；按客户端请求按需引用计数订阅状态（无客户端时零订阅，`prefixes` 默认不匹配 `mux.*.commands` 等高频内部日志以保住共享内存快照快路径），仅允许向已描述控件发送输入并在断开或心跳超时时立即释放该连接打开的全部输入；自己不处理的请求（含其他 `/api/*`）经 `Hook("request")` 交给别的插件，并注明是否来自本机（`x-srs-peer`）。默认仅允许 loopback 地址，绑定非回环地址需显式开启 `allow_remote`；无 CORS，WebSocket 握手同样严格校验 `Origin`、`Sec-Fetch-Site` 与 `Host`（`Host` 须指本机：`localhost`、地址（未开 `allow_remote` 时仅回环地址）或 `[http] names` 中的名称，开了 `allow_remote` 也挡住 DNS 重绑定）；`http` 停止后连接线程不再调用它（等正在进行的调用结束，并关闭套接字） |
| **`webui`** | `provides = ["webui"]`, `uses = ["http"]` | 网页外壳：把各插件在状态 `pages` 里声明的页面各放进一个标签页（独立 iframe），并提供公共的 `/ui/srs.css`、`/ui/srs.js`。它不认识任何页面，第三方插件用同一条路（`srs_plugin::web`）。`srs.exe --setup`（状态 `srs.setup`）时打开浏览器，`launch` 则不启动游戏 |
| **`page.dashboard`** | `uses = ["http", "webui"]` | 仪表板：按 `webui` 的状态 `panels` 画出机台，同步灯光，点按即输入，并标出哪些插件能按到哪里。它不懂任何机台，图由 `game.*` 声明（`crates/plugins/src/panels.rs`） |
| **`page.settings`** | `uses = ["http", "webui"]` | 设置页与 `/api/settings`，表单由各插件声明的设置项生成。和 `srs` 一样由宿主直接交给它能力（`manage.rs`：列出插件与设置、校验并就地改 `srs.toml`、保留注释），因为插件之间看不到彼此的设置。只接受本机请求；`secret` 的设置只说有没有设 |
| **`page.about`** | `uses = ["http", "webui"]` | 版本、路径与插件状态 |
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
2. **插件不写配置。** 包括 `auto`：它认出游戏，把结果作为状态发布。唯一的例外是第一次生成 `srs.toml` 时，`auto` 替玩家填好游戏与平台 ID 和 `segatools.ini` 里的设置：这些本就是玩家的选择，只是先给个起点，之后归玩家改。同一次里它还把文件夹从 segatools 的样子收拾成 srs 的样子：`segatools.ini` 里 `[…io] path` / `path32` / `path64` 指的 IO DLL 移进插件目录（和任何运行中放进插件目录的文件一样，随即被加载），只有 segatools 才用得到的文件（调用 `inject` 的启动脚本、`inject` 本身、脚本里 `-k` 指的以及名字带 `hook` 且会读 `segatools.ini` 的 DLL）移进 `segatools_backup`；`segatools.ini` 在有 IO DLL 时留在原处（它们自己会读），没有时也移进去。不删除、不覆盖任何文件，移不了的留在原处，做了什么写在 `srs.toml` 开头的说明里。`srs.toml` 只有玩家会写；srs 只在里面生成说明，并以注释形式列出可设置的项和它们的默认值，只有没被注释掉的行才是玩家的设置。没有任何插件使用的设置，srs 会把它停用（`#~` 行）而不是删除，值不变，用得上时自动恢复。
3. **状态只能由插件改。** 想改某个状态就写插件（或装一个现成的）。每个插件以自己的身份写值，取值规则是总线已有的那套，不另设"配置覆盖插件"的规矩：
   - 单个值：取优先级最高的来源（外部插件排在内置插件之后，优先级更高；同类按 `order` 与加载顺序）。
   - 列表：所有来源的并集。
4. **插件停掉，它写的状态由总线撤回**，下一个来源的值接上；再加载就回来。状态因此始终一致，不会残留旧值。
5. **读状态的一方写明自己什么时候读。** 有的持续读（io4 每次轮询读按键，立即生效）；有的只在某个时刻读一次（launch 在启动进程时读命令与注入的 DLL，hook 在握手时读设备端口，`system` 在握手时读 dipsw，游戏在启动时读 dipsw）。只读一次的，之后的变化记一条日志"下次启动生效"，和真机拨了 DIP 开关要重启一样。
6. **改写状态的插件读的是它自己的数据，不是配置。** 不写代码也能用的改写插件，数据文件跟插件放在一起（如 `srs_plugins` 里的 `.toml`），不进 `srs.toml`：放进去就生效，删掉就恢复。

### 机台描述

机台描述不是静态文档，而是各服务下的成员、引用关系与按连接记录的活跃状态。`srs.exe --describe` 启动全部插件、不启动外部游戏进程，按服务打印所有状态值、引用边（`ref name -> target`）、每条连接的插件名与标签（`<- keyboard [F1]`）以及钩子链：

```
[devices]  (devices)
  declare = led_left led15093.0 serial 22 115200  <- data.my-cabinet
  declare  <- game.chusan
    led_left led15093.0 serial 20 115200
    led_right led15093.1 serial 21 115200
    slider serial 1 115200
  declare = nfc serial 4 115200  <- amdaemon
[mai2]  (game.mai2)
  p1_button1 -> io4.switch.0.2
  coin -> io4.coin
[srs]  (srs)
  dipsw.1 = 00  <- data.my-cabinet
  dipsw.1 = 01  <- amdaemon
  dipsw.2 = 00  <- game.chusan
  hook handshake: amdaemon -> devices
  hook tables: relay
  conn test <- keyboard [F1]
[nfc]  (emulate.nfc)
  conn scan <- keyboard [Enter]
```

### 各插件的分工

- **`auto`**：认出游戏，以状态发布 amdaemon 的位置和默认的游戏 exe（`[launch] game` 留空时用它）。第一次生成 `srs.toml` 时替玩家填好游戏与平台 ID、vfs 目录（见规则 2）。
- **游戏插件**（如 `game.chusan`）：机台知识。由 `cabinet` 推出 dipsw2/3、LED 板的端口、有没有 VFD、滑条、游戏本体要不要 hook；把这个游戏给 amdaemon 的文件清单和需要的改动（如 2.55 的旧版认证）交给 `amdaemon`；把设备登记给 `devices`。
- **`amdaemon`**：amdaemon 的知识，不认识任何具体游戏。由 `delivery` 推出 dipsw1；游戏插件列出的 JSON 文件由它按各自的 `condition`（`dipsw`：sp / cvt 看开关 3，server / client 看开关 1；`region`：对照 keychip 的地区）挑出适用的，连同各插件交来的改动合成一份交给 amdaemon，所以游戏插件只列文件名，不必挑文件。从合成的结果里读出读卡器的口与速率交给 `devices`；拼出启动命令。
- **`devices`**：内置每台机台都有的设备（io4、读卡器、keychip 等），加上插件登记的设备，注册为传输通道。
- **`srs`（内核）**：dipsw 等发给 hook 的值，由插件经总线交给内核，在 IPC 握手时下发。

### 输入：地址、名字与按键

三件事分属三个地方：

| 映射 | 是什么 | 归谁 |
| :--- | :--- | :--- |
| 硬件地址 → 名字与控件描述 | 机台知识，固定不变：`chusan.ir1` 是 `io4.switch.0.13` | 游戏插件，用 `Export::control` 一步定义引用、声明式 `RefTransform` 与 `Control` 描述 |
| 名字 → 按键 | 玩家的意图 | 单一 `keyboard` 插件的配置 `[keyboard]`（如 `chusan.ir1 = "4"`、`io4.switch.0.2 = "Space"`、`nfc.scan = "Enter"`） |
| 输入设备本身 | 键盘、鼠标、手柄、网页面板、手台 | 各自独立的插件，通过 `Graph` 发现控件并打开带标签的 `Interface::state_as` 连接 |

- `emulate.io4`、`emulate.slider` 将硬件引脚/滑条列描述为 `Advanced` 控件；`emulate.nfc` 提供 `Normal` 级别的 `scan` 状态供 `card_file` 触发，彻底不再直接读键盘。
- 游戏插件用 `control` 在单一真值表上声明玩家按键（`Normal` 级别，含多语言、分组、顺序）、`test`/`service`/`coin`（作为到 `io4` 的透明 `Ref`）、`mu3.lever`（双向 `IntConvert` `Axis`）以及 `chusan.slider.1..16.up`/`.down`（滑条每列的上下两格）；`touch` 保留为无描述的内部引用供 `legacy/*` 使用。按键没有整块位图入口：一次读出多个键的来源（`legacy/*`）用 `srs_sega::Buttons` 逐键写，只写变了的键。
- 单一 `keyboard` 插件通过 `Ctx::graph()` 发现活跃控件，为需要的服务动态挂载 `ctx.when_service`，并在专用线程上用一个不可见窗口接收 Raw Input（`WM_INPUT`：键盘常开，绑定 `Mouse` 时才加上鼠标；无论谁在前台都收得到）。按键的状态只来自这些事件：每个事件说明哪个键按下或松开，鼠标事件说明移动了多少（会报绝对位置的设备，如远程桌面，则按它报的位置）。不安装钩子，不向系统查询按键状态，也没有定时器和轮询；Windows 在通知按键变化的那一刻，查询到的仍是变化之前的状态，两者并用会把一次按键算成两次。事件按不可变快照即时写入 `State`；服务或拓扑变更时重建并释放消失的连接，保证不卡键。
- 只能依赖轮询的旧式 segatools IO DLL（`legacy`）支持通过 `[legacy].poll_rate_hz`（默认 `1000` Hz，范围 `60..=4000`）配置并热更新轮询频率：更高频率缩短采样延迟但提高 CPU 与 `dllhost` IPC 开销，更低频率省 CPU 但增加最多一个周期延迟。

### 和现状相比要改的

- ~~`devices`、`launch`、内核从总线读结构类的值；`auto` 不再写；`game.chusan` 的 `cabinet`、`amdaemon` 的 `delivery`。~~ 已完成。`[launch] daemon` 和 `game` 一样留作玩家的选择，留空时用插件给的。
- ~~键盘移到 `keyboard` 插件；`emulate.slider` 按列的状态。~~ 已完成。
- ~~刷新时没被玩家设置的项以注释列出；`srs.exe --describe`；`srs_plugins` 里的 `.toml` 数据插件（`data`）；`io4` 的 `active_low` 改成状态，取最后加载的插件的，`[emulate.io4.switch]` 去掉。~~ 已完成。

## 7. 通知型状态（原事件）命名与性能红线

原有事件已全部统一为带适当 `MergeMode` 的 `State`，并保留三段式命名 **`<域>.<对象>.<动词过去式>`**（及简短信号状态名）：

| 服务 / 域 | 状态名 | 触发时机与载荷 |
| :--- | :--- | :--- |
| `nfc` | `nfc.polling.changed` | `START_POLLING` (`1`) / `STOP_POLLING` (`0`) |
| `nfc` | `nfc.card.detected` | 边沿触发：卡片出现或更换 (`CardEvent`) |
| `nfc` | `nfc.card.read` | 每次 `CARD_DETECT` 向游戏返回卡片 (`CardEvent`) |
| `nfc` | `nfc.card.removed` | 边沿触发：卡片离开读卡器 |
| `nfc` | `nfc.led.changed` | RGB 灯光变更 (`r, g, b`) |
| `nfc` | `nfc.led.thinca` | 原始 `0x82` Thinca 灯光载荷 |
| `nfc` | `nfc.mode.normal` | 收到 `TO_NORMAL_MODE` (`0x62`) |
| `io4` | `io4.coin` | 0 号投币口的投币开关，是按钮（`MergeMode::Or`，一个字节，非 0 为闭合）：闭合的那一刻计一枚。多个来源同时按着只算一次闭合，所以键盘插件和同样读键盘的 IO DLL 读到同一次按键时只投一枚 |
| `io4` | `io4.coin.add` | 别处已经数好的硬币（实体板的计数器、`chuniio` 的计数、`Io4::insert_coin`）：`chute: u8, count: u16` |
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
| `srs` | `srs.hook.ready` / `srs.settings.declared` / `exit` | 带 hook 的进程已读到配置；运行中插件声明的设置与段；退出请求（`code: u32`） |
| `launch` | `launch.process.started` / `launch.process.exited` | 子进程启动/退出 |
| `mux.<device>` | `commands` | 原始命令与回复快照（仅在有订阅者时构造与广播） |

**性能红线**：
1. 禁止对高频无变化轮询帧（如 1000Hz 空 `io4` poll）无条件广播，仅广播状态边沿变化。
2. 所有广播点在构造载荷前先检查 `has_subscribers()`（无锁原子计数），0 订阅者时零分配跳过。
3. C ABI (`include/srs_plugin.h`) 与 Rust SDK (`crates/srs-plugin`) 暴露对等的原语与载荷布局，载荷格式见 [docs/plugins.md](./plugins.md#payloads)。
