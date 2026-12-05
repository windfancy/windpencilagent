<div align="center">
<h1>windpencilagent</h1>
<p><strong>一个不含业务语义的通用智能体基座</strong></p>
<p>装上模型就能对话、能用工具；换一份领域描述就换一种工作方式；<br>
专业能力以 wasm 组件外挂，基座本身不认识任何行业词汇。</p>
<p>
<a href="https://www.rust-lang.org"><img src="https://img.shields.io/badge/rust-1.92%2B-orange.svg" alt="Rust"></a>
<img src="https://img.shields.io/badge/platform-Windows-0078D6.svg" alt="Windows">
<a href="LICENSE"><img src="https://img.shields.io/badge/license-Apache%202.0-blue.svg" alt="License"></a>
</p>
<p>Apache License 2.0 · 可商用、可修改、可再分发 · 见 <a href="LICENSE">LICENSE</a></p>
</div>

---

## 这是什么

不是又一个聊天客户端，而是一个**可装配的智能体底座**。四件事各自独立演进：

| 层 | 内容 | 换掉它意味着 |
|---|---|---|
| 模型层 | OpenAI 兼容 / Anthropic / Gemini 三条原生协议，多档案 + 回退链 | 换厂商不改代码路径 |
| 工具层 | 内核内置 4 个（read / write / edit / bash）+ 条件性的 `use`（转调扩展工具）+ **wasm 组件**注册的工具 | 装卸能力不用重编译主程序 |
| 领域层 | 一份 `domain.toml`：角色 / 工作流程 / 业务红线三段自然语言 | 改文件即改行为 |
| 界面层 | 「页面声明」协议：组件自己声明它要显示的页与数据块 | 加功能页不用改前端 |

边界是硬的：**内核不认 UI 类型，前端不认业务语义**。任何 crate 都不得依赖业务 crate；
专业能力只能以 wasm 组件或领域私有外部资源的形式装进来。

---

## 架构

```
            ┌───────────────────────────────────────────────┐
            │  前端（二选一，互不依赖）                      │
            │  wpa-desktop（Slint GUI）  wpa-tui（ratatui）  │
            └───────────────┬───────────────────────────────┘
                            │ 只吃 Vec<PageSpec>，只回宿主动作
            ┌───────────────▼───────────────────────────────┐
            │  wpa-ui-model  页面声明的数据契约（7 种块）     │
            └───────────────┬───────────────────────────────┘
            ┌───────────────▼───────────────────────────────┐
            │  wpa-engine   配置 · 装配 · 会话落盘 · 页面装配 │
            └──────┬─────────────────────────┬──────────────┘
                   │                         │
        ┌──────────▼─────────┐   ┌───────────▼──────────────┐
        │ wpa-core（内核）    │   │ wasm-host（组件宿主）    │
        │ 循环 + 内置 4+use   │   │ wt@1.0 · 沙箱 · 钩子      │
        │ 只认 Tool/Hooks/LLM │   │ 燃料 + epoch 超时 + 审计 │
        └──────────┬─────────┘   └───────────┬──────────────┘
                   │                         │
        ┌──────────▼─────────┐   ┌───────────▼──────────────┐
        │ base-llm 三协议     │   │  components/*.wasm       │
        │ base-store sled      │   │  todo · memory · skill   │
        └────────────────────┘   └──────────────────────────┘
```

| crate | 角色 | 不许做什么 |
|---|---|---|
| `wpa-api` | 契约：`Tool` / `Hooks` / `RiskTier` / `Constraint` | 不许出现任何 UI 或业务类型 |
| `wpa-core` | 内核：循环、检查点、内置工具（4 个 + 条件性 `use`） | 不许依赖 wasmtime、不许认识页面 |
| `kern-core` | 底层原语：ScopeGuard 授权范围、通用 ID | 只定义契约，不依赖具体实现 |
| `base-llm` | 三协议客户端 + 回退链 | 不许认识工具与领域 |
| `wasm-host` | 组件宿主（wt 契约）、清单校验、页面块转换 | 不许认识具体组件 |
| `base-store` | sled 封装（kv / 会话 / 索引） | 不许有业务键名 |
| `workspace-core` | 多空间与空间记忆 | 不进内核 |
| `wpa-ui-model` | 页面声明的数据结构（叶子 crate） | 不许依赖 engine |
| `wpa-engine` | 配置解析、装配、落盘、页面装配 | 不许认识 Slint / ratatui |
| `wpa-desktop` / `wpa-tui` | 两个前端 | 不许直读组件私有存储 |

**为什么是两个 exe**：GUI 要背 Slint（约 29 MiB），终端用户不该被拖上；TUI 只依赖
`wpa-engine + wpa-ui-model + ratatui`，其余脚本化子命令也都并进了它。

依赖方向是硬约束：`wpa-api ← wpa-core ← wpa-engine ← 前端`，
`wasm-host` 只向上（engine）暴露组件能力，绝不反向认识前端。

---

## 极简内核

`wpa-core::Agent` 只做三件事：调模型、跑工具、写检查点。

- **内置 4 个工具**：`read` / `write` / `edit`（按片段替换）/ `bash`（默认需审批）；
- **条件性的第 5 个**：`use`——只在领域登记了外部工具时注册，见下一节；
- **三个注入点**：`Tool`、`Hooks`（组件可在事件前后改道）、LLM 网关；
- **零 UI 类型**：内核里搜不到「页」「块」「卡片」任何字样；
- **零 wasmtime**：组件能力由 `wpa-engine` 包一层 `Hooks` 接进来。

这条边界是刻意留的：内核越小，"换个前端"或"换个组件运行时"才越便宜。
删旧内核时逐条对照过行为断言，最终只留下 8 个用例（`crates/wpa-core/tests/baseline.rs`，
取消、缺参、坏参数、未知工具、结果顺序、截断等）——只有判定"必须由内核自己守住"的
才留下，其余按设计外移给了组件。

### 扩展工具：`use`，而不是让模型拼 shell

领域可以在 `domain.toml` 里用 `[[external]]` 登记**只属于自己**的本机程序
（`kind = "exe"`，配 `args` 模板与 `params` 说明）。这类工具**不进直接工具面**，
统一由 `use` 转调：

```json
{"target": "ext.cleaner", "args": {"dir": "D:/tmp", "level": "2"}}
```

为什么不直接让模型写 `bash "C:\Tools\cleaner.exe --dir ..."`：

| 问题 | 拼 shell | `use` |
|---|---|---|
| 路径带空格 | 模型自己猜引号，猜错就"插件没反应" | 参数是独立 argv，不拼字符串 |
| 参数含 `&`/`\|`/`%VAR%` | 被 shell 解释成新命令（注入面） | 原样传给程序 |
| 审批看到什么 | 一条不明所以的命令串 | 目标工具名 + 结构化参数 |
| 风险档 | 一律按 `bash` 的 High | 按该条声明的 `risk` |
| 缺参 | 静默传空值 | 调用前就报缺哪个键 |

只传 `target` 不传 `args` 时，`use` 返回该工具的参数说明——目录里放得下简介，
细节按需取，不占常驻 prompt。

实现边界是硬的：`UseTool` 只在 `wpa-core` 里持有一张 `name → Arc<dyn Tool>` 的表，
不认识"插件"这个词；exe 怎么启动、argv 怎么渲染都在 `wpa-engine`
（`external_tool.rs`），所以 `cargo tree -p wpa-core` 里不会冒出 toml 或 wasmtime。

---

## 组件（wasm）

**一个 `.wasm` = 一个组件**。存在即启用；停用就是改名成 `x.wasm.disabled`
（不引入"组"这层中间概念）。

### 契约：`wt@1.0.0`

组件契约就是 [`windtoolkit-wt`](https://github.com/windfancy/windtoolkit-wit) 的
`wt@1.0.0`——**不是本仓另造的一套**。这样 windtoolkit 的 14 个组件（73 个工具）
按原样编译出来就能装进来，不需要重编、不需要适配层。

```
wit-wt/
  types.wit   工具/结果/错误/清单/风险档
  core.wit    每个组件都要实现的 7 个函数
  host.wit    宿主能力：log + call(method, payload)
  ui.wit      ★ 本仓增量：页面声明（可选导出）
  hooks.wit   ★ 本仓增量：事件钩子（可选导出）
  worlds.wit  compute-plugin / plugin / plugin-ui / plugin-full
```

★ 两个接口是**纯增量**：既有 `core` / `host` / `types` 一字未动，包版本仍是
`wt@1.0.0`。所以"带页面的组件"和"第三方纯工具组件"能同时存在：

| world | 导出 | 谁能用 |
|---|---|---|
| `compute-plugin` | `core` | 纯计算（不 import host） |
| `plugin` | `core` + import `host` | 第三方工具组件（windtoolkit 的 14 个） |
| `plugin-full` | `core` + `ui` + `hooks` | 有页面、要介入流程的组件 |

装载时**先试 `plugin-full` 再退 `plugin`**：导出多的必须先试，否则带页面的组件
会被当成纯工具装载，页面永远拿不到。

### 清单来自组件自己

`describe()` 返回清单（`id` / `name` / `version` / `abi` / `sandbox` /
`capabilities`）。`sandbox` 四档：`compute` / `network` / `stateful` / `full`。

`pack` 子命令仍可把清单烧进 `wt.manifest` custom section，用途只有一个：
**发现阶段不实例化**也能在组件页里显示停用/损坏组件的名字。没烧也能装——
宿主会退回去问 `describe()`。

### 能力面 = 一张方法表

组件触达外部世界只有 `host.call(method, payload)`，没有第二道门：

| 方法 | 能力 | 说明 |
|---|---|---|
| `kv_get` / `kv_put` / `kv_list` / `kv_delete` | `kv` | 按组件 id 隔离，落 `<data>/components/<id>/kv.json` |
| `fs_read` / `fs_write` / `fs_list` | `fs` | 授权根 + 规范化 + 前缀校验；只读会话拒写 |
| `http` | `http` | 主机/方法白名单、超时与体积上限、不跟重定向 |
| `audit` / `sysinfo` | `audit` / `sysinfo` | 审计落行；sysinfo 不含用户名与环境变量 |

完整方法表（含 P1 网络 / P2 有状态）见 [`docs/wt-host-call.md`](docs/wt-host-call.md)。

**三层闸门**：清单声明的能力 ∩ 用户配置（`[components].grants`）→ 策略
（`FsPolicy` / `HttpPolicy`）→ 审计（事件总线 + 每组件 `audit.jsonl`）。

### 沙箱与出站

白名单在 `config.toml` 的 `[components]` 里，**空 = 全拒**：

```toml
[components]
enabled = true
fs_roots = ["data/knowledge", "data/skills"]  # 组件可读写的文件根

# HTTP 出站（接口调用）
http_hosts = []        # 空 = 全拒
http_methods = ["GET", "HEAD"]

# 网络原语（tcp / udp / dns）—— 与 http 是两个授权面：
# 允许调 https://api.example.com 不等于允许对同一主机扫端口
net_hosts = []         # 空 = 全拒
net_ports = []         # "443" / "1-1024"；空 = 全拒
net_allow_private = false  # 字面量私网/回环地址需要它 + 白名单
dns_resolvers = []     # 空 = 只用系统解析（只给 A/AAAA）
listen_bind = []       # 空 = 只回环；监听是对外开洞，别随手写 0.0.0.0
```

**能力从哪来**：清单声明 + sandbox 档位下限。`network` / `stateful` 组件默认
持有网络能力（真正护栏是 `http_hosts` / `net_hosts` / `net_ports`，空 = 全拒）；
`kv` / `fs` / `store` / `kb` 必须显式声明——那几项碰用户数据。这样 windtoolkit
的组件即使漏声明共享库里的调用，也不会"装上了却调不动"。

**能力面是一张方法表**（`host.call(method, payload)`），P0 本地 / P1 网络原语 /
P2 有状态全部实现：kv、文件、http、raw_store、kb_search、tcp、tcp_batch、udp、
dns、tls_cert、session_*、tcp_open/step/close、job_*、wordlist_*、listener_*、
tls_identity_*。请求/响应形状与策略见 [`docs/wt-host-call.md`](docs/wt-host-call.md)。

另加燃料上限（默认 1e9）与内存上限（128MiB）、每组件断路器。组件出错不拖垮基座：
装载失败只进 `warnings`，坏组件被跳过并在「组件与能力」页点名。

**没有 `process` 能力**：组件不能起进程。要跑外部程序，走领域登记的
`[[external]]` + 内核的 `use` 工具（独立 argv、不经 shell、审批看得到目标）。

### 内建组件

`components/` 出厂四个，装进来就有 8 个工具：

| 组件 | 页面 | 干什么 |
|---|---|---|
| `core.todo` | 任务板 | 模型维护的任务清单，落盘在组件自己的 kv |
| `core.memory` | 记忆 | 长期记忆与当日记录，跨会话留存 |
| `core.skill` | 技能 | 技能的安装状态、触发场景、正文规模 |
| `core.knowledge` | — | 知识条目的检索与引用（无独立页，供工具面使用） |

---

## 界面契约

**12 页 = 宿主 9 + 组件 3**。宿主页由 engine 按配置与状态生成；组件页来自 `views()`。

| order | 页 | 属主 |
|---|---|---|
| 10 | 对话 | 宿主 |
| 20 | 会话 | 宿主 |
| 30 | 任务板 | `core.todo` |
| 40 | 领域 | 宿主 |
| 60 | 技能 | `core.skill` |
| 70 | 记忆 | `core.memory` |
| 80 | 空间 | 宿主 |
| 90 | 组件与能力 | 宿主 |
| 100 / 110 / 120 / 130 | 配置（模型 / 内置能力 / 插件与安全 / 数据与路径） | 宿主 |

组件只声明**数据结构**，不碰像素：`Stats` / `Entries` / `Table` / `Form` / `Text` /
`Facts` / `Board` 七种块。颜色、间距、控件、键盘操作全部由宿主决定。

```rust
// 组件侧（full world），声明一页任务板
View {
    id: "core.todo.tasks",
    title: "任务板",
    order: 30,
    blocks: vec![
        Block::Stats(vec![Stat { label: "未完成", value: "3", hint: "" }]),
        Block::Board(vec![Lane { id: "todo", title: "待办", rows: vec![
            Row { key: "7", cells: vec!["修登录页".into()], actions: vec!["todo.toggle".into()] },
        ]}]),
    ],
}
```

四条硬校验，组件绕不过：

1. 不得占用宿主页 id；
2. 页 id 命名空间必须等于组件 id（`core.todo.*`）；
3. 页 id 不得重复；一个组件最多 8 页；
4. 行内动作必须在宿主白名单里（`pages::ACTIONS`，目前 42 条：会话 / 任务 / 记忆 /
   技能 / 领域 / 空间 / 配置 / 模型 / 组件各一组）。

**动作名属于宿主**。组件引用未登记的名字不会被"猜着执行"，而是被丢弃、该行降级为
不可点——组件无法凭空造出一个宿主不认识的动作。

`ui-views` 子命令把装配结果 + 被拒绝的声明一起打印出来，是改页面后的第一条验收命令。

**实现现状**：两个前端都由 `PageSpec` 驱动（桌面端走
`crates/wpa-desktop/ui/page_renderer.slint`，它只认 `PageSpec`、不知道任何业务）：

| 状态 | 页面 |
|---|---|
| 已由渲染器接管 | 会话、任务板、记忆、技能（组件声明）；领域、空间、组件与能力、模型、配置 4 页（宿主声明） |
| 仍手写 | 只剩对话一页（聊天流：气泡、滚动、输入框） |

**动作只有一份实现**：语义在 `wpa-engine::actions::route`，两个前端只负责把
`Effect` 落地（弹提示 / 开对话框 / 调一次工具 / 重下页面）。
`every_registered_action_is_implemented` 这条测试遍历 `ACTIONS`，登记了不实现就红。

「组件与能力」页是**组件管理页**：一个 `.wasm` 一行，状态分运行中 / 已停用 / 损坏 /
熔断中，动作按状态给（启用·停用·卸载·复位熔断），页级动作是重新扫描 / 打开目录 / 安装。
数据是"文件层面（含 `.wasm.disabled` 与坏清单）+ 装配层面（工具数 / 页面数 / 能力 /
熔断）"的合成——只给装配结果的话，停用的组件会从页面上凭空消失。

编辑型页面（领域/空间/模型/配置）统一是「选中 → 表单预填 → 改草稿 → 提交落盘」：
草稿只进内存，切页/刷新都不丢（`overlay_drafts` 在重下页面时把未提交的输入盖回去），
退出即丢。`cfg-edit` 那种"点一下开关就写盘"的路径已经删除——误点一个沙箱开关就
立即生效，回滚还得再点一次。

领域页的**知识库（`[[kb]]`）与扩展工具（`[[external]]`）可增删**：表格每行带「移除」
（`domain.kb-remove` / `domain.ext-remove`，行实体 = 声明下标），表下各有一张追加表单
（`domain.kb-add` / `domain.ext-add`）——"加一行"用表单提交而不是表格内联编辑，因为
渲染器只有行级动作、没有格内输入框。写回走 `domain::add_kb` / `remove_kb`（读文件 →
改一条 → 整段替换），`domain.toml` 的其它段一字不动。

`[[external]]` 的表单只收路径 / 显示名 / 说明 / 命名空间 / 风险档：`args` / `params` /
`stdin` 是嵌套结构，手写在 `domain.toml` 里更清楚，加完再回本页改风险。组件的多选引用
仍是复选框列表（chip 未做，勾选语义不变）。

任务板与记忆页是"需要输入"的两页：它们的表单带 `submit`（`todo.add` /
`memory.append`），提交走宿主动作路由、最终调用组件自己的工具——宿主全程不解析
组件的存储格式。

---

## 领域

领域 = 一份说明书，读者是大模型。**单文件，不散落**：

```
domains/<id>/
  domain.toml
```

```toml
[domain]
id = "default"
name = "通用对话"
kind = "general"          # general = 软流程 / pack = 专业领域包
description = "..."
persona = '''你是……'''      # 角色（唯一允许写"你是谁"的地方）
workflow = '''## 步骤
1. ……'''                  # 工作范式
constraints = '''- 不要……''' # 业务红线（自然语言，不是可执行规则）

# 工具面来源：组件 id 或内置工具（core）。只做收窄，不是开关。
components = ["core", "core.todo", "core.memory", "core.skill", "core.knowledge"]
skills = []               # 按名字引用的技能（全局安装状态决定是否真的可用）

[tool_filter]
drop = []                 # 从这个领域里摘掉的工具名

[params]
allow_high_risk = true    # High/Critical 工具是否进工具面（每次仍走审批）
max_tool_rounds = 24      # 单轮工具上限；0 = 用全局配置

# [[kb]]                  # 领域私有知识源（可选）
# kind = "file"           # sqlite / vector / csv / file
# location = "kb/manual.txt"
# purpose = "产品手册"
# format = "段落文本"
```

旧文件里的 `groups` 键仍可读（等价于 `components`），保存时会被就地改写成新键名。

三段自然语言拼进 system prompt。领域只做**收窄**，不能凭空造出能力：
工具来不来自组件，技能来不来自全局安装，开关都在别处。

换领域 = 换一套说话方式与工具面，主程序不动。

---

## 配置

`config.toml` 与 exe 同级，与 `components/`、`data/`、`domains/` 放在一起——
整体搬目录即可迁移，不受启动时 CWD 影响。

```toml
[app]
[llm]          # 模型档案 + 回退链
[agent]        # 循环轮数、检查点
[domain]       # 当前领域
[scope]        # 授权范围 / 拒止清单
[run] [sandbox] [net] [logging] [memory]
[components]   # wasm 组件：目录、kv、出站白名单
[engine]
```

界面里每个字段都有一张卡片（`config_schema` 生成），保存时跑同一套 `validate()`；
直接编辑 `config.toml` 是**高级双通道**，改完下一轮生效，不用重启。

---

## 用起来

```bash
# 桌面端（对话、领域、空间、组件管理都在这）
windpencilagent.exe

# 终端界面（不带子命令即进入 TUI）
windpencilagent-tui.exe

# 脚本化动作
windpencilagent-tui.exe init          # 写示例配置 + 数据目录 + 领域模板
windpencilagent-tui.exe check         # 配置自检
windpencilagent-tui.exe components    # 组件装载自检（工具面 / 出站策略）
windpencilagent-tui.exe ui-views      # 页面声明自检（12 页 + 被拒绝的声明）
windpencilagent-tui.exe tools         # 工具面
windpencilagent-tui.exe domain list   # 领域列表
windpencilagent-tui.exe ask "你好"    # 无头单轮（自动化入口）
windpencilagent-tui.exe pack X.wasm --id core.x --sandbox full   # 给裸组件烧清单
```

目录布局（release 包里的形态）：

```
windpencilagent.exe          桌面端
windpencilagent-tui.exe      终端端 + 全部子命令
config.toml                  配置
components/                  wasm 组件
data/                        kv、会话、技能、记忆、知识库
domains/default/domain.toml  领域模板
```

TUI 里：`Tab` / `Shift+Tab` 切页，`↑` `↓` 选行，数字键执行该行动作，
`Ctrl+C` 取消当前回合，`Esc` 清输入。

---

## 构建

```bash
# 两个前端
cargo build --release -p wpa-desktop -p wpa-tui

# 验证
cargo test --workspace
cargo clippy --workspace --all-targets
```

`target/wasm32-wasip2` 目标需要 `rustup target add wasm32-wasip2`。

---

## 写一个组件

组件是**独立工程**，不共享主仓依赖图——可以单独交给第三方编译。

```bash
# 1. 复制一份骨架（core.memory 是最小的 full 组件）
cp -r components-src/memory components-src/mycomp

# 2. 改 Cargo.toml 的 [lib].name，实现 src/lib.rs
# 3. 编译
cd components-src/mycomp
cargo build --target wasm32-wasip2 --release

# 4. 烧入清单，产出可直接放进 components/ 的 wasm
windpencilagent-tui.exe pack target/wasm32-wasip2/release/mycomp.wasm \
  --id core.mycomp --name "我的组件" --sandbox full \
  --out ../../components/core.mycomp.wasm

# 5. 验收：它声明了什么、工具面多了什么
windpencilagent-tui.exe ui-views
windpencilagent-tui.exe components
```

`src/lib.rs` 的骨架：

```rust
wit_bindgen::generate!({
    path: "../../crates/wasm-host/wit-wt",   // 契约就在仓里，不必另装 SDK
    world: "plugin-full",                    // 只要工具就写 plugin
});

// 能力：实现 core::Guest（describe / tools / risk-for / call / prompt-sections / settings）
// 界面：再实现 ui::Guest（views → 若干页 + 数据块）
// 流程：需要时再实现 hooks::Guest（on-event → 七种裁决）
// 外部世界：一律 host::call(method, payload)，没有第二道门
```

三条约定：

- **id 带命名空间**（`core.` / 厂商前缀），页面 id 必须以它开头；
- **工具名全局唯一**，冲突的后来者被跳过并在自检里点名；
- **只声明数据**，不猜主题、不写颜色、不假设控件。

WIT 契约在 [`crates/wasm-host/wit-wt/`](crates/wasm-host/wit-wt)：`worlds.wit`
定三种导出面，`ui.wit` 定页面协议，`core.wit` 定工具与提示词注入，
`host.wit` 定唯一的能力出口。

完整的开发者指南见 [`docs/plugin-dev.md`](docs/plugin-dev.md)：三类插件如何选型、
工具型组件的完整骨架、页面与钩子、`domain.toml` 外部工具、打包验收，以及故障对照表。

---

## 变更记录

### 0.2.0（破坏性：契约切到 wt，旧组件需重编）

**契约统一到 `wt@1.0.0`**（参考 `windtoolkit-wt` / `wind-pi` 的实现）：

- `wit/`（`wpa@1.4` 六个具名能力接口 + 三套 world）整体删除，改为
  `crates/wasm-host/wit-wt/`：`core` / `host` / `types` 原样 vendor，
  增量补 `ui`（页面声明）与 `hooks`（事件钩子）两个可选导出。
- 能力面从"六个接口"收敛成一张 `host.call(method, payload)` 方法表，
  **P0/P1/P2 全部实现**：
  - P0 本地：kv、fs、http、http_batch、raw_store/raw_write/raw_stat、kb_search、audit、sysinfo；
  - P1 网络原语：`tcp` / `tcp_batch` / `udp` / `dns` / `dns_query` / `tls_cert`
    （自己发 DNS 报文；TLS 只取证书不验证，用于资产盘点）；
  - P2 有状态：`session_*`（自管 cookie）、`tcp_open/step/close`（多轮协议）、
    `job_*`（并发 + 限速 + 重试 + 断点续跑）、`wordlist_*`、`listener_*`、
    `tls_identity_*`（PEM 身份，供监听器做 TLS 服务端）。
  句柄有归属校验与 TTL（空闲 10 分钟 / 超 64 个淘汰），组件之间不能互操作句柄。
  详见 [`docs/wt-host-call.md`](docs/wt-host-call.md)。
- 自带最小 WASI 子集（clocks / poll / random 真实现，cli 与 streams 是桩），
  **不链 `wasi:filesystem` / `wasi:sockets`**——组件要文件与网络只能走 `host.call`。
- 4 个内置组件按新契约重写：能力调用改走 `host.call`，页面与钩子导出不变。
- 装配层：`ComponentHost::with_host_call` + `wpa-engine::host_call`（三层闸门：
  声明 → 策略 → 审计）；`ComponentServices` / `ExecPolicy` / `tools.invoke` 一并退场。
- 附带收益：windtoolkit 的 14 个组件（73 个工具）按 wt@1.0.0 编译出来即可装载，
  由 `crates/wasm-host/tests/wt_compute.rs` 用真实组件验证。

**界面全量接线**（同版本内）：

- **动作语义下沉**：`wpa-engine::actions` 成为 58 个界面动作的唯一实现，桌面端与终端端
  共用；终端端动作覆盖从 5 个涨到 58 个（无对话框的动作全部可用）。
- **能力页改成组件管理页**：行 = 一个 `.wasm`，含停用与损坏项；支持启用 / 停用 / 安装
  （先校验清单）/ 卸载（移入 `_removed`）/ 复位熔断 / 重新扫描 / 打开目录。
  删除手写 `AbilityPage`（约 500 行 Slint）与 `Snapshot` 里的 `reg_*` / `cap_groups`
  假数据。
- **技能页收敛到组件页**：导航指向 `core.skill.list`，删掉手写 `SkillPage`（约 250 行）；
  `skill.import` 两段式（先选文件，再以路径重入），`skill.toggle` 走改名，
  `skill.remove` 移入 `data/skills/_removed/`（可逆）。
- **模型「测试」变真**：`llm::probe_model` 真发一次请求（5s 超时），按状态码区分
  连通 / 凭证被拒 / 该厂商无 `/models` 端点 / 连不上。
- **熔断复位变真**：`ComponentHost::reset_breaker` 写审计，不再回"重启即复位"。
- **界面断点清零**：顶部「刷新」此前没有绑定（点了没反应）；`session.export`、
  `memory.load`、`skill.remove` 三个动作有实现却无入口（R2 删手写页时漏的），
  现在分别挂到会话行、记忆页头、技能行。删除类动作（会话/领域/空间/任务/模型）
  加二次确认：桌面端原生确认框（默认焦点在「否」），终端端"再执行一次"。
- **两道守门测试**：`every_registered_action_is_implemented`（登记了要能跑）与
  `every_action_a_page_can_render_is_registered`（页面画出来的必须登记过），
  加上 `component_pages_only_render_registered_actions`（组件页同理），
  正反两个方向都钉住。

### 0.1.6

0.1.5 之后积压的破坏性改动统一收进这个版本（WIT 升到 1.4.0，旧组件需按新契约重编）：

- **`use` 取代"让模型拼 bash"**：`[[external]]` 登记的本机程序只经 `use` 转调，
  参数是独立 argv、不经 shell；只给 `target` 时返回该工具的参数说明
  （`crates/wpa-core/src/tools/use.rs`、`crates/wpa-engine/src/external_tool.rs`）。
- **插件开发指南**：新增 [`docs/plugin-dev.md`](docs/plugin-dev.md)——三类插件选型、
  工具组件骨架、页面与钩子、exe 外部工具、打包验收、16 条故障对照。
- **页面契约升到 `wpa@1.4.0`**：表单带 `submit`、页带页级动作、多行字段；
  旧组件按 1.3.0 编译的需重编。
- **桌面端页面收敛到通用渲染器**：领域、空间两页 + 配置四页（模型 / 内置能力 /
  插件与安全 / 数据与路径），共 6 个页 id 改由 engine 声明，`page_renderer.slint`
  只认 `PageSpec`；`app.slint` 由 4,373 行降到 2,261 行。仍手写：对话、能力、技能。
- **领域页可增删知识库与扩展工具**：行内「移除」+ 表下追加表单，写回只改
  `domain.toml` 的对应段，其余段一字不动。
- **路径字段区分选目录与选文件**：`kind = "dir"` 弹目录对话框，`"path"` 弹文件对话框
  （此前 `dir` 被丢弃，导致"程序路径"选不到 exe）。

---

## 与 0.1.4 及更早版本的区别

- **删除 dll 插件树**（`plugin-*` 三类 dll + 注册表树 + 组概念），能力一律 wasm 组件；
- **删除双内核**（`agent-core::ChatSession`），只剩 `wpa-core::Agent`；
- **删除 `windpencilagent-cli.exe`**，脚本化子命令并入 `windpencilagent-tui.exe`；
- **页面从写死改为声明**：宿主页由 engine 生成，组件页由组件自己声明。

---

## 许可

Apache License 2.0，见 [LICENSE](LICENSE) 与 [NOTICE](NOTICE)。可商用、可修改、可再分发，
需保留版权与许可声明。
