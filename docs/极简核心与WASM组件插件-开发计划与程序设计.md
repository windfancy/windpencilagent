# windpencilagent 极简核心与 WASM 组件插件 — 开发计划与程序设计

> 版本：v0.14（Phase 2 第七项：P4 第二步之一——会话外壳五件套 + 迁移对照表）· 日期：2026-11-30
> 状态：**P4 第二步已拆解**——旧会话 26 项能力逐条判定去向（8 项已具备 / 6 项内核必须补 /
> 3 项部分 / 5 项转组件 / 4 项砍或延后），见 `docs/会话链路迁移对照-P4第二步.md`；
> 其中"会话外壳"五件套（提示词注入、占用估算、会话快照、流式增量、推理展示）已在内核落地，
> 204 项测试通过。`engine_thread` **未动**——先补齐剩余三件（审批桥/工具面过滤/工作区解析器）。
> 下一步：P4-2a 剩余三项，之后才是切 UI 会话链路。
> 目标：把基座收敛为「pi 式极简内核」，全部专业能力以 WASM 组件插件外挂。

### 已确认的四项决策（2026-11-30）

| # | 决策点 | 确认结果 |
|---|---|---|
| 1 | WASM 运行时 | **Wasmtime + Component Model**（体积换能力；release 设体积预算，超标裁剪 feature） |
| 2 | 迁移范围 | **确认全部 22 项**；#21 会话树 / #22 跨 Provider handoff 归 P5，不阻塞主线 |
| 3 | 旧 C ABI DLL 插件 | **立即删除，强制改写**（不设双轨窗口——用户明确选择，接受旧插件断供） |
| 4 | 开工前动作 | **先提交当前 25 个已改源码文件（并推送 GitHub），再启动 Phase 0** |

---

## 0. 结论先行

| 问题 | 结论 |
|---|---|
| 核心能不能再简化 | 能，且必须。当前 20 个 crate / 约 52,151 行源码，核心 `chat.rs` 单文件 3,770 行 / `ChatSession` 35 个字段；pi 的内核约 2,000 行、只内置 4 个工具。 |
| 怎么简 | 核心只保留 **Agent（ReAct 循环）+ Tools（工具抽象）+ Extensions（事件总线 + 能力注册）** 三件事；记忆/规划/技能/任务/知识/网络/文本/shell/工作区/领域全部外移为插件。 |
| 插件用什么形态 | **WASM Component Model + Wasmtime 嵌入式运行时 + WIT 强类型契约**。不是继续做 C ABI/DLL。宿主侧**不引入 `wasmtime-wasi`**，组件以 `no_std` 编译成零 import 组件（决策 D5，见 §10.2）。 |
| 为什么换 | ① 沙箱取代 `pnc-probe.exe` 外部进程（符合"不依赖其他程序实现功能"铁律）；② 跨语言、进程内、无 `DllMain` 风险；③ 能力按 capability 授予， fail-closed；④ 单个 `.wasm` 文件即插件，零编译、零版本漂移。 |
| 旧插件怎么办 | **立即删除 C ABI 插件体系，强制改写为 WASM 组件**（用户决策）：删 `plugin-host` / `plugin-abi` / `pnc-probe.exe`，无双轨窗口，旧 DLL 插件直接失效，须按 SDK 改写。 |
| 可度量目标 | 核心 crate 20 → 7；核心源码 ~49.7k → ~9k 行；`ChatSession` 字段 35 → 12；主循环 3,770 → ~1,000 行；内置工具 20+ → 4；外部进程依赖 1 → 0。 |

---

## 1. 现状诊断（实测数据）

### 1.1 规模分布（`wc -l crates/*/src/*.rs`）

| 层 | crate | 行数 | 判定 |
|---|---|---:|---|
| 装配 | `wpa-engine` | 13,567 | 胖装配层：配置 56K + 领域 103K + 注册表 90K + plugin_rt 59K + config_schema 63K |
| 核心 | `agent-core` | 4,657 | `chat.rs` 3,770 行，35 字段，塞入记忆/反思/spill/计划/任务/目标/技能/会话 |
| UI | `wpa-desktop` | 4,382 | Slint 桌面壳 |
| 插件 | `plugin-host` | 3,846 | 扫描/收编/探测/搬迁/熔断/缓存/技能包 |
| LLM | `base-llm` | 2,522 | 三协议驱动，保留 |
| 业务 | `tree-core` | 2,303 | 阶段/约束/声明式执行，可外移 |
| 工具 | `toolkit-core` | 4,435 | Tool trait + 沙箱，保留精简版 |
| 存储 | `base-store` | 2,050 | 经验/任务/会话/目标/spill/审计，全部可外移 |
| 契约 | `wpa-api` | 1,913 | 保留（精简） |
| 能力 | `wpa-kit`/`net-core`/`workspace-core`/`data-core`/`wpa-cli`/`browser-core`/`shell-core`/`text-core`/`knowledge-core`/`kern-core` | 12,283 | 除契约内核外全部可外移 |
| ABI | `plugin-abi` | 193 | C ABI 会被 WIT 替代 |

合计 52,151 行（`for d in crates/*/; do … done` 逐 crate 累加，2026-11-30 实测；`wc -l` 管道汇总会因 xargs 分批失真，不要用）。

### 1.2 六个具体问题（都有代码证据）

1. **主循环承担了太多职责**。`ChatSession`（`agent-core/src/chat.rs:258-323`）35 个字段里，`experience`、`plan`、`tasks`、`goals`、`spill`、`sessions`、`skills`、`workspace_resolver` 共 8 组全部是 `Option<T>` builder 注入——这已经是"准插件"形态，只是没有插件边界。`llm_turn`（`:1104`）之外还有 `maybe_summarize_experiences`（`:896`）、`maybe_compress_history`（`:1008`）、`reflect_note`（`:1719`）等散落逻辑。
2. **工具面收敛链过长**。`build_session`（`wpa-engine/src/base.rs:717-1280`）一条函数里做了：空间白名单 → 基础组强制保留 → 智能体工具强制保留 → 领域组收敛 → 阶段收敛 → 模型能力 → 高风险剔除 → 技能依赖闸 → 上下文预算裁剪。九道口径互相覆盖，改一处容易漏一处。
3. **插件加载链过长**。DLL 生命周期：bootstrap 收编 → pnc-probe 子进程探测 → scan → 注册表对账 → 双闸门 → dlopen → ABI 校验 → 能力表 → init → 熔断 → spawn_blocking → 超时放弃 → Drop shutdown。仅 `plugin-host` 就 3,783 行。
4. **外部进程依赖违反项目铁律**。`pnc-probe.exe` 是为隔离 `DllMain` 必须存在的外部程序；用户已明确"不允许依赖其他程序/进程实现功能"。WASM 组件没有 `DllMain`，可在宿主进程内安全实例化，能彻底去掉这个依赖。
5. **内置工具太多**。`register_base_tools`（`base.rs:131-216`）注册 20+ 个工具（file/os/sandbox/shell×3/ws×8/net×N/text×N/kb×N），模型每次都要背它们的 schema。pi 只给 4 个。
6. **契约与实现混杂**。`wpa-api` 是好设计（基座不认识业务词汇），但 `GroupPlugin`/`KnowledgeProvider`/`Planner`/`SkillPack` 四套群组概念 + `caps` 受控词表 + 隔离区提升，对"极简内核"而言仍偏重。

### 1.3 可以直接复用的资产（不要推倒重来）

- `wpa-api` 的 `ApiTool` / `ToolRequest` / `ToolReply` / `RiskTier` / `GroupRegistry`：契约骨架正确。
- `base-llm` 三协议驱动 + `FallbackProvider`：稳定，保留。
- `toolkit-core::Tool` + `ToolkitExecutor`：执行契约正确，保留精简版。
- `kern-core::ScopeGuard` / `RiskLevel`：授权红线，保留（WASM 宿主复用同一套）。
- `plugin-host` 的熔断状态机（`load.rs:33-137`）：算法可移植到 WASM 宿主。
- `wpa-kit` 纯工具库：随插件 SDK 走。

---

## 2. pi 的范式提炼（哪些抄，哪些不抄）

### 2.1 三个抽象

```
Agent  ── 只做 LLM 对话推理循环
Tools  ── Agent 能调用的工具
Extensions ── 一等公民的能力注入层：事件订阅 + 能力注册
```

### 2.2 两种扩展能力（这是与"普通插件"的根本区别）

| 形态 | 含义 | windpencilagent 现有对应 | 迁移到 WASM 后的样子 |
|---|---|---|---|
| **监听并介入** | 在 Agent 生命周期的检查点插入逻辑，可改写消息、拦截工具、改写结果、更新状态 | `ToolHook::on_tool_call` + `HookVerdict`、`tool_filter`、`ApprovalCallback` | 组件导出 `on-event(ev, ctx) -> verdict`（pass/deny/modify/steer/follow-up），事件总线统一分发 |
| **注册新能力** | 扩展向核心注入工具/命令/快捷键/Provider/UI | `GroupPlugin::register(&mut GroupRegistry)` | 组件导出 `tools()`，宿主注册为 `ApiTool`；命令/Provider/UI 同理 |

### 2.3 事件检查点（对齐 pi 的事件流）

```
input → before_agent_start → agent_start → turn_start
      → context（改写发给 LLM 的消息）
      → before_llm / after_llm
      → before_tool（可 block/modify）→ after_tool（可改写结果）
      → turn_end → agent_end
```

现有 `ChatEvent` 11 变体（`chat.rs:134`）主要面向 UI 上屏，不是可介入的检查点。需要新增一套 `HookEvent`（11 类），两者分开：**事件给 UI 看，钩子给插件改**。

### 2.4 刻意不做（pi 的减法，我们照抄）

- 不内置子代理 → `subagent.spawn` 变插件。
- 不内置 Plan Mode → `plan.*` 变插件。
- 不内置权限弹窗 → 审批策略变插件（保留 `ApprovalCallback` 作为宿主原语）。
- 不内置 MCP → 需要时写组件。
- 不内置记忆检索层 → `memory/experience/session` 变插件。
- 内置工具只留四个：`read` / `write` / `edit` / `bash`。

### 2.5 状态存在会话历史里（pi 的关键 trick）

pi 的 todo 扩展把状态存在对话历史中，因此会话分叉时状态自动跟随，插件作者不用处理状态迁移。我们已有 `SessionStore` 逐轮落盘，可让插件把小状态写进工具回复的 `details`，宿主随轮次持久化——**这样插件几乎不需要自己管存储**，是简化的关键杠杆。

---

## 3. 目标架构

### 3.1 三层拓扑

```
┌─────────────────────────────────────────────────────────┐
│ 应用壳  wpa-cli / wpa-desktop（薄，只驱动内核）          │
└──────────────────────┬──────────────────────────────────┘
                       │
┌──────────────────────▼──────────────────────────────────┐
│ 极简核心  wpa-core                                       │
│  Agent(ReAct) + Tools(trait) + Extensions(事件总线)      │
│  内置工具：read / write / edit / bash                    │
│  LLM 网关 base-llm · 契约 wpa-api · 授权 kern-core        │
└──────────────────────┬──────────────────────────────────┘
                       │  Extension trait（唯一扩展边界）
┌──────────────────────▼──────────────────────────────────┐
│ WASM 组件宿主  wasm-host                                 │
│  Wasmtime Engine/Store/Linker · WIT 生成绑定              │
│  能力授予 · fuel/epoch/内存限额 · 熔断 · 实例缓存          │
└──────────────────────┬──────────────────────────────────┘
                       │  *.wasm（单文件插件）
┌──────────────────────▼──────────────────────────────────┐
│ 组件生态                                                 │
│  todo / plan / skill / memory / kb / shell / net / text  │
│  / workspace / subagent / domain / guard / theme ...     │
└─────────────────────────────────────────────────────────┘
```

### 3.2 核心 crate 目标清单（20 → 7）

| 新 crate | 来源 | 职责 | 目标行数 |
|---|---|---|---:|
| `wpa-api` | 现 `wpa-api` 精简 | 唯一契约：Tool/ApiTool/ToolRequest/ToolReply/RiskTier/Event | ~800 |
| `wpa-core` | 现 `agent-core` 重写 | Agent 循环 + 事件总线 + 扩展注册 + 4 内置工具 | ~1,200 |
| `wasm-host` | 新建 | WASM 组件加载/权限/限额/熔断/调用 | ~1,500 |
| `base-llm` | 保留 | 三协议 LLM 网关 | ~2,500 |
| `kern-core` | 保留精简 | ScopeGuard / RiskLevel / 模型 | ~400 |
| `wpa-cli` | 保留精简 | CLI 薄壳 | ~600 |
| `wpa-desktop` | 保留精简 | Slint 薄壳 | ~1,500 |

外移/删除：`wpa-engine`（装配层拆散进 core 与各插件）、`plugin-host` + `plugin-abi`（**立即删除，无双轨**）、`pnc-probe.exe`（立即删除）、`agent-core` 旧实现、`base-store`、`tree-core`、`toolkit-core`（仅保留精简 Tool 部分）、`wpa-kit`、`net-core`、`workspace-core`、`data-core`、`browser-core`、`shell-core`、`text-core`、`knowledge-core`。

### 3.3 `ChatSession` 字段收敛（35 → 12）

**保留**：`provider`、`executor`、`schemas`、`cfg`、`history`、`turn_no`、`hooks`（事件总线）、`approval`、`cancel`、`on_event`（UI 事件）、`extension_registry`、`context_budget`。

**外移为插件**：`experience`、`plan_text`/`plan`、`skills`、`tasks`、`goals`、`spill`、`sessions`/`persist_*`、`workspace_root`/`workspace_resolver`、`consecutive_failures`/`turn_failed`（Critic）、`repeat_*`/`last_probe`（重复守卫）、`rolling_summary`/`recent_turns`/`archived`（压缩策略）、`session_allowlist`（可用组白名单插件）、`tool_filter`（阶段插件）、`guard`（约束插件）。

外移方式：这些功能不再占据 `ChatSession` 字段，而是各自注册为 Extension，通过 `on-event` 在检查点读写会话上下文（`EventCtx` 暴露可控的 `messages` / `context_notes` / `kv`）。

### 3.4 依赖方向铁律（CI 检查）

1. `wpa-api` 不得依赖任何实现 crate（现状已遵守，保留）。
2. `wpa-core` 只依赖 `wpa-api` / `base-llm` / `kern-core` / `wasm-host`。
3. `wasm-host` 只依赖 `wpa-api` + `wasmtime` + WIT 生成代码，**不认识任何业务词汇**。
4. 所有组件 crate 独立 workspace，**只能看见 `wpa-api` + 组件 SDK**（对应现在的双 workspace 设计）。
5. 插件目录数据（注册表/缓存/组件校验和）放程序同级 `data/`（遵守用户规则 2）。

---

## 4. WASM 组件插件程序设计

### 4.1 运行时选型（决策依据）

| 运行时 | WASI P2 / Component Model | 冷启动 | 内存 | 结论 |
|---|---|---|---:|---|
| **Wasmtime** | 完整支持，P1/P2/P3 并存，Bytecode Alliance 旗舰 | ~1-5ms | ~15MB | **选用**：组件模型唯一成熟落地，Rust API 完整（Engine/Store/Linker/Instance），支持 fuel + epoch + 内存限 |
| wasmi | 不支持组件模型，纯解释型、确定性 | ~1ms | ~5MB | 备选（区块链式确定性场景），本项目不选 |
| Wasmer | 无真正 P2（仅 WASIX） | ~0.5ms | ~0.8MB | 不选 |
| WasmEdge | 组件模型进行中，无 wasip2 API | ~0.3ms | ~0.5MB | 不选 |

版本策略：Phase 0 实测锁定一个 Wasmtime 版本写入 `Cargo.lock`，不追新；Rust 1.92 满足要求。

### 4.2 WIT 契约设计（v2 — 以开放性与适配效率为目标）

> ⚠️ **本节 4.2.1–4.2.5 已被 §10.1 的 v3 增量修订覆盖**（manifest 丢字段、缺 `ask` 裁决、缺参数级风险、缺 `tools.invoke`、缺 settings 等 12 项）。保留原文是为了对比"为什么改"，**实现以 §10.1 为准**。

#### 4.2.0 四个设计原则（为什么 v1 被推翻）

v1 把 `host-api` 做成一张大 interface、参数全用 JSON string——本质是"JSON 版 C ABI"：保留弱类型/运行时检查/字符串拼装，却没用上 Component Model 的真正能力。v2 按四原则重写：

| 原则 | 做法 | 带来的开放性 |
|---|---|---|
| **能力分层** | `include` 组合 base / standard / full 三层 world，import 由 world 静态决定 | 越权在编译期不可表达；插件权限面一眼可读；简单插件零依赖 |
| **resource 有状态对象** | `turn-context` / `http-session` 用 `resource`，不用 JSON blob + 字符串 id | 状态托管宿主，插件近乎无状态；会话分叉状态自动跟随（pi trick） |
| **强类型裁决** | `verdict` 用 `variant`，含 `modify`/`steer`/`follow-up` | 扩展能改变流程本身，不只是看一眼 |
| **稳定层/易变层分离** | `wpa@1.x` 冻结语义；`wpa-ext@0.x` 允许破坏性变更 | 加新能力不必升 ABI 版本；好想法成熟后晋升 |

#### 4.2.1 稳定层 `wit/wpa@1.0.0/types.wit`

```wit
package windpencil:wpa@1.0.0;

interface types {
  enum risk-tier { low, medium, high, critical }

  record tool-spec {
    name: string,
    description: string,
    input-schema: string,     // JSON Schema 保留为字符串：WIT 无法表达动态 schema
    risk: risk-tier,
    concurrency-safe: bool,
  }

  record tool-request {
    tool: string,
    args: string,              // JSON：业务载荷故意保持透明，宿主不解析
  }

  record tool-reply {
    ok: bool,
    summary: string,
    detail: option<string>,    // 超限由宿主自动 spill
    duration-ms: u64,
  }

  variant tool-error {        // 结构化错误，替代裸 string
    invalid-args(string),
    permission-denied(string),
    runtime(string),
    timeout,
  }

  record plugin-manifest {
    id: string,
    version: string,
    description: string,
    // 权限不在这里声明——由 world 的 import 集合表达，编译期可见
  }
}
```

#### 4.2.2 核心工具接口 `core.wit`

```wit
interface core {
  use types.{tool-spec, tool-request, tool-reply, tool-error, plugin-manifest};

  describe: func() -> plugin-manifest;                  // 纯静态，无副作用
  tools: func() -> list<tool-spec>;
  call: func(req: tool-request) -> result<tool-reply, tool-error>;
  shutdown: func() -> result<_, tool-error>;
}
```

#### 4.2.3 有状态上下文 `session.wit`（关键创新）

```wit
interface session {
  /// 宿主持有的回合上下文句柄。插件只拿 borrow，不复制状态。
  /// 会话分叉 / 压缩 / 持久化全部由宿主负责，插件无需感知。
  resource turn-context {
    get: func(key: string) -> option<string>;
    set: func(key: string, value: string);
    note: func(text: string);              // 注入上下文注记
  }

  /// 有状态 HTTP 会话（cookie 池在宿主侧）
  resource http-session {
    open: static func(name: string) -> http-session;
    request: func(req: http-request) -> result<http-response, tool-error>;
    close: func();
  }

  record http-request { method: string, url: string, headers: list<tuple<string,string>>, body: option<string> }
  record http-response { status: u16, headers: list<tuple<string,string>>, body: string }
}
```

#### 4.2.4 事件钩子 `hooks.wit`（pi 式介入）

```wit
interface hooks {
  enum event-kind {
    agent-start, agent-end,
    turn-start, turn-end,
    before-llm, after-llm,
    before-tool, after-tool,
    before-compact, context,
  }
  record plugin-event { kind: event-kind, turn: u64, payload: string }

  /// 五种裁决：不只是看，而是能改流程
  variant verdict {
    pass,                        // 放行
    deny(reason: string),        // 阻止
    modify(payload: string),     // 改写消息/参数/结果
    steer(message: string),      // 中断当前流程，插入 steering 消息
    follow-up(message: string),  // Agent 结束后追加消息
  }

  on-event: func(ev: plugin-event, ctx: borrow<session.turn-context>) -> verdict;
}
```

#### 4.2.5 world 分层（`worlds.wit`）

```wit
/// 层 1：纯计算插件，零 import，无权限面
world base-plugin {
  export core;
}

/// 层 2：介入型插件，状态托管宿主
world standard-plugin {
  include base-plugin;
  import session;
  export hooks;
}

/// 层 3：全能力插件，外部能力必须显式声明 import
world full-plugin {
  include standard-plugin;
  import log;
  import kv;
  import http;
  import filesystem;
}
```

**能力授予机制（与 v1 相反）**：宿主只为每个组件的**实际 import 集合**注册能力，未声明的能力在组件里没有入口——越权在编译期不可表达。这比 v1 的"全链接 + 运行时查表"更彻底，且权限面从 `components.toml` 移到了 WIT world，一眼可读、可静态审计。

#### 4.2.6 易变层 `wit/wpa-ext@0.x`（实验接口）

```wit
package windpencil:wpa-ext@0.1.0;

/// 新模型 Provider（插件可接入任意后端）
interface provider { /* register-model, stream-complete ... */ }
/// 斜杠命令
interface command  { /* commands, execute ... */ }
/// UI 扩展：消息渲染器 / 设置页 / 主题
interface ui       { /* message-renderer, settings-schema ... */ }
/// 知识检索源
interface knowledge { /* search, constraints, learn ... */ }
/// 编排策略
interface planner  { /* plan, phases, suggest-tools ... */ }
```

稳定层与易变层各自独立 package 版本，宿主 linker 按 world 的 package 版本分别注册；实验接口成熟后晋升到 `wpa@1.x`，插件只需改 import 路径。

#### 4.2.7 业务插件适配效率的三条杠杆

1. **SDK 宏自动化**：`#[wpa::plugin]` 自动生成 `describe`/`tools`/`shutdown` 导出与 manifest custom section；业务只写 `call` 和关心的钩子（未实现的钩子默认 `pass`）。一个业务插件通常 50–200 行。
2. **发现阶段零实例化**：manifest 写进 wasm custom section，`wasmparser` 静态读取——这是去掉 `pnc-probe.exe` 的前提，也避免运行插件初始化代码。
3. **状态托管**：`borrow<turn-context>` 让插件近乎无状态，会话分叉/压缩/持久化由宿主统一处理，业务不用写存储代码。

**性能注记**：WIT 的 Canonical ABI 对 string/list 有拷贝开销。热路径（高频工具调用）用强类型 `record` 而非嵌套 JSON；大 payload 走 `resource` 句柄而非反复传字符串。

**大结果处理**：插件 `detail` 超过阈值（沿用 24,000 字符）时宿主自动落盘为 locator 并替换 `summary`，插件无感知。

### 4.3 宿主侧 crate 设计（`wasm-host`）

```rust
// 公开 API（提案）
pub struct ComponentHost {
    engine: wasmtime::Engine,
    instances: RwLock<BTreeMap<String, Arc<LoadedComponent>>>,
    registry: Arc<dyn ToolSink>,        // 注册工具到内核的窄接口
    permissions: Arc<PermissionPolicy>, // 组件 id -> 允许的能力集
    breaker: Breaker,                   // 移植 plugin-host 的状态机
}

pub struct LoadedComponent {
    store: Mutex<wasmtime::Store<ComponentState>>,
    bindings: WpaComponent,             // wit-bindgen 生成
    manifest: PluginManifest,
    last_used: AtomicU64,
}

impl ComponentHost {
    pub fn new(cfg: HostConfig) -> anyhow::Result<Self>;
    pub fn discover(&self, dir: &Path) -> Vec<Discovered>; // 只读 custom section，不实例化
    pub fn install(&self, id: &str) -> anyhow::Result<()>; // 写 data/components.toml
    pub fn activate(&self, id: &str) -> anyhow::Result<()>;
    pub async fn call(&self, req: ToolRequest) -> ToolReply; // spawn_blocking + epoch 超时
    pub fn emit(&self, ev: PluginEvent) -> Verdict;          // 顺序分发；pass 继续，首个非 pass 按裁决处理
    pub fn unload(&self, id: &str);
}
```

关键实现点：

1. **发现阶段纯静态**：用 `wasm-tools`/`wasmparser` 读 custom section `wpa.manifest`（构建时由 SDK 写入），**不实例化组件**——这是去掉 `pnc-probe.exe` 的前提。
2. **能力授予**：按组件 world 的 import 集合静态决定——linker 只为实际 import 注册能力，未声明的能力没有入口（编译期 fail-closed）。`data/components.toml` 只记录用户侧的启用/卸载，不再承担权限表职责。运行时在 `ComponentState` 里仍保留一层 capability 检查作纵深防御，越权返回 `Err("permission denied")` 并写审计。
3. **资源限额**：`Config::consume_fuel(true)` + `Store::set_fuel`（默认 100M）；`Store::limiter` 限制线性内存（默认 128MB）；`Store::set_epoch_deadline(n)` + 后台周期 `increment_epoch` 实现超时取消（不用强杀线程）。
4. **调用并发**：组件调用整体放 `tokio::task::spawn_blocking`（与现有 `PluginTool` 一致）；同一组件的 `Store` 用 Mutex 串行，不同组件可并行。
5. **熔断**：移植 `Breaker`（阈值 3，60s→600s 退避）；`ok:false` 计失败；冷却到期自动半开探测。
6. **热重载**：`/reload` 触发 `discover` → 对比 checksum → 卸载旧实例 → 重新注册工具；对应 pi 的扩展热重载。

### 4.4 插件 SDK（`wpa-sdk`）

- `wit-bindgen` 从 `wit/wpa@1.0.0` 与 `wit/wpa-ext@0.x` 生成 Rust 绑定，组件作者只写 `impl Plugin for MyPlugin`。
- `#[wpa::plugin]` 宏自动注入 `describe/tools/call/shutdown` 导出与 manifest custom section；钩子未实现时默认返回 `verdict::pass`。
- 提供组件模板仓库：`todo` / `guard` / `provider` / `theme` 四个最小样例（对应 pi 的 70+ 示例思路）。
- 编译目标 `wasm32-wasip2`，但组件**必须 `#![no_std]`**（决策 D5）：产物零 `wasi:*` import，宿主空 linker 即可实例化。产出单个 `.wasm`（示例 `hello.echo` 仅 19KB）；发布为 zip（组件 + `component.toml` + README），宿主导入时校验 checksum。

### 4.5 插件目录与清单（显性化配置，遵守用户 UI 铁律）

```
data/
  components.toml          # 已安装组件账本：id / 路径 / 权限 / 启用 / checksum
  registry.toml            # 工具→组件归属（沿用现有账本语义）
plugins/components/
  todo/
    component.wasm
    component.toml         # 由 SDK 从 manifest 生成，人工只读
```

UI「能力 → 组件」页：扫描/安装/启用/权限勾选/卸载全部点选完成，权限项用卡片开关展示（能选择不手书、配置显性化）。**不要求用户手写任何 id 或路径**。

### 4.6 旧 C ABI 插件：立即删除，强制改写

用户决策：**不设双轨迁移窗口**。旧 DLL 插件体系在 Phase 1 一次性移除，不留兼容层。

| 动作 | 内容 |
|---|---|
| 删除 | `crates/plugin-host`、`crates/plugin-abi`、`pnc-probe.exe`、`plugins/` 下全部 dll、`sdk/` 旧 SDK zip |
| 改写 | 现有 `file` 组三个 dll 插件 → 用新 SDK 改写为 `file-*.wasm` 组件（这是组件 SDK 的首个真实用例） |
| 数据迁移 | `data/registry.toml` 保留工具名与组归属，条目来源改指向 `.wasm`；`PnC.toml` 字段映射到 `component.toml` |
| 断供提示 | CLI/桌面启动时若发现遗留 `.dll`，给出明确提示："C ABI 插件已移除，请用 SDK 改写为 .wasm"，不静默忽略 |
| 不做 | 不做 `wpa-bridge.wasm` C ABI 代理层（用户选择彻底切换，避免双份复杂度） |

**风险接受**：旧插件用户在切换后立即失效——这是用户明确选择，需在 README 与 Release Notes 顶部醒目说明。

---

## 5. 完整功能迁移清单（编码前逐项确认，不得静默缩减）

| # | 现有功能 | 目标形态 | 阶段 | 备注 |
|---|---|---|---|---|
| 1 | ReAct 主循环 `llm_turn` | 留核心，重写精简 | P1 | 目标 ≤1,200 行 |
| 2 | 4 个基础文件工具（read/write/edit/bash） | 留核心内置 | P1 | 对应 `os.exec` 改名 `bash` |
| 3 | LLM 三协议 + fallback | 留核心 | P1 | 不动 |
| 4 | ScopeGuard / RiskLevel / 审批 | 留核心原语 | P1 | 审批策略外移 |
| 5 | `ToolHook` / `tool_filter` / `ChatEvent` | 统一为事件总线 + 检查点 | P1 | 新旧事件分开 |
| 6 | `plan.*` + `plan_state.rs` | `plan` 组件 | P2 | 状态可写进会话历史 |
| 7 | `task.todo` + `TaskStore` | `todo` 组件 | P2 | pi 式历史状态 |
| 8 | `skill.load` + `SkillPack` | `skill` 组件 | P2 | 保留 SKILL.md 导入 |
| 9 | `ExperienceStore` + 反思 + Critic | `memory` 组件 | P2 | |
| 10 | `SessionStore` + `/recall` | `session` 组件 | P2 | 或留核心最小持久化 |
| 11 | `SpillStore` | 宿主内建服务（非插件） | P1 | 所有组件共享 |
| 12 | 上下文压缩 `maybe_compress_history` | `compact` 组件（可替换策略） | P2 | |
| 13 | `tree-core` 阶段/约束/guard | `workflow` + `guard` 组件 | P3 | |
| 14 | `domain` 领域包（角色/范式/红线/知识） | `domain` 组件 + WIT 清单 | P3 | 保留"基座不认识业务词汇" |
| 15 | `net-core` / `browser-core` | `net` 组件 | P3 | |
| 16 | `text-core` / `data-core` / `knowledge-core` | `text` / `kb` 组件 | P3 | |
| 17 | `workspace-core` / `shell-core` | `workspace` / `shell` 组件 | P3 | |
| 18 | `subagent.spawn` | `subagent` 组件 | P3 | |
| 19 | C ABI DLL 插件体系 | **立即删除**，三个示例插件改写为 wasm | P1 | 无双轨；Phase 1 随宿主骨架一起移除 |
| 20 | 配置页/能力页/技能页/空间页 UI | 精简为「模型/能力/组件/空间」四页 | P4 | 显性化配置 |
| 21 | 会话树（pi 有，现项目无） | `SessionStore` 增加 parentId + `/tree` | P5 | 可选增强 |
| 22 | 跨 Provider handoff | `base-llm` 增强 | P5 | 可选增强 |

**推迟项理由**：#21/#22 属增强而非简化，放在 P5，不阻塞主线；#19 按用户决策提前到 P1 立即删除（接受旧插件断供，不做桥接）；#14 领域包改造依赖事件总线稳定（P1）与 skill/memory 组件落地（P2），故排 P3。

---

## 6. 分阶段开发计划

### Phase 0 — 基线与备份（先决条件，必须先做）

- **P0-1 备份**：当前 `git status` 有 20+ 个未提交修改文件（`chat.rs`、`base-llm/*`、`plugin-host/*` 等）。先整体归档源码到项目外目录（命名含项目名+日期+轮次，如 `windpencilagent_20261130_pre-wasm`），排除 `target/`、`.tmp_test/`。**不要直接 commit 这些改动**，先与用户确认其归属。
- **P0-2 基线测量**：debug/release 构建时间、release 体积、启动内存、现有测试通过率、典型任务 token 消耗。记录到 `docs/基线测量-wasm前.md`。
- **P0-3 体积预算**：Wasmtime 会增大 release 二进制，设定上限（建议 ≤ +8MB），超标则裁剪 feature 或走动态加载。
- **P0-4 characterization 基线**（§10.4 E2）：全仓现有 561 个测试，其中 `wpa-engine` 132 + `plugin-host` 49 会随 crate 删除而消失。先把"删了也必须保住"的行为断言抄成独立测试文件，作为后续"功能对齐"的唯一判据；否则 P2/P3 的验收无从谈起。
- 验收：备份可恢复；基线数据齐全；体积预算已确认；characterization 测试能独立跑通。

### Phase 1 — 极简内核 + WASM 宿主骨架

- 新建 `wpa-core`、`wasm-host`，写 WIT 契约与 SDK 骨架。
- 重写 ReAct 循环（从 `chat.rs` 抽取，只留循环本体 + 4 内置工具 + 事件总线）。
- 定义 `HookEvent` 11 类检查点，保留 `ChatEvent` 给 UI。
- 实现 `ComponentHost`：发现（静态读 custom section）→ 安装 → 实例化 → 权限 → fuel/epoch/内存 → 熔断 → 卸载。
- **保留 `wpa-engine` 薄 façade**（§10.4 E1）：只 re-export 新 core 的装配入口，让 `wpa-desktop` 在 P4 之前仍能编译；否则整个 P1–P3 都在红构建上推进。
- **`config_schema` 动态化**（§10.4 E4）：`Field/Card` 改 owned `String`，增加组件动态注册通道与 `ConfigPage::Component`——插件配置页的前置条件，不能拖到 P4。
- **内核提示词去工具名耦合**（§10.5）：骨架只写行为要求，工具名由组件 `prompt-sections()` 注入；同步统一 `spill` locator 与内置 `read` 的命名。
- 验收（debug）：`cargo test -p wpa-core -p wasm-host` 通过；一个 `hello.wasm` 能被发现、授权、调用、卸载；越权调用被拒且写审计；fuel 耗尽触发 trap 不拖垮宿主；**组件尝试开 socket / 读 `../` 必须失败**（§10.2 S1/S2）；四个基础工具与旧实现行为对齐（以 P0-4 基线为准）。

### Phase 2 — 首批组件迁移（plan / todo / skill / memory）

- 四个组件按 SDK 模板实现，全部外移到 `components/` workspace。
- 事件钩子验证：`guard` 组件在 `before-tool` 拦截危险命令；`todo` 组件状态随会话历史分叉。
- 验收（debug）：四个组件端到端；会话分叉后 todo 状态正确；`/reload` 热重载生效；组件失败被熔断且主循环继续。

### Phase 3 — 其余能力外移 + 领域组件化

- 按迁移清单 #13-#18 逐项改写；每完成一个跑功能对齐测试。
- 领域包改为 WIT 清单 + 组件，保留"基座不认识业务词汇"。
- 验收（debug）：功能对齐矩阵无缺口；核心源码行数达标（~9k）；内置工具数 = 4。

### Phase 4 — UI 精简与体验收尾

- UI 收敛为四页（模型 / 能力 / 组件 / 空间）；组件安装/权限/启用全部点选，不手书 id 或路径。
- 清理旧体系残留：确认 `plugin-host` / `plugin-abi` / `pnc-probe.exe` 在 P1 已删除无残留；遗留 `.dll` 提示文案与改写指南就位。
- 验收（debug）：外部进程依赖 = 0；UI 配置全部显性化可点选。

### Phase 5 — 验证与 release 交付

- **debug 验证**：全量 `cargo test`、`cargo clippy -- -D warnings`、启动冒烟（CLI + 桌面）、组件连通（权限、事件、热重载）、长时间运行内存曲线。
- **release 交付**：`cargo build --release`，产出一个可运行客户端 + SDK zip；实测体积与启动内存；与 Phase 0 基线对比。
- 验收：release 产物可运行；体积在预算内；交付总结含端点/命令/文件清单。

---

## 7. 风险登记册

| 风险 | 影响 | 缓解 |
|---|---|---|
| Wasmtime 增大 release 体积 | 违反小体积偏好 | P0 设预算；feature 裁剪；必要时组件宿主动态库化 |
| 同步组件调用阻塞 tokio worker | 吞吐下降 | 整体 `spawn_blocking`；同组件串行、跨组件并行 |
| 组件无限循环/爆内存 | 宿主被拖垮 | fuel + epoch + limiter 三保险 |
| 事件钩子链式改写导致不可预测 | 行为难调试 | 首个 deny/modify 生效；审计记录每次 verdict；可关闭单个组件 |
| 旧插件立即断供 | 现有 DLL 插件用户失效 | 用户已接受；README/Release Notes 顶部醒目提示 + 提供 SDK 改写指南；示例插件先改写为 wasm 作为模板 |
| 功能外移过程回退 | 能力缺口 | 逐项对齐测试；任一缺口不进下一阶段 |
| 当前改动未提交即被覆盖 | 数据丢失 | 用户已决策：开工前先 commit 并 push，再启动 Phase 0 |
| ~~WASI 默认 linker 链上 sockets/filesystem，绕过自定义能力~~ | — | **已消除（D5）**：宿主不引入 `wasmtime-wasi`，linker 为空；组件 `no_std` 零 import，没有任何 WASI 调用入口 |
| ~~hook 与工具共用 Store 导致重入死锁~~ | — | **已消除（实现方式不同于 D2 原议）**：`in_hook` 拒绝钩子内 `tools.invoke`，全局 `DepthGuard` 把回调深度锁在 1；不用"每组件两个实例"，零额外内存。见 §11.3 |
| **P1 删 `wpa-engine` 打断桌面端** | P1–P3 全程编译红 | 保留薄 façade 到 P4（§10.4 E1） |
| **提示词硬编码工具名 + 组件未安装** | 模型调用不存在的工具，静默失效 | 提示词去工具名，改由组件 `prompt-sections()` 注入（§10.5） |

---

## 8. 验证与交付口径（项目铁律）

- **过程验证用 debug**：`cargo check` / `cargo test` / 冒烟。
- **交付必须有 release**：`cargo build --release` 产出客户端可执行文件，不只用 debug 结论。
- **每轮开发前备份上一轮全部源码**（排除构建产物）。
- **编码前征得同意**：本文确认后才动代码。
- **说 git commit 时一并推送 GitHub**（普通 push，不强推）。

---

## 9. 决策状态（全部已确认）

1. ~~运行时~~ → **Wasmtime + Component Model**。
2. ~~范围~~ → **确认全清单 22 项**，#21/#22 归 P5。
3. ~~迁移窗口~~ → **立即删除，强制改写**（见 4.6）。
4. ~~未提交文件~~ → **先提交并推送**，再启动 Phase 0。

**v0.4 四项待决（见 §10.7）——全部已落地**：D1 `verdict.ask` 已进契约 / D2 以"禁止重入"实现（§11.3）/ D3 保留 `wpa-engine` façade 待 `wpa-core` 建好后接 / D4 组件 `tools.invoke` 已开且深度锁 1。

**下一步**：`wpa-core`（ReAct 主循环 + read/write/edit/bash 四件 + 事件总线 + 组件装配），随后 Phase 2 首批组件迁移。每轮开发前先备份上一轮源码（项目铁律）。

---

## 10. 补充审查（v0.4）：源码复核后的 12 项缺口

> 复核方式：把 v2 契约与 `wpa-api` / `agent-core` / `toolkit-core` / `wpa-engine` 的实际结构逐字段对照。
> 结论：**设计方向成立，但契约层漏了 6 类真实存在的语义，工程层漏了 5 个会让阶段计划跑不通的点**。以下全部有源码证据。

### 10.1 WIT v3 增量修订（契约缺口 6 项）

| # | 缺口 | 源码证据 | 后果（不补会怎样） |
|---|---|---|---|
| C1 | `plugin-manifest` 只剩 id/version/description | `GroupManifest`（`wpa-api/src/manifest.rs:67-91`）实际有 10 个字段：`name` `kind` `depends_on` `capabilities` `phases` `min_base_version` `risk` | **能力解析、依赖拓扑启停、阶段收敛、版本闸全部失效**。迁移清单 #13/#14 直接做不成——`resolve_needs` 靠 `capabilities`，`tool_filter` 靠 `phases` |
| C2 | `verdict` 缺 `ask` | `HookVerdict::{Allow, Deny, Ask}`（`toolkit-core/src/hooks.rs:14-21`），`evaluate()` 语义是"有 Deny 即 Deny，否则有 Ask 即 Ask" | 插件无法表达"我拿不准，交人工审批"——只能 `pass`（等同放行）或 `deny`（一刀切），审批策略组件（#4）无从实现 |
| C3 | `tool-spec.risk` 只有静态档位 | `ApiTool::risk_for(&args)`（`wpa-api/src/group.rs:49-52`）+ `Tool::risk_for`（`toolkit-core/src/tools/mod.rs:85-88`），审批判定**真正依据**是参数级 | 参数级分级丢失：`bash` 的 `ls` 与 `rm -rf` 会被当成同一档，审批要么全弹要么全放 |
| C4 | `tool-reply` 无结果类型 | `ToolResult.kind: ResultKind::{Text, Json, FileRef, Error}`（`toolkit-core/src/tools/mod.rs:23-28`） | 截图/报告/大文件（`FileRef`）只能塞进字符串；`detail` 是 `Option<Value>` 而非 `string`，JSON 语义被抹平 |
| C5 | 无 `tools.invoke`（组件调核心工具） | `subagent.spawn` 现状是通过 `ToolExecutor` 直接驱动会话 | `subagent` / `domain` / `kb` 组件无法复用 `read`/`bash` 等核心工具，只能各自重写一遍——这会把刚删掉的耦合装回插件里 |
| C6 | `settings` 只有一行注释 | `config_schema::Field{key,label,help,kind,section}` + `Card` + `ConfigPage`（`wpa-engine/src/config_schema.rs:127-180`），**全是 `&'static str` 编译期常量** | 业务组件无配置面 → 违反用户铁律 5（配置显性化、不手书）。且现有结构是静态的，必须同步改成 owned String + 动态注册，否则接不上 |

**修订后的稳定层类型（v3，替换 §4.2.1）**：

```wit
package windpencil:wpa@1.0.0;

interface types {
  enum risk-tier { none, low, medium, high, critical }   // 补 none：对齐 RiskLevel/RiskTier
  
  record tool-spec {
    name: string,
    description: string,
    brief: string,                 // 一行摘要，单独给 UI 工具列表，不占模型 token
    input-schema: string,
    capabilities: list<string>,    // 受控词表标签（caps::KNOWN），供 resolve-needs
    risk: risk-tier,               // 静态典型档位（展示/缺省）
    concurrency-safe: bool,
  }

  variant detail-body {            // 替代裸 string：区分文本/结构化/文件引用
    text(string),
    json(string),
    file-ref(file-ref),
  }
  record file-ref { path: string, mime: string, bytes: u64 }

  record tool-reply {
    ok: bool,
    summary: string,
    detail: option<detail-body>,
    duration-ms: u64,
  }

  record plugin-manifest {         // 逐字段补回 GroupManifest 语义
    id: string,                    // 命名空间.id，如 file.path_info
    name: string,
    version: string,
    abi: string,                   // "wpa@1.0.0"：宿主据此选 world 与 linker 配置
    world: string,                 // base | standard | full
    description: string,
    capabilities: list<string>,
    depends-on: list<string>,      // 拓扑启停
    phases: list<string>,          // 阶段收敛
    min-host-version: option<string>,
    hook-priority: s32,            // 小者先跑；决定 guard 与审批的相对位置
  }
}
```

**核心接口（替换 §4.2.2）**：

```wit
interface core {
  use types.{risk-tier, tool-spec, tool-request, tool-reply, tool-error,
             plugin-manifest, prompt-section, settings-schema};

  describe: func() -> plugin-manifest;
  tools: func() -> list<tool-spec>;
  risk-for: func(tool: string, args: string) -> risk-tier;   // 补 C3：审批前宿主必调
  call: func(req: tool-request) -> result<tool-reply, tool-error>;
  prompt-sections: func() -> list<prompt-section>;           // 补：领域/技能注入提示
  settings: func() -> settings-schema;                       // 补 C6：配置卡片
  shutdown: func();
}

record prompt-section { title: string, body: string, order: u32 }
```

**`tool-request` 与 `turn-context` 的对应修订**（补 C3 与授权语义）：

```wit
record tool-request {
  tool: string,
  args: string,            // JSON：业务载荷透明，宿主不解析
  turn: borrow<turn-context>,   // 有状态插件拿上下文，不用再传 session-id 字符串
}

resource turn-context {
  get: func(key: string) -> option<string>;
  set: func(key: string, value: string);
  note: func(text: string);
  scope: func() -> list<string>;   // 只读：授权范围快照（宿主强制，不是协商）
  denied: func() -> list<string>;  // 只读：拒绝清单
}
```

`authorized_scope` / `denylist` 现由 `ToolRequest` 携带（`wpa-api/src/group.rs:63-66`）。v3 把它们**降级为只读查询**：执行前的拦截由宿主做（插件不可信），插件只能在需要时读快照做提示/分流。这是与 v2 的实质差异——授权不再"随请求传给插件"，而是"宿主先拦，插件可读"。

**`settings-schema` 定义（补 C6，直接对照 `config_schema::{FieldKind, Field, Card}`）**：

```wit
interface settings {
  enum field-kind {
    text, secret, bool, list,
    int(min: s64, max: s64),
    float(min: f64, max: f64),
    slider(min: s64, max: s64),
    enum(list<string>),          // 静态枚举：插件不支持 Pick/Action 这类动态源
    path(dir: bool),
  }
  record field { key: string, label: string, help: string, kind: field-kind,
                 section: string, restart: bool }
  record card  { id: string, title: string, desc: string, page: string, fields: list<field> }
  record settings-schema { cards: list<card> }
}
```

与现有实现的差异要明确：现有 `FieldKind` 还有 `Pick` / `Action`（来源是 `Domains`/`LlmProfiles`/`LlmPresets` 三个编译期枚举）——**插件态没有这种动态源**，一律降级成 `enum(list<string>)`。宿主按 `settings()` 返回的 cards 渲染，取值存 `kv` 的组件命名空间，写回后由宿主判定是否需要重启组件（`restart` 字段）。

**补充 import（新增，用于 C5 与 shell/browser 类组件）**：

```wit
/// 组件回调核心工具：subagent/domain 复用 read/bash 的唯一正路
interface tools {
  invoke: func(name: string, args: string) -> result<tool-reply, tool-error>;
  list: func() -> list<tool-spec>;   // 不含自身，防递归
}

/// 进程执行：WASI P2 没有 spawn，shell 组件只能走这条宿主闸门
interface process {
  record exec-request { program: string, args: list<string>, cwd: option<string>, timeout-ms: u64 }
  record exec-result  { status: s32, stdout: string, stderr: string, truncated: bool }
  exec: func(req: exec-request) -> result<exec-result, tool-error>;
}
```

`process` 的存在是硬约束不是设计偏好：**WASI Preview 2 根本没有进程创建能力**，`shell` 组件若不经过宿主 `process` import 就实现不了（迁移清单 #17）。同时它必须复用 `kern_core::ScopeGuard` + denylist + `restricted` 令牌 —— 现在 `shell-core/src/lib.rs:197-201` 的 `scrubbed_env` / `is_credential_var` 逻辑要原样搬进宿主侧。

**`verdict` 修订与合并规则（替换 §4.2.4 的裁决语义）**：

```wit
variant verdict {
  pass,                          // 不表态
  allow,                         // 显式放行，可短路后续 ask
  ask(reason: string),           // 交人工审批（补 C2）
  deny(reason: string),
  modify(payload: string),       // 改写消息/参数/结果
  steer(message: string),        // 中断当前流程，插入消息
  follow-up(message: string),    // 本轮结束后追加
}
```

多组件订阅时的**裁决合并规则必须写死**（否则行为不可预测，也无法写测试）：

1. 任一 `deny` → 立即终止分发，取该 deny。
2. 出现 `allow` → 跳过后续 `ask`，但**不跳过** `deny`。
3. 无 `allow` 且有 `ask` → 交宿主审批链（`ApprovalCallback`）。
4. `modify` **链式**：按 `hook-priority` 升序依次改写，后者看到前者结果；每轮最多链 4 次，超出丢弃并审计。
5. `steer` / `follow-up` **累加**：每轮各上限 3 条，去重后按优先级入队。
6. 单组件超时 / 熔断 / trap → 视作 `pass` + 审计，**不得阻断主循环**。

调用顺序（对齐现有链路，`agent-core/src/chat.rs:1441-1465`）：`denylist 硬闸` → `hooks`（按 priority）→ `risk_for` 参数级分级 → 审批 → 执行。

### 10.2 沙箱与权限补强（安全缺口 4 项，比契约更危险）

| # | 缺口 | 说明 | 处置 |
|---|---|---|---|
| S1 | ~~`wasi:sockets` 会绕过 `http` 能力~~ | 原风险：Wasmtime 的 `add_to_linker_sync` 默认把 cli/clocks/filesystem/sockets 一起链上，组件可自行开 TCP。 | **已消除（2026-11-30 决策 D5）**：宿主**完全不引入 `wasmtime-wasi`**，linker 保持空。组件是零 import 的 `no_std` 产物，没有任何 WASI 入口可调。"开 socket 必须失败"从运行时断言变成**编译期不可表达** |
| S2 | **`wasi:filesystem` preopen 越权** | 文件能力改走自定义 `filesystem` import：宿主对每次路径 `canonicalize` 后做前缀校验，拒绝 `..`、符号链接逃逸、写系统目录；每组件只授权自己的 `data_dir` + 空间根 | 保留（能力改走 `wpa:host/fs`，不放开 WASI） |
| S3 | ~~环境变量泄漏凭证~~ | 原风险：`WasiCtxBuilder` 若透传进程 env，组件读得到 LLM API key。 | **已消除**：不引入 WASI = 没有 `wasi:cli/environment` 这个入口。宿主 API key 只存在于宿主进程，组件只能通过自定义 `kv`/`settings` 取到显式下发的值 |
| S4 | **HTTP 出站无出口约束** | `http` import 需带：域名白名单（组件级）、连接超时、响应体大小上限、重定向次数上限、**连接时二次校验解析后的 IP**（防 DNS rebinding）。同时沿用宿主唯一 reqwest 池（`GroupRuntime::http()` 的既有约定：插件不得自建 Client） | 保留 |

S2 与 S4 必须写进 `wasm-host` 的 `HostConfig`，并在对应阶段做成**可被测试断言的用例**（如"读 `../etc/passwd` 必须返回 permission-denied"、"非白名单域名必须拒绝"）。

> **D5 决策（2026-11-30）：宿主零 WASI，组件 `no_std` + `alloc`。**
> 原因：`wasmtime-wasi` 的 `p2` feature 硬绑 `wasmtime/async`，async 又依赖 `wasmtime-internal-fiber`（含 C 文件，必须 MSVC 编译）——这把"任何机器都能 `cargo build`"破坏了，也推高体积。
> 代价与约束：组件不能用 `std`（`std::fs` / `std::env` / `std::net` / `println!`）。但 `alloc` 仍可用，`String` / `Vec` / `HashMap` / `serde_json` 都能写。被禁掉的恰好是本就不该让插件直接碰的操作系统能力。
> 组件侧需要自带三样东西：`#[panic_handler]`、全局 allocator、`cabi_realloc`（wit-bindgen 对 `target_env = "p2"` 不生成）；另需补 `memcpy/memmove/memset/memcmp`（`no_std` 下 LLVM 会生成调用而 `compiler_builtins` 未提供）。

### 10.3 调用语义补充（3 项，决定稳定性）

| # | 问题 | 结论 |
|---|---|---|
| L1 | **重入死锁** | `LoadedComponent.store: Mutex<Store>` 且 hook 与工具共用同一 Store 时，hook 内调用同组件工具会自锁。→ 每个组件开**两个 Store**（hook store / tool store），或 hook 期间禁止同组件工具调用并返回明确错误。推荐前者 |
| L2 | **hook 超时缺失** | 现有设计只给 `call` 设了 fuel/epoch。hook 在循环内同步执行，一个慢 hook 会拖死整轮。→ hook 也套 epoch deadline（默认 2s），超时按 `pass` 处理并审计 |
| L3 | **不支持流式回调** | WIT 无回调，宿主无法在组件执行中途"推"数据。Provider 组件的流式必须**拉模式**：`resource completion { next-chunk: func() -> option<chunk> }`，由宿主循环拉取。`base-llm` 现在的 `as_streamer() -> &dyn LlmStreaming`（`base-llm/src/types.rs:189-192`）是推送语义，跨边界需改写 |

### 10.4 工程缺口（5 项，会让阶段计划直接跑不通）

| # | 缺口 | 证据 | 处理 |
|---|---|---|---|
| E1 | **P1 删 `wpa-engine` 会当场打断桌面端** | `wpa-desktop/src/engine_thread.rs:19-22` 直接 `use wpa_engine::{assemble, build_session, Base, SessionInfo, SessionOpts}`，另用 `cards()/FieldKind/Snapshot/catalog`；共 4,382 行 | **P1 保留 `wpa-engine` 作薄 façade**（只 re-export 新 core 的装配函数，~200 行），P4 再删。否则 P1–P3 全程 `cargo check` 红，违反"每阶段可编译可验证" |
| E2 | **删除即丢失 181 个测试** | 全仓 561 个测试；`wpa-engine` 132 + `plugin-host` 49 | P1 前先做 **characterization 基线**：把要保住的断言抄成 `wpa-core/tests/behavior_*.rs`，否则"功能对齐"没有判据 |
| E3 | **构建链未定义** | 文档只写 `wasm32-wasip2` | 明确：`wit-bindgen` 生成绑定 → `cargo build --target wasm32-wasip2` 直出组件；CI 加 `wasm-tools validate`、WIT 破坏性变更检测（`wit-parser` 对比 wpa@1.0.0）、**单组件体积门禁 ≤300KB** |
| E4 | **`Field` 静态化挡住插件配置页** | `Field.key: &'static str`，`cards()` 是 `fn() -> Vec<Card>` 常量函数 | 改为 owned `String` + `ComponentRegistry` 动态追加卡片；`ConfigPage` 增 `Component` 页。这是迁移清单 #20 的前置条件，不能留到 P4 |
| E5 | **性能预算缺失** | 基线文档只有体积/行数 | 补可测指标：组件调用开销 p50 ≤2ms / p95 ≤10ms；100 组件 discover ≤200ms；实例化 ≤10ms；hook ≤2ms。写进 P5 验收 |

### 10.5 提示词与工具名耦合（一个会静默失效的坑）

`chat.rs` 骨架提示词里硬编码了 5 个工具名：`task.todo`、`ws.switch`、`skill.load`、`plan.exit`、`file.read`（`grep -o '\`[a-z][a-z._]*\.[a-z_]*\`' crates/agent-core/src/chat.rs`）。其中 `task.todo` 出现在"多步骤任务必须第一轮写入"这条强制指令里。

组件化后这 5 个工具分别属于 4 个不同组件，**内核提示词若继续写死工具名，模型会去调用不存在的工具**——这正是 `registry.rs:8-31` 文档里警告的"工具名写死 → 静默失效"那个坑，只是从规划器换到了提示词。

处理：

1. 内核骨架提示词只描述**行为要求**（"多步骤任务先列清单"），不写工具名。
2. 由组件通过 `prompt-sections()` 注入"用 `todo` 做清单"这类具体指引，未安装该组件时自然不出现。
3. `spill` 回填的 locator 文案写的是 `file.read`，而新内置工具叫 `read`（迁移清单 #2）——**必须统一**，否则 locator 指向不存在的工具。

### 10.6 迁移清单补充项（原 22 项之外）

| # | 项 | 阶段 | 理由 |
|---|---|---|---|
| 23 | 内核提示词去工具名耦合 + 组件 prompt-section 通道 | P1 | §10.5，不做则首批组件迁移即静默失效 |
| 24 | `wpa-engine` 薄 façade（P1 建、P4 拆） | P1 | §10.4 E1 |
| 25 | characterization 测试基线（181 个待迁断言） | P0 | §10.4 E2 |
| 26 | `config_schema` 动态化（owned String + 组件页） | P1 | §10.4 E4，插件配置页前置 |
| 27 | 组件健康度可视化（调用数/失败率/熔断态/最近 trap） | P4 | 可操作性：熔断发生时用户要能看见 |
| 28 | 组件安装状态机对齐"双闸门"（discovered→installed→enabled） | P1 | 沿用现有语义，避免 UI 与后台两套状态 |

### 10.7 需要你确认的新决策（4 项）

| # | 决策 | 我的建议 | 影响 |
|---|---|---|---|
| D1 | `verdict` 是否加回 `ask` | **加**（对齐现有 `HookVerdict::Ask`） | 审批策略组件能否实现 |
| D2 | hook 与工具是否分 Store | **分**（防重入死锁） | 内存翻倍（每组件两个实例）vs 死锁风险 |
| D3 | P1 是否保留 `wpa-engine` façade | **保留到 P4** | 否则桌面端在 P1 就编不过 |
| D4 | 组件能否 `tools.invoke` 核心工具 | **允许，深度限 1** | subagent/domain 组件能否复用核心工具；限制深度防递归 |

### 10.8 v3 契约相对 v2 的净变化

- **新增**：`risk-tier.none`、`tool-spec.{brief,capabilities}`、`detail-body` 变体、`manifest` 8 个字段、`risk-for`、`prompt-sections`、`settings`、`tools.invoke`、`process.exec`、`verdict.ask/allow`、`file-ref`。
- **不变**：world 三层 + `include`、`borrow<turn-context>`、稳定层/易变层分包。
- **收紧**：linker 白名单（不链 sockets/filesystem）、env 清空、hook 超时、裁决合并规则。

---

## 11. 实现进展（Phase 1 第一段 + 第二段）

> 本节记录**已经写进代码并被测试覆盖**的部分，与上文设计稿区分开：上文是目标，本节是现状。

### 11.1 已完成

| 项 | 落点 | 验证 |
|---|---|---|
| WIT 契约 v1 | `wit/{types,core,session,hooks,host,worlds}.wit` | bindgen 通过；`cargo check -p wasm-host` |
| 静态层 | `crates/wasm-host/src/{manifest,policy,breaker}.rs` | 24 个单测 |
| 裁决合并 | `crates/wasm-host/src/hook.rs` | 8 个单测（deny 短路 / allow 压 ask / modify 上限 4 / steer 去重 / 上限计数） |
| base world 宿主 | `host.rs` `Instance::Base` | e2e：`tests/e2e_component.rs` 2 项 |
| **standard world 宿主** | `host.rs` `Instance::Standard` + `session` 资源实现 + `emit()` | e2e：`tests/e2e_hooks.rs` 5 项 |
| **full world 宿主** | `host.rs` `Instance::Full` + `bindings_full` + 六个能力 import 的 Host 实现 | e2e：`tests/e2e_full.rs` 5 项 |
| **能力闸门（注入式）** | `crates/wasm-host/src/services.rs`：`ComponentServices` + `FsPolicy` + `NoServices` | 8 个单测（路径越界 / `..` / 只读 / 深度闸门） |
| **清单↔二进制静态对账** | `host.rs` `check_world_imports()` | e2e：base 冒充 full、standard 冒充 full 各 1 项 |
| 示例组件 | `tests/fixtures/{hello,guard,full,loop}-component` | 19KB / 21KB / 33KB / 14KB，**零 `wasi:` import** |
| 无 WASI 决策 | 无 `wasmtime-wasi` 依赖 | 依赖图无 `wasmtime-wasi` / `fiber` / `zstd` |
| **覆盖式能力配置** | `policy.rs` `resolve(world, Option<&[String]>)` + `optional_ceiling()` + 六个 import 逐调用查 `caps` | 11 lib 单测 + e2e `capability_config_narrows_full_world` |
| **epoch 超时夹具** | `fixtures/loop-component`（`loop.wasm`，按载荷死循环） | e2e：`tests/e2e_timeout.rs` 3 项 |
| **trap 后实例重建** | `host.rs` `Inner`/`acquire()`/`poisoned` + `AuditKind::Reload` | e2e `instance_still_works_after_timeout` |
| **工具契约** | `wpa-api/src/tool.rs`：`Tool` / `ToolCtx` / `ToolResult`（纯数据，不依赖运行时句柄） | 与 `ApiTool` 语义一致，装配期单向适配 |
| **极简内核** | `crates/wpa-core`：`agent.rs`（ReAct）+ `prompt.rs` + `registry.rs` + `events.rs` + `approval.rs` + `policy.rs` | 15 lib + 9 e2e |
| **内置四工具** | `wpa-core/src/tools/{fs,bash}.rs`：`read/write/edit/bash` | 14 项行为断言（越界 / 只读 / 唯一匹配 / 超时真杀进程 / 高危命令） |
| **组件工具适配** | `wpa-core/src/component.rs`：`ToolSpec → Tool`，`spawn_blocking` 隔离同步调用 | 由组件 deny e2e 间接覆盖 |
| **薄 façade** | `wpa-engine/src/minimal.rs`：`minimal_agent(&AppConfig, opts)` | 1 单测（无模型 → 显式报错） |

**测试总数：155**（wasm-host 62 = 46 lib + 16 e2e；wpa-api 30；wpa-core 63 = 15 lib + 8 baseline + 9 ReAct e2e + 14 工具 e2e + 5 todo + 8 plan + 4 combo）。
`cargo clippy -p wpa-core -p wpa-api -p wpa-engine --all-targets -D warnings` 无告警；`cargo check --workspace` 通过。

### 11.2 实现中发现的约束（写契约时必须知道）

1. **resource 必须给 `with` 映射，键用点号**。资源默认生成 `pub enum TurnContext {}`（不可构造），宿主无法造句柄；键格式是 `"{package}/{interface}.{resource}"`，即 `"windpencil:wpa/session.turn-context"`；斜杠形式（`/turn-context`）会被拒并报 "not referenced in the target world"。
2. **`imports: { default: trappable }` 的返回类型是"双层 Result"**。每个 import 函数都返回 `Result<WIT 返回值, wasmtime::Error>`；当 WIT 返回值本身是 `result<a, e>`（如 `kv.get`）时，签名是 `Result<Result<Option<String>, ToolError>, wasmtime::Error>`。宿主侧不会 trap，外层恒 `Ok`，可用 `trap()` 辅助函数收窄。
3. **`add_to_linker` 的 `D` 推不出来**，要显式给 `HasSelf<T>`：
   `add_to_linker::<ComponentState, HasSelf<ComponentState>>(&mut linker, |s| s)`。
   注意 full world 应直接用世界级的 `FullPlugin::add_to_linker`，逐个接口注册会漏 `types`。
4. **`types` 是"隐式 import"**：只要组件导出 `core`（签名 `use types.*`），它就会 import `windpencil:wpa/types@1.0.0`。因此"base = 零 import"实际是**除 `types` 外零 import**；`types` 还要求宿主实现 `impl types::Host`（空实现，无函数）。
5. **三套 world 的生成类型名义不同**，`ToolReply`/`ToolSpec`/`Verdict`/`EventKind` 不能混用，必须各写一份转换（`convert_reply_{base,std,full}`）。逻辑可抽成固有方法，trait impl 只做转调（`session` 就是这么做的）。
6. **注记是"回合内累积、跨回合清空"**：不能按每个检查点清，否则 before-tool 与 turn-end 注入的上下文互相覆盖；`take_notes` 取走即清空，避免同一句话在上下文里越堆越多。
7. **base 组件不会被投递事件**：`emit()` 只遍历 `world != Base`；否则会对没有 `hooks` 导出的实例调用不存在的函数。
8. **`tools()` 必须在装载时缓存**：`tools.invoke` 发生时本组件 Store 已持锁，再调 `tools()` 读自己的工具名会自锁死。现在在 `load()` 里缓存 `own_tools`。
9. **清单与二进制会不一致，且必须静态拦**：`Component::component_type().imports(&engine)` 能拿到真实 import 名单（形如 `windpencil:wpa/kv@1.0.0`），据此对账；不做这一步，"清单说 full、组件只 import session"会照常装载成功，UI/审计会展示一份它根本拿不到的能力面。
10. **trap 是不可逆的：实例就此报废**。任何 trap（含 epoch 超时）之后，wasmtime 对再次进入该组件实例一律返回 `cannot enter component instance`。也就是说 trap 不是"这次调用失败"，而是"这个实例永久不可用"。宿主必须 `poisoned` 标记 + 下次进入前用同一份 `Component` 重建 `Store + Instance`；否则一次超时就把组件永久废掉，而熔断恢复后依然废。`Store` 与 `Instance` 因此被绑进同一个 `Inner` 结构，重建时整体替换。
11. **`classify_trap` 必须遍历 source 链**。`wasmtime::Error` 顶层 Display 只有 `error while executing at wasm backtrace: ...`，`wasm trap: interrupt` 在最底层；只看 `to_string()` 会把所有超时误判成普通崩溃（第一版就是这么写的，被 `e2e_timeout` 抓出来）。现按 `Error::source()` 逐层匹配 `interrupt` / `epoch` / `fuel`。
12. **能力配置必须是覆盖式，否则"只开一项"无法表达**。`None`（未配置）= world 默认全给；`Some([])` = 除结构件全关；`Some([...])` = 列表 ∩ 上限。同时 `session` 是结构件（standard/full 组件必然 import 它，关掉等于关掉整个组件），配置里写不写都会被补齐。
13. **"注册 ≠ 授权"必须在调用路径上兑现**。full world 的六个 import 必须全部注册（少一个就实例化失败），所以能力开关不能靠 linker 裁剪，只能每个 import 入口先查 `ComponentState::caps`。`log` 的 WIT 返回值是 void、无从回报，未授权时静默丢弃（装载审计里已写明生效集）；`tools.list_tools` 未授权返回空列表而不是给一份调不动的清单。
14. **组件工具调用必须离开 async worker**。`ComponentHost::call` 是同步的（Store 需要 `&mut` 且已加锁），直接在 async 里调用会占住一个 runtime worker 长达组件超时时间（默认 30s），期间取消、UI 心跳全部停摆。适配层一律 `tokio::task::spawn_blocking`。
15. **内置工具的 `ToolCtx` 必须是纯数据**。若把 `GroupRuntime`（HTTP/存储句柄）塞进工具上下文，`read`/`bash` 就被迫依赖装配层，`wpa-api` 也再无法被独立 workspace 的树引用。因此 `wpa-api::Tool` 与 `ApiTool` **并列而非合并**，由 `wpa-core` 做单向适配。
16. **上下文压缩必须按"组"丢**。一条 user 消息 + 其后的 assistant/tool 消息是一组；按条丢会留下孤立的 `tool` 结果，provider 直接 400。压缩前还要过 `before-compact` 检查点——组件可能正是靠历史工作的（deny 即放弃压缩）。
17. **审批默认必须是 DenyAll**。内核对高危工具（`bash`）无条件走审批，而审批通道默认不存在 ⇒ 默认不可用。"忘了配审批"的后果必须是"高危工具不可用"，不能是"整台机器随便跑"。`AllowAll` 只在 `auto_approve` 显式开启时装配，并在 warnings 里写明。

### 11.3 尚未实现的部分

- **能力提供者尚未接入**：`http` / `process` / `tools` 三个闸门已就位但默认拒绝，真正实现（net-core 的 HTTP、shell-core 的进程、toolkit-core 的工具表）要由 `wpa-core` 注入；`log` 已转发到审计总线，`kv` 已落盘，`filesystem` 由宿主自带 `FsPolicy` 直接执行。
- **超时与恢复已覆盖**：`fixtures/loop-component` 按载荷进入死循环，`e2e_timeout.rs` 断言三件事——工具调用返回 `HostError::Timeout` 且耗时可预期、钩子超时按 `pass` 处理、trap 后实例被重建且后续调用正常。
- **D2（hook 与工具分 Store）没有走"分 Store"路线**：改为"禁止重入"——`in_hook` 标志拒绝钩子内 `tools.invoke`，全局 `DepthGuard` 把回调深度锁在 1，两者叠加后不可能在同一把 Store 锁上重入。代价是零额外内存（不用每组件两个实例），已由 `hook_cannot_invoke_tools` 覆盖。
- **`kv` 每次 set 全量重写整个 JSON**：字段多了会抖（一次 set = 一次全量序列化 + 写盘）。当前规模（几十个键）可接受，等组件真正高频读写再改成"追加日志 + 周期压缩"。
- **`wpa-core` 已建**：ReAct 循环、四内置工具、事件总线、组件工具适配、薄 façade、取消令牌都已落地并有测试；**未做**的是——流式输出（`LlmStreaming` 已存在但内核只用 `complete`）、`spill` 大输出落盘（当前只有截断）、以及把 `http/process/tools` 三个能力闸门接到真实服务实现（`ComponentServices` 仍默认全拒）。
- **旧内核仍在**：`agent-core`（3.7k 行 `chat.rs`）与 `wpa-engine` 的大量旧模块照常编译运行，桌面/CLI 目前走的还是旧链路。新内核通过 `wpa_engine::minimal_agent` 可独立装配，**切换入口留到 P4**（否则 UI 与内核同时改，问题无法归因）。
- **characterization 基线已完成（P0-4）**：见 §11.4。旧内核 48 项断言已逐条判定去向，其中 4 项发现新内核缺失并已修。

### 11.4 Phase 2：行为基线沉淀 + 首个业务组件

#### P0-4 基线（`docs/行为基线-旧内核48项对照.md`）

48 项判定：**KEEP 11 / FIXED 4 / MOVE 28 / DROP 5**。要点：

| 判定 | 代表项 | 结论 |
|---|---|---|
| KEEP | ReAct 循环、审批、钩子 deny、schema 必填、sanitize、按组压缩 | 内核必须自己守，均已有断言 |
| FIXED | 截断只留头、无取消、未知工具归因错、缺参未拦 | 本轮修 + 加断言 |
| MOVE | 经验库、技能目录、`/recall`、网络目标范围校验（8 项）、plan（5 项） | 外移组件；文档逐项标注靠哪个契约表达 |
| DROP | 关键词降级模式、帮助文本、token 估算、摘要式压缩 | 写明理由，避免日后被"补回来" |

四条 FIXED 的具体问题（都是真实缺陷，不是风格问题）：

1. **截断只留头部**：shell 报错、编译失败、栈顶都在输出末尾，只留头等于把诊断信息砍掉。改为头 2/3 + 尾 1/3。
2. **没有取消**：UI 点"停止"无处可去。`Agent::cancel_token()` + `turn()` 包装 `run_turn()` 做回滚（history 截断 + `turn_no` 回退）。
3. **未知工具归因错**：按 `Critical` 风险走审批，用户看到"未获审批"而非"工具不存在"。改为先查注册表直接报错。
4. **缺必填参数未拦**：工具各自报错导致同一错误 N 种说法。`registry::missing_required()` 统一在组件改写之后、审批之前拦。

#### 首个业务组件：`todo`（`tests/fixtures/todo-component`）

验证目标不是"todo 能跑"，而是**内核里没有 todo 这个词也能跑**：

| 能力 | 落点 | 断言 |
|---|---|---|
| 工具注册 | 组件 `tools()` → `ToolSpec` → `ComponentTool` | `component_tool_reaches_the_model_without_kernel_help` |
| 跨回合状态 | `turn-context.get/set`（宿主 kv） | `todo_written_by_tool_is_injected_next_turn` |
| 上下文注入 | `context` 检查点返回 `modify` | `context_checkpoint_reads_back_what_the_tool_wrote` |
| 错误回传 | `ToolError::InvalidArgs` → tool 消息 | `invalid_status_is_reported_back_to_the_model` |
| 收尾提醒 | `turn-end` 返回 `follow-up` | `doing_item_produces_follow_up_next_turn` |

组件 62KB（含 no_std `serde_json`），零 `wasi:` import。清单**不常驻**提示词：只在 `context` 检查点按需注入，没有待办时一个 token 不花。

#### 第二个业务组件：`plan`（`tests/fixtures/plan-component`）

承接基线 **#44–#48**（旧内核 `plan_state.rs` 的五项断言）。`todo` 是线性清单，
没有依赖与成环概念，**不是 plan 的替代**；两者的区别就是"有没有前置关系"。

| 基线项 | 组件侧落点 | 断言（`wpa-core/tests/component_plan.rs`） |
|---|---|---|
| #44 重复/悬空/成环 | `Plan::validate()`：id 唯一非空、依赖存在、三色标记找环 | `validate_catches_dup_missing_and_cycles`（三条错误同一回合回传模型） |
| #45 依赖就绪 | `Plan::ready()`：deps 全 done 才进入就绪集合 | `ready_waits_for_deps`（前置未完成拒 done；a 完成后 b、c 同时就绪） |
| #46 状态渲染 | `Plan::render()`：`[ ]/[>]/[x]/[!]` + 依赖 + 备注 + 下一步 | `render_marks_status_and_next_step` |
| #47 建→推进→完成 | `plan.create/update/view` | `create_then_update_flow`（0/2 → 2/2 → 全部完成；备注不被覆盖） |
| #48 空/成环拒绝 | 建立前校验，失败不落盘 | `create_rejects_cycle_and_empty`（非法计划不得覆盖旧计划） |

设计要点：

1. **整份计划一个键**（`plan.state`）：目标与条目分键存会出现"目标写进去了、
   条目没写进去"的中间态，回读校验也没法一次校验完整。
2. **写后回读按条目数校验**：与 `todo` 同一条不变量，写不进去当场报错，
   不让模型以为存上了、下一回合看到空计划。
3. **`doing/done` 必须前置全完成**：拒绝而不是悄悄允许——悄悄允许会让
   "依赖写错"表现成"计划能推进但顺序全乱"，没有任何错误可看。
4. **没有计划时零注入**：`context` 检查点空计划直接 `pass`，不占 token。
5. 组件 83KB，零 `wasi:` import；三个工具名带点（`plan.create`），由 provider
   的 `sanitize_tool_name` 在发送时转成 `plan_create`、收回时按映射还原，
   内核与组件都不需要知道这个转换。


#### 组件组合：`guard` + `todo` + `plan`（`wpa-core/tests/component_combo.rs`）

单组件各自能跑，不等于组合起来还对。这一组盯的是**接缝**，四条都不会被单组件测试覆盖：

| 接缝 | 断言 | 结论 |
|---|---|---|
| `context` 多条 `modify` | `context_notes_from_three_components_are_chained_in_priority_order` | 按 `hook-priority` 升序链式注入（todo 5 → plan 6 → guard 10），互不覆盖；三条注记同时出现在系统提示词里 |
| `before-tool` 的 `deny` 覆盖面 | `guard_denies_component_tool_and_its_state_stays_clean` | deny 同样管到**组件工具**（`plan.create` 被拦），且拒绝发生在组件写状态之前，事后 `plan.view` 为空 |
| `turn-end` 多条 `follow-up` | `follow_ups_from_todo_and_guard_both_reach_next_turn` | 两条各自成为独立 user 消息，顺序仍按优先级（todo 的催办在前、guard 的收尾在后） |
| 状态隔离 | `plan_progress_does_not_clobber_todo_state` | 两个组件各存各的键；`plan.update` 推进到 1/2 后，待办仍完整出现在下一回合 |

组合轮发现的一处可用性缺陷：`guard` 的拒绝文案原来只说"拒绝破坏性命令（工具 X）"，
模型与用户都看不出是哪段参数触发。现改为**只回报命中的关键字**（`rm -rf` / `format c:`），
不回显整段 payload——拒绝原因要能定位，但把参数原文抄进 UI 与审计等于泄密。

#### 宿主缺陷（`todo` 轮发现）

1. **`call()` 路径不刷回合号**：`emit()` 会 `begin_turn(ev.turn, ...)`，但工具调用走 `call(id, req)`，签名里没有回合号。结果是组件在工具里读 `turn-context` 拿到**上一回合的号或 0**——依赖回合号做增量状态的组件会静默算错。修法：宿主新增 `turn: RwLock<u64>` 与 `begin_turn(turn, scope, denied)`，`call()` 进入前刷新；`ComponentTool` 改调 `begin_turn` 而非 `set_scope`。
2. **存储格式 ≠ 参数格式**：组件自己写的 kv 是裸数组，工具参数是 `{"items": [...]}`。第一版用同一个解析函数读两者，表现是"写入成功、读回全空、不报错"。组件侧已拆成 `parse_items` / `parse_stored`，并加"写后回读"不变量。

#### 业务错误：给人话，不给变体名（`host.rs::render_*_error`）

组件返回的 `tool-error` 原本以 Debug 形式回传，模型看到的是
`组件调用失败：InvalidArgs("status 只能是 todo/doing/done/blocked")`——
中文原因能读，但外面裹着 Rust 变体名，UI 与审计里也照抄进日志。现在统一渲染：

| WIT 变体 | 回传文本 |
|---|---|
| `invalid-args(m)` | `参数错误：{m}` |
| `permission-denied(m)` | `权限不足：{m}` |
| `timeout` | `组件内部超时，未在时限内返回` |
| `runtime(m)` | `组件运行失败：{m}` |

两个实现要点：

1. **措辞只有一份**：三套 world 生成的类型名义不同，先把变体折叠成宿主自己的
   `ErrorKind`，文案只在 `render()` 里写一次。不能用宏直接匹配三种类型——
   枚举变体的限定路径模式 `<T>::V` 在 stable Rust 上仍不可用（issue #86935）。
2. **`wpa-core` 不再二次包壳**：`HostError::Call` 已经是人话，`ComponentTool`
   只补组件名前缀（`` `core.plan` 参数错误：… ``），否则会出现
   "组件 `x` 调用失败：组件调用失败：…" 这种像两次故障的句子。

断言：`host.rs::business_errors_are_rendered_as_readable_text`（四个变体 + 三套 world
措辞一致）、`e2e_component.rs`（不再出现 `InvalidArgs`）、
`component_plan.rs::invalid_status_error_is_readable_for_the_model`（端到端到模型可见的 tool 消息）。

#### 出站能力：接真实服务，但默认一个字节都出不去

三道闸门此前只有默认拒绝（`NoServices`）。本轮把它们接上真实实现，**默认姿态不变**：

| 闸门 | 实现位置 | 默认值 |
|---|---|---|
| `tools.invoke` | `wpa-core::services::RegistryServices` | 允许清单为空 ⇒ 一个工具都调不动；风险上限 `Low` |
| `http` | `wpa-engine::wasm_services::EgressServices` | scheme 只给 `https`、方法只给 `GET/HEAD`、主机白名单为空 |
| `process` | 同上 | 可执行文件白名单为空 |

三个设计决定值得记住：

1. **契约改了一处**：`ComponentServices::invoke(component, tool, args)` →
   `invoke(InvokeCtx)`，多带 `workspace_root / read_only / turn / scope / denylist`。
   少了这些，组件回调 `read` 时只能拿到"没有工作区"的上下文——路径校验必然全拒，
   或者更糟：某天有人给它配了个默认根。上下文由宿主填，来源是内核的
   `begin_call(CallScope)`，组件伪造不了。
2. **回调不走审批，走策略**：`tools.invoke` 是从同步入口进来的（宿主正持着组件
   Store 的锁），要在里面等用户点审批就只能 `block_on` 一个"等人"的 future——
   用户不点就永久挂住，取消也送不进来。所以组件能调什么由 `InvokePolicy`
   在装配期定死，且 `list-tools` 与 `invoke` 用**同一份过滤结果**（看得见 = 调得动）。
3. **错误分成三类**：`ServiceError::{Denied, InvalidArgs, Failed}` 分别映射到
   `permission-denied / invalid-args / runtime`。合并成一个字符串会让"策略拒绝"
   看起来像"网络故障"，组件和模型就会反复重试一个永远不可能成功的调用。

两个必须写明的限制：**不做 DNS 重绑定防护**（私有网段按字符串判定，解析结果不复查），
**端口不单独授权**（按主机名匹配）。要根治得换自定义 resolver，本轮不做，
理由写在 `wasm_services.rs` 文件头。

断言：`wasm_services.rs` 13 项（策略纯函数 + 装配默认全拒）、
`tests/egress.rs` 7 项（**真 socket / 真进程**：白名单命中拿到 200、未命中零连接、
响应体截断、方法越权拒绝、进程超时被杀）、
`component_backflow.rs` 3 项（组件经真实宿主回调到真实工具表，上下文里的回合号与
工作区根来自内核）。

#### P4 首步：组件目录装进产品入口

在这之前，"组件能力"只在测试里成立：产品路径没有一处会去扫 `components/`。
本轮把它接到装配层，并留下一个不依赖模型的自检入口。

| 落点 | 作用 |
|---|---|
| `[components]` 配置分区 | `enabled` / `dir` / `kv_dir` / `fs_roots` / `http_hosts` / `http_methods` / `exec_programs` / `invoke_allow`；全部登记进设置卡片（安全页「WASM 组件」），读写走同一套 `get_field`/`set_field` |
| `minimal::load_components` | 扫目录 → 解析清单 → 装载 → 产出 `(host, loaded, warnings)`；**不碰 Agent**，因此不依赖 LLM provider |
| `minimal::install_components` | 把上面结果装进已注册内置工具的 Agent：`set_host` + `add_component_tools` |
| `windpencilagent-cli components` | 产品可达的自检入口：打印目录、组件、工具面与四条出站白名单；不跑模型 |

三条不可调换的顺序：

1. **先内置工具、后组件**：反过来时组件回调 `read` 会得到"工具不存在"，
   看起来像组件写错了。
2. **先 `set_host`、后 `add_component_tools`**：后者要读 `self.host`。
3. **白名单是覆盖式**：`http_methods` 写什么就是什么，清空 = 一个方法都不许，
   不会悄悄回落到默认值。

#### 本轮修掉的两个产品级缺陷

1. **清单只扫顶层**：`wasm-tools component new` 产出的组件把原 core module（清单
   custom section 在这里）包进 `module` section，顶层没有 custom section。
   旧实现只扫顶层 ⇒ 所有按标准流程构建的组件都被判"没写清单"。现在
   `read_manifest` 会递归进内嵌 module / component，并用 section 的字节切片重新解析
   （不能复用 payload 里的 parser：它的偏移是整份文件的绝对位置）。
   同时补了 `attach_manifest`，给"外部产物 + 打包补清单"留一条正式通道，
   已有清单时拒绝重复写入。
2. **session 状态不落盘**：`standard` world 只有 `session` 接口，其 `set` 此前只写内存
   ——同一进程内跨回合都对，**一重启全丢**，且没有任何报错。现在 `session_set`
   与 full world 的 `kv.set` 走同一条 `kv_persist`；`set` 在 WIT 里没有错误通道，
   落盘失败只能记审计，这一点写在代码注释里。

#### P4 第二步之一：会话外壳五件套

切换 UI 会话链路前，内核必须补的不是"工具"，而是**会话外壳**——它们都涉及主循环
或事件语义，组件替不了。逐条判定见 `docs/会话链路迁移对照-P4第二步.md`（26 项能力）。

本轮先做掉其中五件（`wpa-core/tests/shell.rs` 6 项断言）：

| 能力 | 落点 | 关键决定 |
|---|---|---|
| 提示词注入 | `with_persona` / `with_prompt_sections` | 顺序 = persona → 骨架 → 注入段 → 工具表；内核不排序，顺序由装配层定（内核不知道哪段是红线） |
| 占用估算 | `context_tokens()` | 与旧口径一致（中文 2、ASCII 1/4）。与 `usage` 严格分开：一个是"占用"，一个是"花费" |
| 会话快照 | `snapshot` / `export_session` / `restore_session` | 内核只管形状；恢复是**整体替换**，且校验孤立 tool 消息（provider 唯一会直接 400 的形状错误） |
| 流式增量 | `AgentEvent::AssistantDelta` | provider 侧 `as_streamer()` 一直存在但从未被调用；增量与最终文本**都发**，前端收到最终文本应替换而非追加 |
| 推理展示 | `AgentEvent::Reasoning` | 只展示、不回注历史（回注会让模型复述自己的草稿，且各家格式不兼容） |

一个刻意的边界：**内核不落盘**。`export_session()` 只给 JSON 文本，写到哪、什么时候清，
由装配层决定；内核一旦认识"会话目录"，就又要为一个产品形态背一份 IO 逻辑。

#### 测试规模

`wasm-host` 67（51 lib + 16 e2e）+ `wpa-api` 30 + `wpa-core` 81
（24 lib + 8 baseline + 9 react + 14 tools + 5 todo + 8 plan + 4 combo + 3 backflow + 6 shell）
+ `wpa-engine` 本轮相关 26（13 策略/装配 + 7 出站 e2e + 6 组件装配 e2e）
= **204 项**通过（本轮新增 10 项：4 项 token 估算 + 6 项会话外壳）。
（`wpa-engine` 的旧模块单测 103 项、其中 30 项在本机沙箱内失败：它们写 `%APPDATA%`
下的配置目录被拒（os error 5），与本轮改动无关，属于既有环境问题。）


