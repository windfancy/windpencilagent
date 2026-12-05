# 方案 v2：界面全量接线 + 插件契约统一到 wt

> 状态：**执行中**（2026-12-05 决策已定，见 §8）。
> 进度：**全部完成**。R1 ✅（动作路由器）· R2 ✅（组件管理页）· R3 ✅（契约切 wt@1.0.0）
> · R4 ✅（host.call P1：tcp/tcp_batch/udp/dns/dns_query/tls_cert）
> · R5 ✅（host.call P2：session_* / tcp_open·step·close / job_* / wordlist_* /
> listener_* / tls_identity_*，含 P0 剩余 http_batch / raw_* / kb_search）
> · R6 ✅（TUI 复用路由器，随 R1 完成）。每批开工前整包备份源码。
> 依据：对 `crates/wpa-desktop` / `wpa-tui` / `wpa-engine` / `wasm-host` / `wit/` /
> `components-src/` 与 `d:/github/Wind-Pi`、`d:/github/windtoolkit-wit` 的逐文件核对。
>
> 本轮已确认的四项决策：**契约全面改用 wt** · **能力页重做为组件管理页** ·
> **技能页收敛到组件页** · **host.call 全量 P0~P2**。

---

## 0. 一页看懂

| 批 | 内容 | 结果 |
|---|---|---|
| R1–R2 | 动作路由器下沉 + 58 动作全接 + 能力页改组件管理页 + 技能页收敛 | 界面上没有一个点了没反应的按钮 |
| R3 | 契约统一到 `wt@1.1`（WASI shim + host.call P0 + 4 个内置组件重写） | windtoolkit 14 组件 / 73 工具可装进来，wpa@1.4 删除 |
| R4–R5 | host.call P1（tcp/udp/dns/tls）+ P2（session/job/wordlist/listener） | 安全域组件全部可跑 |
| R6 | TUI 复用同一路由器 + 全量验收 | 两个前端同动作同结果 |

两件事的技术核心各一句话：

- **界面**：58 个动作的语义现在散在 `wpa-desktop/src/engine_thread.rs::page_action`
  （TUI 另有 5 个），**下沉到 `wpa-engine` 一个路由器**，用表驱动测试把"登记了没实现"
  变成 CI 红。
- **契约**：`wasm-host` 只保留 **wt 一套 ABI**（`host.call` 单一网关 + `describe()` 清单
  + capabilities 权限），`wpa@1.4` 的 6 个具名能力接口整体删除；页面声明与事件钩子
  作为 **wt@1.1 的可选导出**保留（理由见 §3.1，这是与"全面改用 wt"唯一的解释分歧点）。

---

## 1. 现状盘点（实测）

### 1.1 动作：登记 58，桌面未接线 10

`wpa-engine/src/pages.rs:52` 的 `ACTIONS` 与
`wpa-desktop/src/engine_thread.rs::page_action` 逐条比对：

| 未接线动作 | 谁在声明 | 现在点下去 |
|---|---|---|
| `skill.import` | **`core.skill` 组件页级动作** | toast「尚未接线」 |
| `skill.toggle` | **`core.skill` 组件行内动作** | toast「尚未接线」 |
| `components.rescan` / `components.open-dir` | **组件页页级动作** | toast「尚未接线」 |
| `components.disable` | **组件页行内动作** | toast「尚未接线」 |
| `memory.load` · `skill.remove` · `domain.toggle-component` · `domain.toggle-skill` · `components.reset-breaker` | 无页面声明（遗留） | — |

即：**出厂自带的两页（技能、组件与能力）各有一个死按钮组**。

### 1.2 能力页（手写约 500 行）整页失效

- 8 类操作（`enable/disable/install/uninstall/move:/group-on/group-off`）全部走
  `reg-op` → `Cmd::RegOp { id, op: _ }`，**`op` 被丢弃**（`engine_thread.rs:1626`）。
- 页面卖的"组 / 注册表 / 装配报告"概念在 0.1.6 已删除（一个 `.wasm` 一个组件），
  `Snapshot.reg_groups/reg_entries` 是现编的（每组 `source="wasm 组件"`、
  每行 `enabled=true, installed=true`）。
- 「扫描发现」等同 `rebuild()`，`ab-scan-note/detail` 从不赋值 → 假按钮。

### 1.3 技能页：两条页、三套状态

- 手写 `SkillPage`（nav 12）与 `core.skill` 声明的 `core.skill.list`（order 60）
  并存，组件页在桌面**不可达**。
- 手写页「安装」→ `skill_op("install")` 直接返回错误文案，是死路。
- `describe_skill` 从不设置 `sk_has_assets` → 「带资源文件」永不显示。

### 1.4 三个"接了但假"

| 位置 | 现在 | 应然 |
|---|---|---|
| `Cmd::TestModel` | 只回显 `base_url` | 真发一次最小请求（5s），结果进轨迹 |
| `Cmd::ScanPlugins` | 等于 `rebuild()` | 真扫目录（含 `*.wasm.disabled`）+ 清单校验，结论写回 |
| `Cmd::ResetGroupBreakers` | 「重启即复位」 | `wasm-host` 有运行时熔断表但无 reset API，需补 |

### 1.5 TUI：58 个动作只实现 5 个

`tui.rs::dispatch` 只认 `todo.toggle/todo.remove/skill.toggle/domain.activate/
session.open/session.delete`，其余一律「该终端未实现」。

### 1.6 两套契约的差距

| 维度 | `wpa@1.4.0`（现有） | `wt@1.0.0`（Wind-pi） |
|---|---|---|
| world | base / standard / full | compute-plugin / plugin |
| 能力面 | 6 个具名接口（log/kv/http/filesystem/process/tools + session） | 1 个 `host.call(method, payload)`，40 方法 |
| 清单 | custom section `wpa.manifest`（不实例化） | 实例化后 `describe()` 探测 |
| 页面声明 | 有（`ui`，full 专属） | 无 |
| 事件钩子 | 有（`hooks`，standard 起） | 无 |
| 实例 | 单实例 + trap 重建 | 实例池（stateful 固定 1） |
| 已落地 | 4 组件 / 8 工具 | 14 组件 / 73 工具 |

wt 组件实测导入面只有 `wasi:cli/*`、`wasi:clocks/*`、`wasi:io/{error,poll,streams}`、
`wasi:random/insecure-seed` —— **没有 `wasi:filesystem`，没有 `wasi:sockets`**。
所以"不链 WASI 文件/套接字"这条安全底线可以守住，只需一份最小 shim（约 350 行）。

---

## 2. A 方案：界面全量接线

### A1 动作路由器下沉到引擎（新 `crates/wpa-engine/src/actions.rs`）

```rust
pub struct ActionCtx<'a> {
    pub cfg: &'a mut AppConfig,
    pub cfg_path: &'a Path,
    pub page: &'a str,
    pub drafts: &'a mut BTreeMap<String, String>,
    pub sel: &'a mut Selection,
}

pub enum Effect {
    Say(String),                                  // toast / TUI status
    Tool { name: String, args: serde_json::Value },// 组件写操作一律走工具
    Open(PathBuf),                                // 打开目录
    PickFile { key: String, filter: &'static str },// 前端弹选择器
    Refresh(Refresh),                             // Snapshot | Rebuild
}

pub fn route(action: &str, key: &str, ctx: &mut ActionCtx)
    -> Result<Vec<Effect>, ActionError>;
```

- 前端只剩三件事：翻译 `Effect` 成 UI 副作用、执行 `Tool`、重下页面。
- 桌面与 TUI 走**同一个** `route`，行为不会两套。
- **防回归测试**（`wpa-engine/tests/actions.rs`）：
  1. 遍历 `ACTIONS`，每条都必须 `Ok` 或业务性失败，不得 `Unimplemented`；
  2. 反向：`route` 里出现的动作必须在 `ACTIONS` 里。

### A2 补齐 10 个动作

| 动作 | 行为 | 落点 |
|---|---|---|
| `skill.toggle` | `data/skills/<n>` ⇄ `<n>.disabled` | `engine::skills::toggle` |
| `skill.import` | 选择器 → zip 解包 / 单 `.md` 拷入 | `engine::skills::import` |
| `skill.remove` | 移入 `data/skills/_removed/`（可逆） | `engine::skills::remove` |
| `memory.load` | `memory.list` 结果灌进上下文注记 | 工具调用 |
| `domain.toggle-component` / `-skill` | 草稿合并写回 `domain.toml` | 已有 `draft_toggles` |
| `components.rescan` | 真扫 + 清单校验，写回结论 | `engine::components_admin::scan` |
| `components.open-dir` | 打开组件目录 | 前端 |
| `components.disable` / `enable` | `x.wasm` ⇄ `x.wasm.disabled` + Rebuild | `components_admin` |
| `components.reset-breaker` | `ComponentHost::reset_breaker(id)`（新增 API） | `wasm-host` |

### A3 能力页 → 组件管理页（改用通用渲染器）

- 行 = 一个 `.wasm`（含 `.disabled` 与损坏项），列：组件 / 世界 / 能力 / 工具 / 页面 / 状态。
- 动作：`components.enable · disable · install · uninstall · reset-breaker · rescan ·
  open-dir`。`install` = 选 `.wasm` 拷进目录（TUI 无对话框 → 提示用 `--components`）。
  `uninstall` = 移入 `components/_removed/`，不直接删。
- 删除：`app.slint::AbilityPage`（约 500 行）、`reg-*/ab-*` 属性、
  `Cmd::RegOp/ResetGroupBreakers`、`Snapshot.reg_groups/reg_entries/isolated/missing_impls`、
  `pages.rs` 里对应的假数据。
- 理由：组/注册表概念已不存在，硬接等于复活死概念；改成组件管理既符合"一个 wasm
  一个组件"，也是 R3 之后 wt 组件的展示位。

### A4 技能页收敛

导航「技能」指向 `core.skill.list`，删手写 `SkillPage`（约 250 行）与
`skill-pick/op/remove/import/open-dir` 五条回调链；`skill.*` 三个动作由 A2 落地。
**代价**：丢详情面板（触发场景全文、目录路径、资源文件提示）；表格保留
名字 / 触发场景 / 正文规模三列，目录路径改由行内 `skill.detail` 弹浮层（桌面）。
此代价成立的前提是组件页仍然存在 —— 见 §3.1。

### A5 两个假实现补真

- `Cmd::TestModel`：按档案发一次最小请求（OpenAI 兼容 `GET /models`，Anthropic
  用最小 `messages`），5s 超时，结果进轨迹 + toast，**不打印 key**。
- `Cmd::ScanPlugins`：真扫，产出 `{已装载, 已停用, 损坏+原因}` 三段结论。

### A6 TUI 复用路由器

`tui.rs::dispatch` 改为调 `actions::route`；动作覆盖 5 → 58（无对话框的全可用）。

### A7 验收

1. `cargo test -p wpa-engine actions` 58 条全覆盖；
2. `cargo test --workspace` 全绿，`clippy --workspace --all-targets` 无新增；
3. 手工逐页逐按钮（桌面 + TUI 各一遍），无「尚未接线」；
4. `windpencilagent-tui.exe ui-views` 仍 12 页且无被拒声明。

---

## 3. B 方案：契约统一到 wt（单 ABI）

### 3.1 目标契约：`windtoolkit:wt@1.1.0`

`wt@1.1 = wt@1.0 + 两个可选导出`，**core 的 7 个函数签名一字不动**，因此
windtoolkit 的 14 个组件（按 wt@1.0.0 编译）**零改动可装载**：

```
wit-wt/
  types.wit    ← 原样（tool-spec / tool-reply / tool-error / plugin-manifest /
                 prompt-section / risk-tier / host-error）
  core.wit     ← 原样（describe/tools/risk-for/call/prompt-sections/settings/shutdown）
  host.wit     ← 原样（log + call(method, payload)）
  ui.wit       ← 新增：从 wpa 的 ui 迁入，field/field-kind 定义在本接口内
  hooks.wit    ← 新增：从 wpa 的 hooks 迁入（七种裁决不变）
  worlds.wit   ← compute-plugin / plugin / plugin-ui / plugin-hooks / plugin-full
```

**为什么必须留 ui / hooks**（与"全面改用 wt"的唯一解释分歧，需你点头）：
`ui` 是任务板、记忆、技能三页的**唯一数据来源**；`hooks` 是内核
`Hooks` 注入点的唯一实现方（4 个内置组件都实现了它）。若严格按 wt@1.0 一刀切，
这三页要改成宿主写死并直接读组件存储 —— 既与"技能页收敛到组件页"矛盾，也破坏
"宿主不碰组件存储"这条既有边界。可选导出是**纯增量**，windtoolkit 组件不受影响。

### 3.2 能力面 = 一张方法表（43 个）

wt 原 40 个方法 + 3 个新增（组件要写文件与列 kv，wt 只有只读方法）：

| 批 | 方法 | 能跑起来的组件 |
|---|---|---|
| P0 | `http` `http_batch` `fs_list` `fs_read` `fs_write*` `kv_get` `kv_put` `kv_list*` `kv_delete*` `raw_store` `raw_store_bytes` `raw_stat` `audit` `sysinfo` `kb_search` | crypto / payload / scan-code / cve / tmpl（离线部分） |
| P1 | `tcp` `tcp_batch` `udp` `dns` `dns_query` `tls_cert` | scan-web / recon / pwd / auth |
| P2 | `session_*` `tcp_open/step/close` `job_*` `wordlist_*` `listener_*` `tls_identity_*` | web / enum / oob / transfer |

`*` = 本方案新增（方法集演进不需改 WIT，这是 host.call 设计的直接收益）。
宿主侧只做三件事：方法名 → 所需能力（静态表，属契约）、能力是否在
`describe().capabilities` ∩ 配置白名单内、审计一行；实现由 `wpa-engine` 注入。

### 3.3 清单与权限

- 清单：打包时烧入 custom section `wt.manifest`（**不实例化就能问"装了什么"**，
  保住现有优势）；第三方裸组件无此段则探测 `describe()`，探测跑在 fuel + epoch 2s 下，
  超时判坏组件并记原因。
- 权限：`capabilities` ∩ `[components] allow_caps` ∩ 既有
  `fs_roots/http_hosts/http_methods/exec_programs/invoke_allow`，三层任一为空即拒。
- 风险：`risk-for(tool, args)` 进现有审批链，与内置工具同一条路。

### 3.4 最小 WASI shim

clocks（monotonic/wall）、`io/poll`、`random/insecure-seed` 真实现；
`cli/{stdin,stdout,stderr,terminal-*,environment,exit}` 为桩，**environment 返回空表**
（组件读不到宿主环境变量，API key 无从泄漏，写成测试）。
**仍然不链 `wasi:filesystem` / `wasi:sockets`**：文件与网络只能走 `host.call`，
由宿主逐次做路径规范化与前缀校验。

### 3.5 四个内置组件重写

core 接口与业务逻辑不动，只把能力调用从具名接口换成 `host.call`：

| 组件 | 原能力 | 新方法 | 保留导出 |
|---|---|---|---|
| `core.todo` | `kv` | `kv_get/kv_put/kv_list/kv_delete` | ui（任务板）+ hooks |
| `core.memory` | `kv` + `filesystem` | `kv_*` + `fs_read/fs_write` | ui（记忆）+ hooks |
| `core.skill` | `filesystem` | `fs_list/fs_read/fs_write` | ui（技能）+ hooks |
| `core.knowledge` | `filesystem` | `fs_list/fs_read` | hooks |

`settings()` 维持 wt 的 JSON 字符串（改签名会让 14 个外部组件失效），
JSON 结构写进文档并由宿主 serde 解析，非法结构降级为"无配置"并记警告。

### 3.6 删除清单（wpa@1.4 退场）

`wit/`（wpa 包 6 个文件）· `wasm-host` 的 wpa bindgen 与 `Instance::Base/Standard/Full`
三套分支 · `ABI_VERSION` / `SUPPORTED_ABI_PREFIX` / `wpa.manifest` 段名 ·
`components-src` 4 个组件的 `wit_bindgen::generate!` world 引用 ·
`pack` 子命令的 `--sandbox base|standard|full` 参数（改 `--caps` + `--sandbox`）·
`tests/fixtures/*.wasm`（需按新契约重编）· README / `docs/plugin-dev.md` 相关章节。
**版本升 0.2.0**（破坏性：旧 `.wasm` 全部作废需重编）。

### 3.7 验收

1. `windtoolkit-wit/dist/components/*.wasm` 14 个拷进 `components/`，
   `windpencilagent-tui.exe components` 打印 14 组件 / 73 工具，无坏组件；
2. `wt.crypto` 的 `hash.identify` 真跑通（compute，无网络）；
3. `wt.scan-web` 对本地 `http://127.0.0.1:PORT` 跑通（P0 + 回环 scope）；
4. 越权：未开 `allow_hosts` → `permission-denied`；开了但方法不在白名单 → 也拒；
5. 环境隔离：组件内 `get_environment()` 必须为空；
6. 4 个内置组件重编后：任务板/记忆/技能三页照常渲染，工具面 8 个不变。

---

## 4. 非目标

- 不实现 pi 的 TypeScript 扩展、不执行任意原生代码；
- 不链 `wasmtime-wasi`，不放宽 `wasi:filesystem` / `wasi:sockets`；
- 不做远程组件市场（安装 = 本地选文件或拷目录）；
- 不复活"组 / 注册表"概念；
- 不做实例池（先单实例，实测有并发瓶颈再加，避免 stateful 一致性风险）。

---

## 5. 关键接口变更汇总

| 位置 | 变更 |
|---|---|
| `wpa-engine::actions`（新） | `route` + `Effect` + 表驱动测试 |
| `wpa-engine::components_admin`（新） | `scan/enable/disable/install/uninstall` |
| `wpa-engine::skills`（新） | `toggle/import/remove/detail` |
| `wasm-host` | 删 wpa ABI，加 wt ABI + WASI shim + `HostCall` trait + `reset_breaker` |
| `wpa-engine::wasm_services` | 实现 43 个 `host.call` 方法（P0/P1/P2） |
| `AppConfig` | `[components] allow_caps`、`[components.net]`、`[[components.limit]]` |
| `Snapshot` | 删 `reg_*`/`isolated`/`missing_impls`，加组件明细（world/caps/status） |
| `wit/` → `wit-wt/` + `wit-wasi/` | 契约换包名，加 ui/hooks 与三个新 world |
| 版本 | `0.1.6` → `0.2.0` |

---

## 6. 分批与顺序

| 批 | 范围 | 产出 |
|---|---|---|
| R1 | A1 + A2 | 58 动作全接线 + 表驱动测试；桌面/TUI 一致 |
| R2 | A3 + A4 + A5 | 组件管理页（删 ~500 行 slint）；技能页收敛；测试模型/扫描/熔断补真 |
| R3 | 契约骨架：wit-wt/wit-wasi + WASI shim + host.call P0 + 4 组件重写 + 删 wpa@1.4 | wt 组件可装，compute 类跑通，内置 4 组件照常工作 |
| R4 | host.call P1（tcp/udp/dns/tls） | 网络类组件跑通 |
| R5 | host.call P2（session/job/wordlist/listener）+ 配置卡片 | 有状态组件跑通 |
| R6 | A6 + 全量验收 | TUI 复用路由器；验收清单全绿 |

每批开工前：整包备份上一轮源码（不含 `target`），命名 `Windpencilagent_<日期>_R<n>`。
R3 是唯一破坏性批次，单独一次提交、单独一次验收，便于回退。

---

## 7. 风险与对策

| 风险 | 对策 |
|---|---|
| 契约一次性切换，面大 | R3 单批单提交；先跑通 4 个内置组件 + 1 个外部组件（wt.crypto）再删 wpa ABI |
| `host.call` 参数是 JSON 字符串，编译期无校验 | 方法表 + 参数 schema 写进 `docs/wt-host-call.md`；宿主 serde 严格校验，错误信息指明缺哪个键 |
| 43 个方法里有 20+ 涉及长连接/句柄 | P2 最后做；句柄带 TTL，进程退出清理 |
| 网络能力是新攻击面 | 默认全拒；P1 才放开；逐方法 scope + 审批档 + 每次调用审计 |
| 删手写页丢功能 | 逐条对照表随 R2 提交；详情面板用 `skill.detail` 浮层补回 |
| 动作路由器改动面大 | 先落路由 + 测试（不动 UI），再逐页切；每批 `cargo test --workspace` |

---

## 8. 已确认的决策（2026-12-05）

1. **wt@1.1 的 ui / hooks 可选导出**：**认可**。core 的 7 个函数签名不动，
   windtoolkit 的 14 个组件零改动可装载；任务板 / 记忆 / 技能三页继续由组件声明。
2. **破坏性口径**：**一次切**。外部生态（windtoolkit-wit 的 `dist/components/*.wasm`）
   已按 wt 编译好，切宿主即可用，不需要双轨过渡；本仓 4 个内置组件按 wt@1.1 重写重编，
   旧 `wpa@1.4` 的 `.wasm` 全部作废，版本升 `0.2.0`。

> 唯一仍需留意的是：R3 之前 `components/` 里那 4 个 wpa 组件会被新宿主拒绝装载，
> 所以 R3 必须"宿主切换 + 4 组件重编"在同一次提交里完成，不能只切一半。
