# 插件开发指南

> 适用契约：`wpa@1.4.0` · 宿主：windpencilagent 0.1.6
>
> 本文档面向三类插件作者：写 **wasm 工具组件** 的人（主要篇幅）、写 **页面/钩子组件** 的人、
> 以及只想把 **本机已有程序** 接进来的领域作者。

---

## 0. 先选形态

在写第一行代码前，先决定插件长什么样。三条路，代价与能力差得很远：

| | wasm 工具组件 | exe 外部工具 | 内置工具 |
|---|---|---|---|
| 形态 | `.wasm` 放进 `components/` | `domain.toml` 里一条 `[[external]]` | 改 `wpa-core` 源码 |
| 适合 | 纯计算、需要跨平台分发、要读写 kv、要声明页面 | 已经有现成的命令行程序，不想重写 | 项目维护者自己 |
| 权限 | 由 world 决定（base/standard/full），配置里再开白名单 | 无沙箱，按声明里的 `risk` 走审批 | 无 |
| 分发 | 单文件，复制即可 | 跟领域包一起走 | 跟随主程序 |
| 上手成本 | 中（Rust + `no_std` + WIT） | 低（改 6 行 TOML） | 高 |

判断顺序：

1. **已经有能跑的可执行程序？** → 走 [§5 exe 外部工具](#5-exe-外部工具domaintoml)。不要为了"更正式"去包一层 wasm。
2. **纯文本/纯计算，不需要任何外部能力？** → 走 `base` world 的工具组件（[§2](#2-工具型组件重点)）。零权限，最安全。
3. **要读文件 / 发 HTTP / 起进程 / 调别的工具？** → `full` world，并在配置里逐项开白名单（[§7](#7-权限与安全模型)）。
4. **要一张自己的界面？** → 先读 [§3.4](#34-动作名是宿主的按钮不是你的) 的限制。当前版本里，第三方组件**不能**凭自己发明的动作名获得可用的按钮。

> 一句话：**工具型插件不要声明页面。** 页面是宿主与内置组件之间的约定，不是开放扩展点。

---

## 1. 契约速览

WIT 契约在仓库 [`wit/`](../wit) 下，七个文件：

| 文件 | 内容 |
|---|---|
| `worlds.wit` | 三层权限面：`base` / `standard` / `full` |
| `core.wit` | 每个组件都必须实现的七个函数 |
| `types.wit` | 稳定层类型：工具描述、结果、错误、配置卡片 |
| `ui.wit` | 页面声明（仅 `full` 可导出） |
| `host.wit` | 宿主能力：log / kv / http / filesystem / process / tools |
| `session.wit` | 回合上下文（仅 `standard` 及以上） |
| `hooks.wit` | 事件钩子（仅 `standard` 及以上） |

### 1.1 三个 world

| world | import 面 | export 面 | 能做什么 |
|---|---|---|---|
| `base` | 无 | `core` | 纯计算。拿不到时间、文件、网络、进程 |
| `standard` | `session` | `core` + `hooks` | 可读回合上下文、可介入事件流 |
| `full` | 上面全部 + `log` `kv` `http` `filesystem` `process` `tools` | 上面全部 + `ui` | 全部能力，但每项都要配置白名单 |

> `standard` 有一条容易踩的硬校验：组件必须**实际用到** `session`（例如在钩子里调一次
> `session::current()`）。完全不碰它时，wasm 里不会有这条 import，装载期会报
> 「清单声明 world=standard，但组件没有 import session」。反过来，`standard` 组件
> 不能 import 六个能力接口中的任何一个，需要能力就必须升 `full`。

**权限面是静态的**：宿主 linker 只注册该 world 声明过的 import，没声明的接口在**实例化阶段**就失败。
不是"运行时查表拒绝"，而是组件根本链接不进来。所以：

- `base` 组件里写 `kv::get(...)` 会编译失败（没有该 import），不需要靠自觉；
- `full` 组件即使 import 了 `http`，只要配置里 `http_hosts` 为空，每次调用仍然被拒；
  **注册 ≠ 有权限**，两道闸是分开的。

### 1.2 `core` 的七个函数

| 函数 | 何时被调 | 实现要求 |
|---|---|---|
| `describe() -> plugin-manifest` | 装载后、自检时 | **纯静态**，禁止副作用；返回 id/name/version/abi/sandbox 等 |
| `tools() -> list<tool-spec>` | 装载时缓存一次；之后读缓存 | 纯静态；空表 = 纯钩子组件 |
| `risk_for(tool, args) -> risk-tier` | 每次工具调用**审批前** | 必须按参数判定；不会给你 JSON 解析器，自己按需扫 |
| `call(req) -> result<tool-reply, tool-error>` | 模型调用该组件的工具时 | 唯一有副作用的入口；失败用 `tool-error` 分类 |
| `prompt_sections() -> list<prompt-section>` | 装配期、每回合重建提示词时 | 纯读；用来把"当前状态"注入 system prompt |
| `settings() -> settings-schema` | 配置页渲染时 | 声明配置卡片；取值存组件 kv |
| `shutdown()` | 卸载/退出 | 清理；可以不做事 |

两个容易踩的点：

- **`tools()` 只会在装载时被读一次**，工具面缓存下来供 `tools.invoke` 做无锁判定。
  运行中动态增删工具不会生效。
- **`prompt_sections()` 会被反复调用**（每次重建 system prompt）。它必须很快且无副作用，
  不能在里面写文件、发请求。

### 1.3 工具描述怎么写

`tool-spec` 七个字段，每个都直接进模型上下文或审批链：

```wit
record tool-spec {
  name: string,            // 全局唯一，`命名空间.动作`，如 `demo.echo`
  brief: string,           // 一行摘要，只给 UI 工具列表，不占模型 token
  description: string,     // 给模型看的完整语义：何时用、何时不用、参数含义
  input-schema: string,    // JSON Schema 字符串（宿主会解析，必须是 JSON 对象）
  capabilities: list<string>, // 受控词表，供能力解析
  risk: risk-tier,         // 静态典型档位；真实审批看 risk_for
  concurrency-safe: bool,  // 标 true 表示可并行；拿不准就 false
}
```

规范（不是风格偏好，是影响模型行为的硬约束）：

| 字段 | 要求 | 反例 |
|---|---|---|
| `name` | `<组件命名空间>.<动词或名词>`，小写，只含 `a-z0-9_-.` | `Echo` / `demo-echo/run` |
| `brief` | ≤ 20 字，动词开头，说"做什么" | "这是一个用于回显文本的工具" |
| `description` | 说清**何时该用、何时不该用**、每个参数的语义与取值 | 只重复 brief |
| `input-schema` | 顶层必须是 `object`；`required` 只列真正必填的；每个属性带 `description` | `{"type":"string"}` |
| `risk` | 只读/纯计算 `none` 或 `low`；写盘 `medium`；删改/执行 `high`；不可逆 `critical` | 一律填 `low` |
| `concurrency-safe` | 无共享可变状态才 `true` | 有写盘还标 `true` |

**工具名全局唯一**。与 `read` / `write` / `edit` / `bash` / `use` 或其它组件重名时，
不是"跳过这个工具"，而是**整个 Agent 装配失败**（`RegistryError::Conflict`）。

注意 `components` / `tools` 自检只做装载与工具面读取，**不注册工具**，所以重名冲突
在自检里看不出来——启动 GUI 或 TUI 时才会报"工具名冲突"。新增组件后跑一次真实启动，
或者先确认名字带了独有命名空间。

### 1.4 结果与错误

```wit
record tool-reply {
  ok: bool,
  summary: string,                 // 给模型的精简回显，自己负责截断
  detail: option<detail-body>,     // 结构化明细：text / json / file-ref
  duration-ms: u64,
}

variant tool-error {
  invalid-args(string),      // 参数错：模型能改
  permission-denied(string), // 越权：模型改参数也没用
  timeout,
  runtime(string),           // 其它故障
}
```

- 参数错误必须用 `invalid-args`，并**说清哪个参数、期望什么**。模型靠这句话自我修正；
  含糊的 "调用失败" 会让它重试同一份错误参数。
- `summary` 会被直接塞回对话。**自己截断**：几百行输出会挤掉上下文。
  仓库里内置工具统一用 `16_000` 字符上限（`wpa_core::tools::MAX_TOOL_OUTPUT`），
  组件没有这个工具函数，自己 `chars().take(n)`。
- 业务失败用 `ok: false` + 人类可读 `summary`，不要用 `Err(runtime(...))`——
  后者在客户端会被渲染成"组件调用失败"，读起来像插件崩了。

### 1.5 页面协议（仅 `full`）

`ui.wit` 只有一种能力：**声明一页有哪些数据、按什么结构排**。没有布局、没有颜色、没有回调。

五种块：`stats` / `entries` / `table` / `form` / `board`。
九种字段控件：`text` / `secret` / `boolean` / `items` / `path` / `int` / `float` / `slider` / `choice`。
（宿主自己的页面另有 `dir`：与 `path` 同为"输入框 + 「…」"，区别只是弹目录对话框。）

细节在 [§3](#3-页面型扩展可选)。再次强调：如果你只是写工具，**跳过这一节**。

---

## 2. 工具型组件（重点）

### 2.1 工程骨架

组件是**独立 Cargo 工程**，不共享主仓依赖图——第三方拿到目录就能单独编译。

```text
components-src/mycomp/
├── Cargo.toml
└── src/
    ├── lib.rs        # 实现 core（+ 可选 hooks / ui）
    └── guest_rt.rs   # no_std 运行时，原样复制，不要改
```

`Cargo.toml`（照抄，只改 `name` 与 `[lib].name`）：

```toml
[package]
name = "mycomp-component"
version = "0.1.0"
edition = "2021"

# 独立于主 workspace：组件必须能单独交给第三方编译，不共享主仓依赖图。
[workspace]

[lib]
name = "mycomp"
crate-type = ["cdylib"]

[dependencies]
wit-bindgen = { version = "0.57.1", default-features = false, features = [
    "macros",
    "realloc",
    "bitflags",
    "macro-string",
] }

[profile.release]
opt-level = "s"
strip = true
lto = true
panic = "abort"
```

为什么是 `no_std`：组件运行在 wasm32-wasip2 沙箱里，用不到标准库的线程、文件、时钟；
`no_std` 把产物体积压到 20KB 量级，也避免 std 拉起一堆用不上的 WASI import（会让 world 对不上）。

`guest_rt.rs` 提供四样东西，缺一不可：

1. 一个 bump 分配器（`#[global_allocator]`）——`alloc` 要有地方要内存；
2. `panic_handler` → `unreachable`（trap 由宿主熔断兜住）；
3. `memcpy` / `memmove` / `memset` / `memcmp`——`wasm32-wasip2` 的 compiler_builtins 不提供，
   链接阶段会报 undefined symbol；
4. `cabi_realloc`——wit-bindgen 认为 std 会提供，`no_std` 下必须自己导出。

**直接复制 [`components-src/todo/src/guest_rt.rs`](../components-src/todo/src/guest_rt.rs)，不要改写。**
里面只有 `HEAP_PAGES` 一个可调参数（默认 8 页 = 512KiB）；组件要拼大字符串时再调大。

### 2.2 最小可运行示例

下面这份代码是**实际编译并装载验证过**的（`base` world，零权限，一个 `demo.echo` 工具）。

```rust
//! 最小工具组件（base world，零外部能力）。

#![no_std]

extern crate alloc;

mod guest_rt;

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;

wit_bindgen::generate!({
    path: "../../wit",      // 工程在 components-src/<名>/ 下；放别处按实际相对路径改
    world: "base-plugin",
});

use exports::windpencil::wpa::core::{
    Guest, PluginManifest, PromptSection, SettingsSchema, ToolError, ToolReply, ToolRequest,
    ToolSpec,
};
use windpencil::wpa::types::RiskTier;

struct Echo;

impl Guest for Echo {
    fn describe() -> PluginManifest {
        PluginManifest {
            id: "demo.echo".to_string(),
            name: "回显".to_string(),
            version: "0.1.0".to_string(),
            abi: "wpa@1.4.0".to_string(),
            sandbox: "base".to_string(),
            description: "把输入原样回显，用来验证工具链路".to_string(),
            capabilities: vec!["text".to_string()],
            depends_on: vec![],
            phases: vec![],
            min_host_version: None,
            hook_priority: 100,
        }
    }

    fn tools() -> Vec<ToolSpec> {
        vec![ToolSpec {
            name: "demo.echo".to_string(),
            brief: "原样回显一段文本".to_string(),
            description: "把 text 原样返回。用于确认工具链路是否通。".to_string(),
            input_schema: r#"{"type":"object","required":["text"],"properties":{"text":{"type":"string","description":"要回显的文本"}}}"#.to_string(),
            capabilities: vec!["text".to_string()],
            risk: RiskTier::None,
            concurrency_safe: true,
        }]
    }

    fn risk_for(_tool: String, _args: String) -> RiskTier {
        RiskTier::None
    }

    fn call(req: ToolRequest) -> Result<ToolReply, ToolError> {
        match req.tool.as_str() {
            "demo.echo" => {
                let text = arg_str(&req.args, "text")?;
                Ok(ToolReply {
                    ok: true,
                    summary: text,
                    detail: None,
                    duration_ms: 0,
                })
            }
            other => Err(ToolError::InvalidArgs(format!("未知工具：{other}"))),
        }
    }

    fn prompt_sections() -> Vec<PromptSection> {
        vec![]
    }

    fn settings() -> SettingsSchema {
        SettingsSchema { cards: vec![] }
    }

    fn shutdown() {}
}

/// 从 JSON 字符串里取一个字符串字段（见 §2.3 的限制）。
fn arg_str(raw: &str, key: &str) -> Result<String, ToolError> {
    let needle = format!("\"{key}\"");
    let i = raw
        .find(&needle)
        .ok_or_else(|| ToolError::InvalidArgs(format!("缺少 {key} 字段")))?;
    let rest = raw[i + needle.len()..].trim_start();
    let rest = rest
        .strip_prefix(':')
        .ok_or_else(|| ToolError::InvalidArgs(format!("{key} 字段缺少值")))?
        .trim_start();
    let rest = rest
        .strip_prefix('"')
        .ok_or_else(|| ToolError::InvalidArgs(format!("{key} 必须是字符串")))?;
    let mut out = String::new();
    let mut chars = rest.chars();
    while let Some(c) = chars.next() {
        match c {
            '"' => return Ok(out),
            '\\' => match chars.next() {
                Some('n') => out.push('\n'),
                Some('t') => out.push('\t'),
                Some('r') => out.push('\r'),
                Some(other) => out.push(other),
                None => break,
            },
            other => out.push(other),
        }
    }
    Err(ToolError::InvalidArgs(format!("{key} 字段未闭合")))
}

export!(Echo);
```

构建与安装：

```bash
# 1. 编译（产物约 19KB）
cargo build --target wasm32-wasip2 --release

# 2. 烧入清单（缺这一步，宿主扫描时判"缺 wpa.manifest"）
windpencilagent-tui pack target/wasm32-wasip2/release/mycomp.wasm \
  --id demo.echo --name "回显" --sandbox base \
  --out ../../components/demo.echo.wasm

# 3. 验收：组件装上了吗？工具面里出现了吗？
windpencilagent-tui components
windpencilagent-tui tools
```

期望输出（节选）：

```text
已装载 5 个组件，共 9 个工具
  - demo.echo：demo.echo
...
组件工具（5）：
  demo.echo（demo.echo）
```

> `base` world 不需要实现 `hooks`。`export!(Echo)` 宏会按 world 检查导出面，
> 多实现或少实现都会编译失败——这是故意的，world 就是权限契约。

### 2.3 参数解析：没有 serde

组件是 `no_std`，没有 serde。`req.args` 是一个 **JSON 字符串**，需要自己取字段。

仓库里四个内置组件共用同一份手写解析（`arg_str` / `arg_u32`），能处理：

- 扁平对象：`{"text":"...","id":3}`
- 字符串转义：`\"` `\\` `\n` `\t` `\r`
- 整数：裸数字（不接受 `"3"`）

**不支持**：嵌套对象、数组、`\uXXXX`、科学计数法、负数（`arg_u32` 只扫数字字符）。

因此对 schema 的硬性建议：

1. 参数**只用扁平标量**（string / integer / boolean）。需要列表就让模型传换行分隔的字符串，
   自己 `split('\n')`。
2. 布尔用 `arg_bool`（接受 `true` / `false`），不要用 `"yes"`。
3. 别把大对象塞进参数——那是"用 JSON 当 IPC"，解析器扛不住，也没有 schema 校验。

`arg_str` 的实现见上一节；`arg_u32` 从
[`components-src/todo/src/lib.rs`](../components-src/todo/src/lib.rs) 复制；
`arg_bool` 见[附录 B](#附录-b整数与布尔参数解析)。
若要更强的解析（嵌套结构），把依赖换成 `serde_json` + `alloc`（`default-features = false`），
代价是产物大约 +150KB。**先问自己：这个工具真的需要嵌套参数吗？**

### 2.4 有状态的工具：用 kv，不要用静态变量

`full` world 才有 `kv`。每个组件一个命名空间，落盘在
`data/components/<组件 id>.json`，组件之间互相看不见。

```rust
use windpencil::wpa::kv;

const KEY: &str = "counter";

fn load() -> u64 {
    kv::get(KEY).ok().flatten().and_then(|s| s.parse().ok()).unwrap_or(0)
}

fn save(n: u64) -> Result<(), ToolError> {
    kv::set(KEY, &n.to_string())
        .map_err(|_| ToolError::Runtime("写入失败".to_string()))
}
```

三条规矩：

1. **键名带业务前缀**（`todos` / `counter` / `settings.theme`）。同一个组件的所有键共享一个文件。
2. **不要用 wasm 静态变量存状态**。实例可能因 trap 被宿主重建（`acquire` 会换新实例），
   静态变量随之清零；kv 才是持久的。
3. **单值上限自己控**。kv 是整文件读写，把几 MB 塞进去会让每次调用都变慢。
   内置 `todo` 组件把上限压到 200 条 / 每条 200 字，就是为了这个。

`full` world 还预置了三个**只读键**（写在 `kv::get` 的返回值里，宿主预置覆盖落盘值）：

| 键 | 含义 |
|---|---|
| `app.root` | 程序（exe）所在目录 |
| `app.data` | 数据目录，默认 `<app.root>/data` |
| `app.today` | 装配时刻的日期 `YYYY-MM-DD`（东八区近似） |

组件没有系统时钟，要"今天"就读 `app.today`。不要写同名键——写了也会被预置值覆盖。

### 2.5 需要外部能力的工具

三项外部能力 + 一个回流通道，全部**默认拒绝**，必须在 `config.toml` 里显式开：

| 能力 | 接口 | 开在哪 | 额外约束 |
|---|---|---|---|
| 读/写文件 | `filesystem` | `[components].fs_roots` | 每次调用 canonicalize + 前缀校验，`..` 与符号链接逃逸一律拒 |
| 出站 HTTP | `http` | `[components].http_hosts` + `http_methods` | 只写主机名（`api.example.com` / `*.example.com`），不带协议与路径 |
| 起进程 | `process` | `[components].exec_programs` | 绝对路径或唯一匹配的裸名；cwd 必须在授权根内 |
| 回调核心工具 | `tools` | `[components].invoke_allow` | 只能调白名单里的工具，且不能调自己注册的工具（防自递归） |

配置示例：

```toml
[components]
fs_roots = ["data/myplugin"]        # 相对路径按 exe 同级解析
http_hosts = ["api.example.com"]
http_methods = ["GET", "POST"]
exec_programs = ["C:/Windows/System32/tar.exe"]
invoke_allow = ["read"]
```

读文件的最小写法（注意用 `app.data` 拼路径，而不是猜 cwd）：

```rust
use windpencil::wpa::{filesystem, kv};

fn root() -> Result<String, ToolError> {
    match kv::get("app.data") {
        Ok(Some(d)) => Ok(format!("{d}/myplugin")),
        _ => Err(ToolError::Runtime("宿主未预置 app.data".to_string())),
    }
}

fn read_note(name: &str) -> Result<String, ToolError> {
    let path = format!("{}/{name}", root()?);
    let bytes = filesystem::read(&path).map_err(|e| {
        ToolError::PermissionDenied(format!("读不到 {path}：{e:?}"))
    })?;
    Ok(String::from_utf8_lossy(&bytes).to_string())
}
```

失败时优先用 `permission-denied` 而不是 `runtime`：前者告诉模型"这条路走不通，别换参数重试"。

### 2.6 工具设计检查表

提交前逐条过一遍。这些不是"最佳实践"，是踩过的坑：

- [ ] 工具名全局唯一，带组件命名空间；
- [ ] `description` 写了"何时**不**该用"；
- [ ] `input-schema` 是 JSON 对象，`required` 与代码里的 `arg_*` 校验一致
      （schema 说必填、代码却没取，模型会以为传了就行）；
- [ ] 参数扁平，无嵌套；
- [ ] 缺参/参数类型错走 `invalid-args`，并点名是哪个键；
- [ ] 大输出自己截断（≤ 16k 字符）；
- [ ] 幂等或明确说明副作用（模型会重试）；
- [ ] 单次执行远低于 30s（宿主调用超时）；
- [ ] 不依赖静态变量保存状态；
- [ ] `risk` 与 `risk_for` 一致，写操作别报 `low`；
- [ ] `prompt_sections` 里没有副作用，且长度可控（它进每轮 system prompt）。

---

## 3. 页面型扩展（可选）

> 只有 `full` world 能导出 `ui`，且 `full` 要求 `abi >= wpa@1.4.0`。

### 3.1 声明规则与宿主校验

组件实现 `ui::Guest::views()` 返回若干 `view`。宿主**只拒绝、不修正**，
被拒的页/块/动作会在装配告警里留原因：

| 规则 | 违规后果 |
|---|---|
| 页 id 必须是 `<组件 id>.<页名>`，命名空间与 `describe().id` 一致 | 整页丢弃 |
| 页 id 不得占用宿主页（`chat` / `sessions` / `config.*` 等 9 页） | 整页丢弃 |
| 页 id 不得重复 | 后到者丢弃 |
| `order` 与宿主页基准位冲突 | 自动 +1 顺延 |
| 页级/行级/表单提交的动作名必须在宿主 `ACTIONS` 表内 | 该动作被丢弃，块降级为不可点 |
| 页数 | 协议约定 ≤ 8 页（导航容量），当前宿主未单独硬拦；实际建议 ≤ 2，多了侧栏会挤成一团 |

`views()` 的调用时机：装配期首屏、进页面、每次工具调用后。因此它必须
**纯读、幂等、快**（宿主在 UI 线程外同步调用，几十毫秒内）。在里面写 kv 会导致
"每次刷新都改一次数据"。

### 3.2 动作白名单

当前宿主登记了 **40 个**动作名（`crates/wpa-engine/src/pages.rs::ACTIONS`）：

```text
会话    session.new / session.open / session.delete / session.export
任务板  todo.add / todo.toggle / todo.remove
记忆    memory.append / memory.load
技能    skill.import / skill.toggle / skill.remove
领域    domain.activate / domain.create / domain.delete / domain.edit / domain.save
        domain.toggle-component / domain.toggle-skill
        domain.ext-add / domain.ext-remove / domain.kb-add / domain.kb-remove
空间    space.activate / space.create / space.edit / space.delete / space.save
        space.pick-dir / space.open-dir / space.init-dir
配置    config.save
模型    model.use / model.test / model.new / model.edit / model.save / model.delete
组件    components.rescan / components.open-dir / components.disable / components.reset-breaker
```

按钮上的中文名也来自这张表。组件只能**引用**，不能新增。

### 3.3 表单与草稿

`form` 块是唯一带输入的交互。语义：

1. 用户在输入框里改值 → 前端只记草稿（键 `<页 id>::<字段 key>`），**不落盘**；
2. 点提交 → 宿主按 `submit` 动作名路由，从草稿里取字段值，转成一次工具调用或内置命令；
3. 提交成功后草稿被取走（清空）。

所以 **`form` 的 `submit` 必须指向一个宿主认识的、会去读草稿的动作**。
`submit` 不在白名单里时，表单降级为只读——不画按钮，参数一个也不会外传。

### 3.4 动作名是宿主的按钮，不是你的

这是当前版本最重要的限制，必须说清楚：

`page_action` 的路由是**宿主里一段硬编码的 `match`**（`crates/wpa-desktop/src/engine_thread.rs`）。
`todo.add` 之所以能落到 `todo.write`，是因为宿主写了这条分支；`memory.append` 同理。

第三方组件声明 `myplugin.add` 会怎样？

- 装配期：不在 `ACTIONS` 表里 → **动作被丢弃**，表单变只读；
- 即使你把名字硬塞进 `ACTIONS`，前端点击后仍然进不了你的工具——没有那条路由。

**结论**：

| 你想要的 | 现在能不能做 |
|---|---|
| 只读展示页（统计、表格、看板） | ✅ 可以，声明 `actions: []` |
| 按钮执行**宿主已有**的动作（如"打开组件目录"） | ✅ 可以，但有意义的不多 |
| 表单提交到自己的工具 | ❌ 需要改宿主两处（见下） |
| 行内操作自己的实体 | ❌ 同上 |

要新增一个动作，需要同时改：

1. `crates/wpa-engine/src/pages.rs::ACTIONS` — 登记名字与中文标签；
2. `crates/wpa-desktop/src/engine_thread.rs::page_action` — 写路由（通常转成 `tool_call`）。

前端按钮文案会自动跟随 `ACTIONS`，不用改 `render.rs`。

这件事属于**宿主扩展**，不是插件自服务。所以：**工具型插件把交互留给模型**——
让模型调工具，比让用户点按钮更符合当前架构。页面只用来"看"。

> 设计取向：数据属主 = 页面属主。宿主不读组件的 kv，也不替组件维护存储格式；
> 反过来，组件也不能凭空获得一个会执行自己代码的按钮。

---

## 4. 钩子型组件

钩子组件不提供工具，它在流程的关键点上表态。必须用 `standard` 或 `full` world
（`base` 没有 `hooks` 出口）。

### 4.1 事件与裁决

十种事件：`agent-start` / `agent-end` / `turn-start` / `turn-end` / `before-llm` /
`after-llm` / `before-tool` / `after-tool` / `before-compact` / `context`。

七种裁决：

| 裁决 | 含义 | 载荷 |
|---|---|---|
| `pass` | 不表态 | — |
| `allow` | 显式放行，可压过后续 `ask` | — |
| `ask(reason)` | 我拿不准，交人工审批 | 原因 |
| `deny(reason)` | 阻止 | 原因 |
| `modify(json)` | 改写消息/工具参数/结果 | 按事件约定的 JSON |
| `steer(text)` | 中断当前流程，插入一条 steering 消息 | 正文 |
| `follow-up(text)` | 本轮结束后追加一条消息 | 正文 |

合并规则由宿主写死：

1. 任一 `deny` 立即终止分发；
2. `allow` 短路后续 `ask`，但不短路 `deny`；
3. 无 `allow` 且有 `ask` → 交人工审批；
4. `modify` 按 priority 链式，后者见前者结果，上限 4 次；
5. `steer` / `follow-up` 累加，去重后各上限 3 条；
6. **超时 / 熔断 / trap 视作 `pass` 并写审计**——钩子坏了不能卡死主循环。

### 4.2 载荷

`before-tool` 的 `payload` 是 `{"args": <工具参数对象>}`；
`after-tool` 是 `{"ok": bool, "summary": "<结果前 1000 字>"}`。
`ev.risk` 已由宿主按参数算好，不必自己重算。

`modify` 在 `before-tool` 上的语义是**浅合并**：返回的 JSON 对象按同名字段覆盖工具参数。
参数本身不是对象时，改写被忽略并记一条注记。

### 4.3 骨架

```rust
//! 钩子组件（standard world）：before-tool 拦截危险 bash 命令。

#![no_std]

extern crate alloc;

mod guest_rt;                     // 同 §2.1，原样复制

use alloc::string::{String, ToString};
use alloc::vec::Vec;

wit_bindgen::generate!({
    path: "../../wit",
    world: "standard-plugin",
});

use exports::windpencil::wpa::core::{
    Guest, PluginManifest, PromptSection, SettingsSchema, ToolError, ToolReply, ToolRequest,
    ToolSpec,
};
use exports::windpencil::wpa::hooks::{EventKind, Guest as HooksGuest, PluginEvent, Verdict};
use windpencil::wpa::types::RiskTier;

struct Hook;

// standard world 仍要实现 core：钩子组件通常 tools() 返回空表。
impl Guest for Hook {
    fn describe() -> PluginManifest {
        PluginManifest {
            id: "demo.guard".to_string(),
            name: "命令护栏".to_string(),
            version: "0.1.0".to_string(),
            abi: "wpa@1.4.0".to_string(),
            sandbox: "standard".to_string(),
            description: "拦截整盘删除类 bash 命令".to_string(),
            capabilities: Vec::new(),
            depends_on: Vec::new(),
            phases: Vec::new(),
            min_host_version: None,
            hook_priority: 10,      // 小者先跑
        }
    }

    fn tools() -> Vec<ToolSpec> { Vec::new() }
    fn risk_for(_tool: String, _args: String) -> RiskTier { RiskTier::None }
    fn call(_req: ToolRequest) -> Result<ToolReply, ToolError> {
        Err(ToolError::InvalidArgs("本组件不提供工具".to_string()))
    }
    fn prompt_sections() -> Vec<PromptSection> { Vec::new() }
    fn settings() -> SettingsSchema { SettingsSchema { cards: Vec::new() } }
    fn shutdown() {}
}

impl HooksGuest for Hook {
    fn on_event(ev: PluginEvent) -> Verdict {
        // standard world 的装载期校验要求组件**确实** import 了 session：
        // 完全不用 session 时，wasm 里没有这条 import，宿主会判
        // "清单声明 world=standard，但组件没有 import session" 并拒绝装载。
        if let Some(ctx) = windpencil::wpa::session::current() {
            let _ = ctx.turn();
        }
        // 只关心工具调用前
        if !matches!(ev.kind, EventKind::BeforeTool) {
            return Verdict::Pass;
        }
        let tool = ev.tool.as_deref().unwrap_or("");
        if tool != "bash" {
            return Verdict::Pass;
        }
        // payload 是 JSON 字符串；`no_std` 下用子串扫描，不引 serde
        if ev.payload.contains("rm -rf /") {
            return Verdict::Deny("拒绝执行：整盘删除不在授权范围内".to_string());
        }
        Verdict::Pass
    }
}

export!(Hook);
```

### 4.4 三条纪律

- **钩子必须快**：上限 2s，超时就当 `pass`。别在里面发 HTTP。
- **不要把 `deny` 当唯一防线**：钩子可以配置禁用，真正的硬闸是宿主内置的 denylist 与审批链。
  钩子是"业务规则"，不是"安全边界"。
- **`hook_priority` 小者先跑**（范围 -1000..=1000，默认 100）。要抢在别人前面就写负数，
  但别依赖具体数值——别人也会插队。

需要回合上下文时调 `session::current()`，不要在签名里要句柄：

```rust
if let Some(ctx) = windpencil::wpa::session::current() {
    let turn = ctx.turn();
    let scope = ctx.scope();
    let _ = (turn, scope);
}
```

`current()` 返回 `option<turn-context>`：不在回合内（如装配阶段）是 `none`，要处理这种情况。

---

## 5. exe 外部工具（`domain.toml`）

这是成本最低的一条路：不用写 Rust，把已有程序登记成工具。

### 5.1 声明

在 `domains/<领域>/domain.toml` 末尾加：

```toml
[[external]]
kind = "exe"
path = "C:/Tools/cleaner.exe"          # 绝对路径，或相对领域目录
name = "缓存清理"                       # 界面显示名
usage = "清理指定目录下的缓存文件。dir 传绝对路径，level 取 1/2/3。"
namespace = "ext"                      # 工具名 = ext + "." + 文件名主干
risk = "medium"                        # 空 = high（要审批）
args = ["--dir", "{{dir}}", "--level", "{{level}}"]
stdin = ""                             # 可选：传给程序 stdin 的模板

[external.params]
dir = "要清理的目录（绝对路径）"
level = "清理力度，1/2/3"
```

装载后工具名是 `ext.cleaner`（`namespace` + `.` + 文件名主干，非字母数字压成 `_`）。

### 5.2 字段

| 字段 | 必填 | 说明 |
|---|---|---|
| `kind` | ✅ | 只支持 `exe`（`command` / `program` 同义）。其它值视为"声明式"，会被跳过并告警 |
| `path` | ✅ | 程序路径。不存在 → 装载期就拒绝，不注册空壳 |
| `namespace` | | 默认 `ext`。与已有工具重名会被跳过并告警 |
| `name` | | 界面显示名，默认取文件名 |
| `usage` | | 一句话用途，进 `brief` 与 `description`；写清参数含义 |
| `risk` | | `none`/`low`/`medium`/`high`/`critical`；**空 = high**（外部程序 fail-closed） |
| `args` | | argv 模板，支持 `{{参数名}}` 占位 |
| `params` | | 占位符 → 说明。**决定工具 schema；全部视为必填** |
| `stdin` | | stdin 模板，空 = 不写 |

**没有可选参数**：`params` 里的每个键都会进 schema 的 `required`，模型必须全给。
需要"可省略"的语义时，用一个固定取值约定（例如 `level = "all"`），并在 `usage` 里写清
"想要默认行为就传 `all`"——不要留下"不传就是默认"的期望，那会被前置校验拦下。

### 5.3 运行时语义

- **每个参数是独立的 argv 元素**，不拼字符串、不经 shell。参数里的 `&`、`|`、`%VAR%`、
  引号都按普通字符传给程序——这是这套机制存在的首要理由。
- **工作目录 = 领域目录**。插件把配置放在自己旁边时能直接找到。
- **超时 120s**，超时即终止（`kill_on_drop`）。
- **stdout/stderr 各截断到 16k 字符**，返回体带 `exit=<code>`。
- **只读会话一律拒绝**：无法判定外部程序是否写盘，fail-closed。
- **Windows 上不分配控制台**（`CREATE_NO_WINDOW`），不会每次调用闪黑窗。
- 模板里引用了未在 `params` 声明的键 → 自动补成字符串参数并告警，不会静默变空串。

### 5.4 模型怎么调到它

外部工具**不直接出现在工具面**，而是挂在 `use` 的目录里：

```text
模型 → use("ext.cleaner", {"dir": "D:/x", "level": "3"})
     → 宿主按声明渲染 argv → 启动 cleaner.exe
```

所以 `usage` 的第一行会出现在 `use` 的目录清单里，要写得像"什么时候用我"。
模型不确定参数时可以先 `use("ext.cleaner")`（只给 target），拿到完整参数说明再调。

自检：

```bash
windpencilagent-tui tools
# 扩展工具（`use` 的目标，不经 bash）：
#   ext.cleaner · 清理指定目录下的缓存文件 · 风险 medium
```

### 5.5 什么时候别用 exe

| 情况 | 建议 |
|---|---|
| 每个用户都要装一遍才能用 | 写 wasm 组件，单文件分发 |
| 需要精确的参数级风险分级 | 写组件（`risk_for` 能看参数），exe 只能按声明整体定档 |
| 程序会弹窗、等输入 | 不适合：非交互调用，stdin 只有模板那一段 |
| 程序超过 2 分钟 | 会被杀。改成分批调用或写组件 |

---

## 6. 构建、打包、安装

### 6.1 编译

```bash
rustup target add wasm32-wasip2        # 只需一次
cd components-src/mycomp
cargo build --target wasm32-wasip2 --release
```

产物在 `target/wasm32-wasip2/release/<lib.name>.wasm`，约 15–40KB。

### 6.2 打包（烧清单）

裸组件**没有** `wpa.manifest` custom section，宿主扫描时会判"不是 wpa 组件"。
必须由打包步骤写入：

```bash
windpencilagent-tui pack <裸组件.wasm> \
  --id <命名空间.名称> \
  --name "<显示名>" \
  --version 0.1.0 \
  --sandbox base|standard|full \
  --out <输出路径>
```

| 参数 | 默认 | 说明 |
|---|---|---|
| `--id` | 按主干推断 | **必须含 `.`**；缺省时按文件名主干里第一个 `_` 拆成 `命名空间.名称`（`core_mycomp` → `core.mycomp`）。推断不出就报错，建议永远显式写 |
| `--name` | 同 id | 界面显示名 |
| `--version` | `0.1.0` | 组件版本 |
| `--sandbox` | `base` | 必须与代码里的 world 一致，否则实例化失败 |
| `--out` | `<stem>.packed.wasm` | 建议直接写进 `components/` |

清单里写入的内容：`id` / `name` / `version` / `abi`（自动取宿主 `ABI_VERSION`，
当前 `wpa@1.4.0`）/ `sandbox` / `hook-priority: 100`；
`description`、`capabilities`、`depends-on` 留空。

**发现与装载以清单为准**。`describe()` 是组件自报（供自检展示），不参与权限判定；
改名字/版本请重新 `pack`，不要指望改 `describe()` 生效。

**幂等闸**：目标文件已有清单时 `pack` 直接报错，不覆盖。
要改清单就重新编译裸组件（`cargo build` 会覆盖旧 wasm），再 pack 一次。

### 6.3 安装与停用

```bash
# 安装：复制即可
cp demo.echo.wasm <程序目录>/components/

# 停用：改名（扫描器只认 .wasm 后缀）
mv components/demo.echo.wasm components/demo.echo.wasm.disabled
```

没有"启用/停用表"，目录就是唯一事实——不存在"表说关了、文件还在"的对账问题。
GUI 的「插件与安全」页可以重新扫描、停用、复位熔断。

### 6.4 必须对齐的几件事

| 位置 | 值 | 不一致的后果 |
|---|---|---|
| 代码里的 `world` | `base-plugin` / `standard-plugin` / `full-plugin` | 与 `--sandbox` 不符 → 实例化失败（`missing export` / `unknown import`） |
| `pack --sandbox` | `base` / `standard` / `full` | 同上；`full` 还要求 abi ≥ 1.4 |
| `describe().sandbox` | 同上 | 只影响自检展示，不影响装载 |

还有一条**不由清单决定、由代码决定**的校验：宿主读 wasm 的实际 import 面。

- `base`：除 `types` 外不得有任何 import；
- `standard`：必须 import `session`（见 §1.1），且不得 import 六个能力接口；
- `full`：允许六个能力的任意子集，声明比实际宽会被**收窄**并记审计。

所以"清单写 standard、代码却只用了 hooks"会被拒绝——不是因为清单错，是因为
二进制里确实没有 `session`。

`full` 组件必须导 `ui`（宿主按 minor 拦：abi < 1.4 的 `full` 直接拒绝并提示重新 pack）。
如果暂时没有页面，`views()` 返回空表即可。

---

## 7. 权限与安全模型

### 7.1 三道闸，缺一不可

```text
world（静态） → 配置白名单（运行期） → 审批链（人）
   能不能链接        能不能调用            要不要点允许
```

1. **world 决定 import 面**。组件按 `full-plugin` 编译，就**可以** import 那六个接口；
   实际用了哪个，二进制里就有哪条 import。宿主 linker 只注册该 world 允许的接口，
   没声明的在实例化阶段就失败。
2. **配置白名单决定实际权限**。`fs_roots` / `http_hosts` / `exec_programs` / `invoke_allow`
   默认全空 = 全拒。开了主机白名单但没开方法，仍然只能 GET/HEAD。
3. **审批链决定这一次要不要放行**。顺序固定：
   `denylist 硬闸 → 钩子（按 priority）→ risk_for 参数级分级 → 人工审批 → 执行`。
   钩子永远在审批之前，**不能绕过审批**。

### 7.2 宿主守住的底线

| 底线 | 实现 |
|---|---|
| 不 link `wasi:sockets` | 组件无法自己开 TCP，出站只能走 `http` |
| 不 link `wasi:filesystem` | 文件只能走宿主 `filesystem`，每次 canonicalize + 前缀校验 |
| `WasiCtx` 环境变量清空 | 组件读不到 API key |
| 拒绝 `..` 与符号链接逃逸 | 路径规范化后再比前缀 |
| 系统目录写入一律拒绝 | 即使配了根，也过 denylist |
| 组件无系统时钟 | 只给 `app.today`（装配时刻的日期） |

### 7.3 限额

| 项 | 默认 | 超了会怎样 |
|---|---|---|
| 单次调用墙钟 | 30s | `Timeout`，本次失败 |
| 单次钩子 | 2s | 视作 `pass`，写审计 |
| 线性内存 | 128MiB | 分配失败 / trap |
| fuel（指令数） | 1 亿 | trap，防死循环 |
| 外部程序 | 120s | 进程被终止 |

trap 不会让宿主崩溃：实例被标记 poisoned，下次调用前重建；连续失败触发熔断，
熔断期间直接返回 `CircuitOpen`，GUI 里可「复位熔断」。

### 7.4 不要把组件 kv 当保险箱

`settings()` 里的 `secret` 字段只影响**显示**（输入框打码），值仍然以明文存在
`data/components/<id>.json`。真正的模型凭据放 `config.toml` 的 `[[llm.profiles]]`，
不要塞进组件。

---

## 8. 调试与验收

### 8.1 四条命令

| 命令 | 看什么 |
|---|---|
| `windpencilagent-tui components` | 装了几个组件、每个带了哪些工具、提示词注入、出站策略、装载告警 |
| `windpencilagent-tui tools` | 完整工具面：内置 4+use、组件工具、`use` 的扩展目标 |
| `windpencilagent-tui ui-views` | 全部页的声明（宿主 9 + 组件页），块与动作的摘要 |
| `windpencilagent-tui domain show` | 当前领域的说明书、组件引用、外部工具 |

`ui-views` 的实际输出（节选）：

```text
共 12 页：宿主 9 + 组件 3

  30  core.todo.tasks        任务板      组件 core.todo
        模型维护的任务清单，落盘在本组件的 kv。
        块：stats(3) form(1→新增) board(0)
```

- `stats(3)` = 一个 stats 块，3 个数值；
- `form(1→新增)` = 一个表单块，1 个字段，提交动作的中文标签是「新增」；
- `board(0)` = 看板，当前 0 张卡片。

页/块/动作被拒时**不会出现在这里**，原因写进装配告警（`Snapshot.warnings`，GUI 会展示）。
排查顺序：先看 `ui-views` 少了什么，再看告警说了什么。

### 8.2 只测一个组件

`components/` 里组件多了，告警会互相淹没。临时把其它 `.wasm` 改名加 `.disabled`，
只留目标组件，跑 `components` / `ui-views`，测完改回来。

### 8.3 端到端

`components` 只证明"装上了、工具面读出来了"，不证明 `call` 正确。要验调用：

```bash
# 配好模型后，用一句话触发工具（无头单轮）
windpencilagent-tui ask "调用 demo.echo，把 hello 回显给我"
```

或者直接在 GUI 对话里说一句会命中该工具的话。组件内的 `log::info(...)` 会进宿主日志；
不想加日志时，让工具把中间状态放进 `summary` 返回。

---

## 9. 常见故障对照

| 现象 | 原因 | 修法 |
|---|---|---|
| 扫描不到组件 / 提示缺少 `wpa.manifest` | 没跑 `pack`，装的是裸 `.wasm` | 重新 `pack`，放打包后的文件 |
| 装载失败：`missing export` / `unknown import` | `--sandbox` 与代码里的 `world` 不一致 | 两者对齐；`base` 不能导 `ui`/`hooks` |
| `清单声明 world=standard，但组件没有 import session` | 代码里完全没用到 `session`，wasm 里没这条 import | 在钩子里调一次 `session::current()`（见 §4.3） |
| `full 组件需要 abi >= wpa@1.4.0` | 旧包（1.1/1.2/1.3） | 重新编译 + `pack`（会写入新 abi） |
| 工具面里没有我的工具 | `tools()` 返回空；或与内置工具重名导致整个装配失败 | 看 `components` 的装载告警；工具名加命名空间 |
| `input-schema 不是合法 JSON` | 原始字符串里的引号/反斜杠写错 | 用 `r#"..."#`，先用任意 JSON 校验器过一遍 |
| 模型说传了参数，组件说缺少 | schema 的 `required` 键名与 `arg_str` 取的键不一致 | 两处一一对应；注意参数是扁平字符串里的键 |
| 组件调用超时 / 熔断 | 死循环、`panic`、或单次超过 30s | 缩短单次工作；把长任务拆成多次调用；GUI 复位熔断 |
| 读不到 `app.data` | 用了 `base` / `standard` world（没有 kv） | 换 `full`；或把路径改成参数由模型传入 |
| 写文件 `permission-denied` | `fs_roots` 没开 / 路径逃逸 / 相对路径解析错 | 开根；用 `app.data` 拼绝对路径；不要 `..` |
| HTTP 全拒 | `http_hosts` 为空，或写成了 `https://api.x.com` | 只写主机名；方法白名单另配 |
| 组件页不出现 | id 没带组件命名空间 / 占了宿主页 / world 不是 `full` | 改成 `<组件 id>.<页名>`；换 full |
| 按钮或表单提交没反应 | 动作名不在 `ACTIONS` 表内，被丢弃 | 见 [§3.4](#34-动作名是宿主的按钮不是你的)：这不是插件能自己解决的 |
| exe 工具没出现 | `kind` 不是 `exe` / 路径不存在 / 名字与已有工具冲突 | 看 `tools` 的"不可用"原因；换 `namespace` |
| exe 收到的参数是空的 | 模板里的键没在 `[external.params]` 声明 | 每个 `{{键}}` 都要有对应说明 |
| exe 每次调用闪黑窗 | 旧版本未设 `CREATE_NO_WINDOW` | 升级宿主 |

---

## 10. 版本兼容与发布

### 10.1 ABI 规则

- 宿主只接受 `wpa@1.x`；`wpa@2.0.0` 一律拒绝。
- `types.wit` 承诺**只加不改**：可以加字段、加变体，不得改名或删除。
- **加字段也要重新编译**：记录布局变了，旧 `.wasm` 的字段偏移与新宿主对不上，
  所以每次 minor 升级，旧组件必须重新 `pack`。宿主按 minor 提前拦并给出人话错误。
- `full` world 当前要求 abi ≥ `wpa@1.4.0`（`form` 带 `submit` 是 1.4 加的）。

### 10.2 发布检查清单

- [ ] `cargo build --target wasm32-wasip2 --release` 通过，无 warning；
- [ ] `pack` 的 `--sandbox` 与代码 world 一致；
- [ ] `components` 自检：组件在列、工具在列、无装载告警；
- [ ] `tools` 自检列出了全部工具，名字与内置/其它组件不重复（重名要启动一次才会报错，见 §1.3）；
- [ ] 至少一次真实调用（`ask` 或 GUI），参数与返回都符合预期；
- [ ] 有页面时 `ui-views` 能看到，块与动作符合预期；
- [ ] 产物只依赖 `wit/` 契约，没有偷偷引主仓 crate（组件必须能独立编译）。

---

## 附录 A：内置组件参考地图

写新组件时，先看最接近的那个：

| 组件 | world | 工具 | 页面 | 适合参考什么 |
|---|---|---|---|---|
| [`core.todo`](../components-src/todo/src/lib.rs) | full | `todo.write` / `todo.list` | 任务板（stats + form + board） | 状态机、行式存储、表单提交、行内动作 |
| [`core.memory`](../components-src/memory/src/lib.rs) | full | `memory.add` / `memory.list` | 记忆（stats + form + entries） | 按日期分文件、`app.today`、追加写 |
| [`core.skill`](../components-src/skill/src/lib.rs) | full | `skill.list` / `skill.load` | 技能（stats + table） | 扫描目录、只读文件、两条工具的分工 |
| [`core.knowledge`](../components-src/knowledge/src/lib.rs) | full | `kb.search` / `kb.list` | 无 | 只读检索、纯工具组件（没有页面） |

从 `core.knowledge` 起步最省事：它是唯一"只有工具、没有页面"的组件，
去掉业务逻辑就是一个干净的工具骨架。

## 附录 B：整数与布尔参数解析

与 `arg_str` 同源，直接复制：

```rust
/// 取一个整数字段。只接受裸数字，不接受字符串形式的数字。
fn arg_u32(raw: &str, key: &str) -> Result<u32, ToolError> {
    let needle = format!("\"{key}\"");
    let i = raw
        .find(&needle)
        .ok_or_else(|| ToolError::InvalidArgs(format!("缺少 {key} 字段")))?;
    let rest = raw[i + needle.len()..].trim_start();
    let rest = rest
        .strip_prefix(':')
        .ok_or_else(|| ToolError::InvalidArgs(format!("{key} 字段缺少值")))?
        .trim_start();
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    digits
        .parse::<u32>()
        .map_err(|_| ToolError::InvalidArgs(format!("{key} 必须是正整数")))
}

/// 取一个布尔字段。只认 true / false。
fn arg_bool(raw: &str, key: &str) -> Result<bool, ToolError> {
    let needle = format!("\"{key}\"");
    let i = raw
        .find(&needle)
        .ok_or_else(|| ToolError::InvalidArgs(format!("缺少 {key} 字段")))?;
    let rest = raw[i + needle.len()..].trim_start();
    let rest = rest
        .strip_prefix(':')
        .ok_or_else(|| ToolError::InvalidArgs(format!("{key} 字段缺少值")))?
        .trim_start();
    if rest.starts_with("true") {
        Ok(true)
    } else if rest.starts_with("false") {
        Ok(false)
    } else {
        Err(ToolError::InvalidArgs(format!("{key} 必须是 true / false")))
    }
}
```

局限（再强调一次）：只扫**第一个**同名键、不支持嵌套、不支持 `\uXXXX`。
参数结构一旦超出这个范围，就应该重新设计工具接口，而不是加解析器。

---

## 附录 C：一页速查

```text
新的工具组件
  1. cp -r components-src/knowledge components-src/mycomp
  2. 改 Cargo.toml 的 [lib].name；改 lib.rs 的 describe/tools/call
  3. cargo build --target wasm32-wasip2 --release
  4. windpencilagent-tui pack ... --sandbox full --out ../../components/core.mycomp.wasm
  5. windpencilagent-tui components && windpencilagent-tui tools
  6. windpencilagent-tui ask "用一下 mycomp 的工具"

新的 exe 工具
  1. 在 domains/<领域>/domain.toml 加 [[external]]（kind="exe"）
  2. [external.params] 给每个 {{占位符}} 写说明
  3. windpencilagent-tui tools   # 看它是否出现在 use 的目标里
  4. 模型通过 use("ext.xxx", {...}) 调用

必须记住的三条
  · 工具名全局唯一，否则整个装配失败
  · 动作名属于宿主，组件只能引用（想加按钮 = 改宿主）
  · 权限是两道闸：world 能不能链接，配置让不让调用
```
