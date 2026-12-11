# 插件生命周期草案（ABI v6）

状态：方向已确认。**第 1 至 3 步已实现**，ABI v6 就此定型，用法见 [plugins.md](../plugins.md)。其余尚未开始。当前行为见 [ARCHITECTURE.md](../ARCHITECTURE.md)。

目标是让插件在运行中的任何时刻都能干净地启动、停止、重来，依赖它的东西自动跟着变。参照 [cordis](https://github.com/cordiverse/cordis) 的 effect / fiber 模型，但按原生代码和街机游戏的约束取舍。

本草案覆盖三件事，合并为一次 ABI 升级：实例与副作用归属、响应式依赖、配置下发。服务包装与游戏进程内插件留到之后，只在这里预留位置。

## 1. 写起来是什么样

以下为设计时的写法，细节以 [plugins.md](../plugins.md) 为准：`Ctx` 最终沿用了原名 `Host`。

### 普通插件：刷卡

```rust
config! {
    struct Settings {
        /// 0.0.0.0:8765 lets others on your network scan cards, too. There is no password.
        listen: String = "127.0.0.1:8765",
        /// How long the card stays on the reader
        hold_ms: u64 = 1000,
    }
}

struct NetworkCard;
export!(NetworkCard);

impl Plugin for NetworkCard {
    const NAME: &'static str = "network_card";
    const PROVIDES: &'static [&'static str] = &["network_card"];
    type Config = Settings;
    type Uses = Nfc;

    fn start(ctx: &Ctx, config: Settings, nfc: Nfc) -> Result<Self> {
        let scanned = ctx.provide("network_card")?.event("scanned")?;
        let listener = TcpListener::bind(&config.listen)?;
        listener.set_nonblocking(true)?;
        let hold = Duration::from_millis(config.hold_ms);
        ctx.spawn("http", move |stop| {
            while stop.sleep(Duration::from_millis(50)) {
                while let Ok((stream, _)) = listener.accept() {
                    scan(stream, nfc, scanned, hold, &stop);
                }
            }
        })?;
        Ok(Self)
    }
}
```

与 v5 相比：令牌消失，依赖直接作为参数传入；配置是结构体，不再逐个查键；没有任何清理代码。改 `listen` 后保存 `srs.toml`，实例自动重启，端口随之释放并重新绑定。

### 依赖随时出现或消失：手柄

```rust
fn start(ctx: &Ctx, config: Settings, (): ()) -> Result<Self> {
    let (pad, keys) = (config.pad, parse(&config)?);
    ctx.when(move |ctx, (game, io4): (Mai2, Io4)| watch(ctx, pad, buttons(&game, &keys)?, None, io4));
    ctx.when(move |ctx, (game, io4): (Mu3, Io4)| watch(ctx, pad, vec![], Some(game.lever()?), io4));
    Ok(Self)
}
```

`ctx.when` 开一个**子作用域**：服务在时执行，服务消失时撤销其中的一切，服务回来时重新执行。它取代 v5 的 `optional`。

### 不能重来的插件：hinata

生产版 hinata 的 USB 设备、tokio 运行时和后端列表都是进程级全局状态，停掉重来不现实。这类插件声明自己常驻：

```rust
impl Plugin for Hinata {
    const NAME: &'static str = "hinata";
    /// USB devices, tokio and the backends are global, so there is no starting over.
    const RESIDENT: bool = true;
    type Config = Settings;
    type Uses = ();

    fn start(ctx: &Ctx, config: Settings, (): ()) -> Result<Self> {
        backend::init();
        let reader = Arc::new(Mutex::new(SegaReader::new(&config)));
        ctx.when(|ctx, vfd: Vfd| vfd.on_text(backend::vfd_text));
        let shared = reader.clone();
        ctx.when(move |ctx, nfc: Nfc| {
            let reader = shared.clone();
            nfc.commands().on_command(move |req| reader.lock().unwrap().handle(req))
        });
        Ok(Self { reader })
    }

    fn update(&mut self, config: Settings) -> Result<Update> {
        backend::apply(config.brightness, config.tunion);
        self.reader.lock().unwrap().apply(&config);
        Ok(Update::Applied)
    }
}
```

`nfc` 重启时只有那个子作用域重跑，USB 连接不受影响。`Option<T>` 配置项能区分"没设"与"设成默认值"，hinata 现有的"与 ini 默认值比较来猜是否设置过"可以删掉。

## 2. 实例与作用域

**实例**是一个插件带着一份配置的一次运行。**作用域**是副作用的归属单位：实例本身是根作用域，每个 `ctx.when` 是一个子作用域。

所有会留下痕迹的操作都记在作用域上：提供服务、写 `State`、挂 `Hook`、订阅 `Event`、接管设备、`ctx.spawn`、`ctx.on_stop`、`ctx.when`。没有绕过作用域的注册入口。

归属由**句柄**决定：经哪个作用域得到的服务，注册就算在哪个作用域上，因此注册函数不需要另外传 `ctx`。代价是在 `ctx.when` 里不能用外层的句柄注册，否则每次重跑都会多留一份；子作用域要用的服务都应写进它自己的参数，例如 `|ctx, (game, io4): (Mai2, Io4)|`。

### 停止顺序

1. 先停掉依赖本作用域所提供服务的其他作用域（它们清理时还能用这些服务）。
2. 关闭入口：宿主不再发起新的回调；撤销全部注册；队列里未送达的事件丢弃。此后 `State::set` 不起作用。
3. 等正在执行的回调返回。
4. 发出停止信号，按注册的相反顺序执行 `on_stop`，并等 `ctx.spawn` 的线程结束。
5. 丢弃插件对象和回调闭包。Rust 插件的清理写在 `Drop` 里即可。
6. 句柄失效。

启动失败、panic、被替换、配置变化、禁用，走的都是同一条路径。v5 中"标记死亡"的特判全部删除。

### 句柄

句柄仍是可随意复制的指针。停止后，句柄里的内容被清空，但句柄本身那几十字节不回收，因此残留线程误用旧句柄只会得到空操作或错误，不会访问非法内存。泄漏量等于重启次数乘以句柄数，可以忽略。

### 停不下来的插件

第 3、4 步最多等 5 秒。超时则把实例标为失败并在日志中写明卡在哪个线程或回调，它的内存保留不回收，也不再启动新的副本。**不强杀线程。**

### 线程规则

所有启动和停止都在一个专用的生命周期线程上依次进行。插件回调里请求停止或重启自己只是排队，立即返回；插件不得在回调里等待生命周期变化。

## 3. 响应式依赖

| 状态 | 含义 |
|---|---|
| 等待 | 缺少 `Uses` 中的服务，日志写明缺哪个 |
| 启动中 / 停止中 | 过渡状态 |
| 运行 | 它提供的服务此时才对别人可见 |
| 候补 | 有优先级更高的实例正在提供同一服务 |
| 失败 | `start` 返回错误、panic 或停不下来。配置改变或 DLL 更新后重试，不自动反复重启 |

- `Uses` 里的任一服务换了提供者，实例整体重启。`ctx.when` 里的服务变化只影响那个子作用域。
- 同一服务有多个提供者时，优先级沿用现有规则：外部高于内置，外部之间看文件名。高优先级的停止或失败，候补自动接手。v5 的"覆盖"与"回退"由此成为同一条规则。
- 启动游戏前，宿主等所有实例进入稳定状态。在此期间，低优先级提供者会先等高优先级的出结果，避免开机时反复切换。
- 循环依赖表现为双方都在等待，日志直接说明。

常驻插件不能声明 `Uses`，只能用 `ctx.when`，由加载器检查。常驻实例只在 `srs` 退出时停止；禁用它、更换它的 DLL，日志提示需要重启 `srs`。

## 4. 配置下发

配置由宿主解析后交给实例，插件不再去查。`Service("config")`、`Hook("keys")`、`Hook("default")`、`Config::hidden()` 随之删除。

```toml
[plugin.network_card]          # 实例名，默认就是插件名
listen = "127.0.0.1:8765"

[plugin.second_pad]            # 同一插件的第二份
use = "xbox_controller"
pad = 1

[plugin.emulate]               # 点号前缀仍按组级联 enable
enable = false
```

- 现有写法不变。`use`、`enable`、`games`、`provides`、`uses` 是保留键，后两个暂不生效，留给第 6 节。
- 放进 `plugins` 文件夹而没有配置的插件，照旧用默认值启动一份。
- `config!` 生成结构说明：键、类型、默认值、文档注释。宿主据此检查类型、指出拼错的键，`auto` 据此写入带注释的默认值，不再靠运行时偷记。
- 监视 `srs.toml`：只有配置真正改变的实例会收到 `update`。返回 `Applied` 表示已就地生效，默认实现返回 `Restart`。文件写到一半或语法有误时保留旧配置并报告。
- `[launch]`、`[platform]`、`[vfs]` 等在游戏进程启动时已经用掉，改动后提示需要重启游戏。
- **替换配置来源**仍然可行：插件提供 `config_source` 服务，交出整份设置，之后可以随时推送新版本。宿主先启动它，再据此建立其余实例。它自己的设置只能来自 `srs.toml` 或环境变量，以免循环。

## 5. 热更新与游戏的关系

### 更换 DLL

仅在开发模式（`SRS_DEV=1`）下启用。加载的是 DLL 的副本，因此编译器可以直接覆盖原文件；检测到变化后停掉旧实例，从新副本启动。旧副本留在内存里，永不卸载。若插件自己用 `std::thread::spawn` 开了线程，宿主无从得知，旧线程会继续运行，因此文档要求一律使用 `ctx.spawn`。

### 重启设备插件时，游戏看到什么

- 游戏进程与 `srs.exe` 之间的通道不断开，每次请求本来就是现查当前接管者。
- 接管者空缺时，请求最多等 500 毫秒；仍然空缺则按"设备没有响应"处理。读取不等待，直接返回"还没有数据"。新的接管者会补收到一次 `on_open`。
- **协议状态会丢。** 例如替换 `nfc` 后，游戏若不重新发送 `start_polling` 就读不到卡。第一版不处理，先在真实游戏里看影响，再决定是否提供跨重启保存状态的办法。只改配置时，内置设备插件应尽量用 `update` 就地生效来避免这个问题。
- 设备清单在游戏进程启动时固定。之后才被接管的设备，日志提示需要重启游戏。

## 6. 预留，不在本次实现

- **包装服务**：实例同时声明提供和使用同一服务时，它用到的是优先级低一级的那个提供者。规则与第 3 节的候补相容，届时不需要改 ABI。
- **给服务改名**：在配置里写 `provides = { nfc = "nfc.2p" }`，使同一提供者的两份互不冲突。
- **游戏进程内的插件**，以及 `launch`、`net` 改为真正的插件或移回内核。

## 7. C ABI

- 导出不变：`srs_plugin_abi` 与 `srs_plugin_register`。
- 登记内容变为：名字、游戏、提供与使用的服务、是否常驻、配置结构表，以及 `start`、`update` 两个函数。
- 归属取自句柄，现有注册函数的签名不变。新增 `srs_when`；`srs_on_stop` 与 `srs_is_stopping` 已加入。
- `srs_on_stop` 的回调执行时，宿主保证不再调用该实例的任何函数，所以可以在其中释放内存。线程也在其中结束。
- 令牌相关函数删除。`start` 按声明顺序收到各服务。

## 8. 什么留在内核

总线（服务、`State`、`Hook`、`Event`、`CommandChannel`）、实例与作用域、加载器、配置树、IPC、ABI。cordis 同样把事件、注册表、反射和日志内置在核心里。其余都应当是插件，并且只用公开接口。

## 9. 实施与验收

每一步都保持测试通过。

| 步骤 | 内容 | 验收 |
|---|---|---|
| 1 ✅ | 作用域与停止顺序；内置插件全部迁移 | 逐个停掉每个插件，总线上不留它的任何注册；在回调高频执行时反复启停一千次，无崩溃、无死锁 |
| 2 ✅ | 响应式依赖与候补 | 运行中停掉外部 `nfc`，内置版接手，依赖方恢复；停掉 `io4` 时 `game.*` 进入等待，回来后恢复 |
| 3 ✅ | 配置下发、监视文件、多实例 | 假游戏运行中改键位立即生效且进程不重启；同一插件开两份；拼错的键被指出 |
| 4 | 开发模式热更新 | 假游戏运行中更换 DLL，新代码生效 |
| 5 | 迁移 `hinata-aimeio-rs` | 真实游戏中刷卡、灯光、`nfc` 重启后恢复 |

与草案不同之处：

- `config_source` 补充并覆盖 `srs.toml`，而不是取代它；没有 `srs.toml` 时效果相同。
- 与插件同名的服务随实例改名，例如第二份 `network_card` 提供的是 `second`。否则第二份永远只能候补。第 6 节的通用改名仍未实现。
- 服务按名字取得，只要登记过；令牌全部取消。

### 真实游戏中的结果（maimai DX 1.70，联网待机，第 2 步）

游戏持续轮询读卡器时修改 `srs.toml`，从生效到游戏再次成功读卡：

| 操作 | 恢复用时 |
|---|---|
| 改 `nfc` 的一项设置 | 0.6 秒 |
| 停用 `nfc` 1 秒后恢复 | 1.5 秒 |
| 停用 `nfc` 15 秒后恢复 | 2.7 秒，游戏自己重新初始化了读卡器 |
| 改 `io4` 的按键 | 0.03 秒 |
| 重启 `devices`（连带全部设备插件） | 0.5 秒 |

游戏没有报错。它每次读卡都重新发送 `start_polling`，所以第 5 节担心的协议状态丢失在这款游戏上不存在。第 3 步之后又测了一次：改设置、再开一份插件、写错键名，均即时生效且游戏不受影响；由 `legacy` 加载的 `hinata.dll` 正常工作，`nfc` 重启后自动接上而不重新初始化。都没有测试刷卡登录。

## 10. 代价与风险

- 所有插件都要改写，不只是重新编译。旧的 `aimeio` / `mai2io` 由 `legacy` 加载，不受影响，但它们没有停止接口，一律按常驻处理。
- 每次回调多一次进出登记，每次使用句柄多一次有效性检查。实测一次 `io4` 轮询（不含管道往返）从约 1.1 微秒增至 2.1 微秒。
- 死锁是主要风险：生命周期线程在等某个回调，而那个回调又在等别的实例。靠第 2 节的线程规则和超时兜底，第 1 步的压力测试专门覆盖。
