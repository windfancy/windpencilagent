# Skill 技能系统 + 任务看板修复 + AI 生成领域配置改造

> 状态：方案待确认（未编码）
> 范围：三个子系统，分四批（R1–R4）交付
> 真相优先级：源码 > 本文 > README

---

## 0. 目标与边界

| 子系统 | 目标 | 关键约束 |
|---|---|---|
| Skill | 支持导入 Claude 式 `SKILL.md` zip 包，全局装在 `plugins/skills/<name>/`，走注册表安装/启用，领域只做引用 | 与组插件同一套收编链路；技能正文渐进披露，按需 `skill.load` |
| 任务看板 | 运行中实时反映模型进度；用户手建任务能被模型看到；四列语义成立 | 不引入新表结构；不破坏 `replace_agent_todos` 只清 agent 条目的保护 |
| AI 生成 | 按"领域概要"生成差异化的四份文件，而不是又一个通用领域 | 规范固化为 `data/domain_gen/SPEC.md`；不再注入各文件原文 |

**不做的**（明确列出，避免范围蔓延）：

- 不支持 tar/gz/7z，只认 zip。
- 不支持技能包内嵌可执行脚本自动运行（`scripts/` 只作为资源，模型要用得走 `shell.run` 且受审批）。
- 不做技能的版本升级 diff（重复导入同名包：报错并提示先删除）。
- 不改 `blocked_by` 的写入链路（依赖仍只由内部/测试使用，本期不给模型开放）。
- 不做看板拖拽，保持按钮操作。

---

## 1. 现状核实（决定方案的事实）

| # | 事实 | 位置 |
|---|---|---|
| 1 | `zip = 2.2` 已声明但全仓零使用，无解包函数 | `Cargo.toml:75`、`crates/tree-core/Cargo.toml:17` |
| 2 | `skill.load` 工具不存在（catalog 未登记、无实现），但 system prompt 在教模型调用它 | `chat.rs:1731-1733`、`1806` |
| 3 | `SkillNote.body` 无任何消费点，正文永远到不了模型 | `chat.rs:27-35`、grep `.body` 零匹配 |
| 4 | 技能只能来自声明式组的 `[[skill]]`，领域 `DomainMeta` 无技能字段 | `tree-core/group.rs:123-153`、`domain.rs:DomainMeta` |
| 5 | 声明式收编要求 `pnc.tool` 非空，纯技能包会被判 `UnknownKind` | `plugin-host/manifest.rs:258-260` |
| 6 | 看板只在 UI 命令后与整轮结束时刷新，`ToolFinished` 只 push_trace | `engine_thread.rs:1052-1088`、`2730` |
| 7 | 注入只取 `agent_todos()`（owner=="agent"），用户任务模型看不到 | `chat.rs:1661-1662`、`tasks.rs:272-274` |
| 8 | `Cmd::TaskAdd` 写死 `owner="user"`，所以新任务直接落"待办"，"待规划"列恒空 | `engine_thread.rs:2247`、`tasks.rs:106-120` |
| 9 | AI 生成只喂 `domain.toml` 原文；constraints 格式说明写成 `rule/strength/when`，实际是 `text/severity/tools/min_risk/target_contains` | `domain.rs:1148`、`knowledge-core/loader.rs:44-58` |
| 10 | `apply_generated` 的装载校验对后三份空转（`load()` 不加载 constraints） | `domain.rs:406-462`、`1172-1218` |

---

## 2. 设计决策

### D1. 技能是"组内条目"，不是新体系

沿用 `plugins/<组>/<条目>/` 结构，技能组固定为 `skills`：

```
plugins/
  skills/
    PnC.toml                 ← 组清单：[group] id="skills" kind="skills"，首次启动物化
    pdf-extract/
      PnC.toml               ← 导入时自动生成（倒推，不让用户手写）
      SKILL.md               ← Claude 原格式，原样保留
      assets/...             ← 原样保留
```

自动生成的条目清单：

```toml
id = "skills.pdf-extract"
kind = "skills"
name = "pdf-extract"
version = "1.0.0"
description = "<SKILL.md front matter 的 description>"

[[skill]]
name = "pdf-extract"
trigger = "<description 首句，或 front matter 的 when_to_use>"
body_file = "SKILL.md"
keywords = [<从 name 与 description 提取>]
```

理由：`has_binary()` 对 `declarative.is_some()` 直接返回 true（`manifest.rs:168-173`），技能条目不需要 dll 就能过扫描；注册表、安装、启用、组搬迁、`.pending-moves.json` 全部免费复用。

### D2. 收编判定放宽一行

`load_declarative` 目前 `if pnc.tool.is_empty() { return Err(UnknownKind) }`。改为：

```rust
if pnc.tool.is_empty() && pnc.skill.is_empty() {
    return Err(ManifestError::UnknownKind(dir.join("PnC.toml")));
}
```

只放行"声明了 `[[skill]]` 的条目"，`kind` 仍走 `pnc.group_kind()` 校验，未知值照样拒绝。

### D3. 领域引用用新字段 `skills`，语义与 `groups` 严格一致

```toml
[domain]
id = "..."
groups = ["file", "net"]
skills = ["pdf-extract", "threat-intel"]   # 新增；不写 = 不引用任何技能
```

- `Vec<String>` + `#[serde(default)]`，缺失与空数组同义 = **不引用**（与 groups 不写 = 不收窄到该组一致）。
- 收窄链：全局启用技能 → 领域 `skills` → 空间 `w.skills`（已存在，`base.rs:934-939`）→ 本轮阶段。
- 旧领域升级后技能全部不生效——这是刻意的，因为当前技能正文本来就没生效（事实 3），严格语义不造成实际损失。

### D4. skill.load 是智能体层工具

与 `task.todo` / `plan.*` 同层：`catalog::AGENT_TOOLS` 登记、`base.rs` 直接 `kern.register_tool`、不归能力组、不随领域收敛（`base.rs:765-769`、`818-820` 已对新登记的智能体工具自动放行）。

工具契约：

```
skill.load(name: string) → {
  name, path, dir, body, truncated, assets: [文件名...]
}
```

- 不存在时返回可用技能名列表（而不是空错误）。
- body 超 8000 字截断，附 `path`，提示用 `file.read` 读完整内容。
- 风险等级 Low、只读。

### D5. 看板：三个独立修复，不合并

1. **实时刷新**：只重建任务区（四列 + 四计数），不整页 `apply_snapshot`（后者会重置页面其它状态、造成闪烁）。
2. **注入补 user 任务**：单独一段，明确"用户手建、状态由用户维护、你不要改它"。
3. **列语义修正**：`TaskAdd` 改为 `owner=""` → 落"待规划"；点 `→` 进"待办"时 `move_to_col(1)` 自动写 `owner="user"`（现有实现已如此）。

这样四列都有真实含义：待规划（人还没排期）→ 待办（人已排期/模型已认领）→ 进行中 → 已完成。

### D6. AI 生成：注入"规范"而不是"原文"

- 规范固化在 `data/domain_gen/SPEC.md`，首次启动物化，**已存在不覆盖**（用户可改）。
- `gen_prompt` 的 system = 硬规则 + SPEC 全文；user = 概要 + id/name/kind + 保留的 groups。**不再注入 domain.toml 原文**，也不注入另外三份。
- SPEC 里给"字段清单 + 骨架"，但明确"骨架只是字段示意，禁止原样输出示例文字"。
- 生成结果校验从"能装载"升级为"逐文件结构校验"，不合格整体回滚。

---

## 3. 分批计划

### R1 · 止血：技能真正可用 + 看板四修

依赖：无。改动量：约 6 个文件，新增 1 个工具模块。

| 项 | 文件 | 内容 |
|---|---|---|
| 1.1 | `wpa-engine/src/skill_tool.rs`（新增） | `SkillLoadTool`：持有 `Arc<Vec<SkillEntry>>`（name/trigger/body/dir），按名返回正文；超 8k 截断；未命中列出可用名 |
| 1.2 | `wpa-engine/src/catalog.rs` | `AGENT_TOOLS` 加 `"skill.load"` |
| 1.3 | `wpa-engine/src/base.rs` | 装配技能后构造 registry 并 `kern.register_tool`；把已收窄的 notes 同时交给工具与会话 |
| 1.4 | `agent-core/src/chat.rs` | `SkillNote` 加 `dir: PathBuf`；`skill_directory()` 行格式改为 `- <name>（何时用：<trigger>）` |
| 1.5 | `agent-core/src/chat.rs:1659-1686` | 注入段新增"用户手建任务"块（`visible()` 里 owner 非 agent 的条目，预算 300 字） |
| 1.6 | `agent-core/src/chat.rs:1787-1791` | 工作范式第 2 条改为硬条件：多步骤任务（≥3 个动作或涉及 ≥2 个工具）**必须**首轮写 `task.todo` 完整清单；单步任务可跳过；状态变化立即整表更新 |
| 1.7 | `wpa-engine/src/task_tool.rs` | 工具描述补触发条件与反例（"只做一件事的任务不必写清单"） |
| 1.8 | `wpa-desktop/src/engine_thread.rs:1052` | `ToolFinished` 分支：`tool == "task.todo"` 时调用新增的 `refresh_tasks(window, &store)`（只重建 TaskRow 四列 + 计数） |
| 1.9 | `wpa-desktop/src/engine_thread.rs:2247` | `TaskAdd` 的 owner 从 `"user"` 改为 `""` |

验收：

- `windpencilagent-cli tools` 输出里能看到 `skill.load`。
- 放一个手工技能到 `plugins/skills/<name>/`，模型命中触发词后能调 `skill.load` 拿到正文。
- 对话中模型写清单时，看板**在下一轮工具完成后立即出现条目**，不必等整轮结束。
- 看板"添加任务"后任务出现在"待规划"，点 `→` 后进入"待办"。
- 用户在对话里说"处理看板上那条任务"，模型能引用该任务的标题。

---

### R2 · 技能包收编链路 + zip 导入

依赖：R1（否则装了没入口）。改动量：约 5 个文件 + 1 个新模块。

| 项 | 文件 | 内容 |
|---|---|---|
| 2.1 | `plugin-host/src/manifest.rs:258` | 收编判定放宽（D2） |
| 2.2 | `plugin-host/src/skillpack.rs`（新增） | `install_zip(zip_path, plugins_root) -> InstallReport`：解包 → 定位 `SKILL.md`（根或单层包裹）→ 解析 front matter → 规整 name → 生成 `PnC.toml` → 落 `plugins/skills/<name>/` |
| 2.3 | `plugin-host/src/skillpack.rs` | 安全阀：绝对路径/含 `..`/符号链接条目一律拒绝；条目数 > 2000 或解压后总字节 > 64 MiB 拒绝；目标已存在则报错不覆盖；`.trash/<name>-<时间戳>/` 存删除动作 |
| 2.4 | `wpa-engine/src/registry.rs` | 技能组的 `installation` 走现有 `install_candidate`；组 `skills` 首次启动物化（group 清单 + 目录），已存在不覆盖 |
| 2.5 | `wpa-engine/src/base.rs` | 启动时确保 `plugins/skills/PnC.toml` 存在（同 `ensure_default` 模式），避免组目录缺清单被整组跳过 |
| 2.6 | `wpa-desktop/src/engine_thread.rs` | 新增 `Cmd::SkillImport { path }` / `SkillUninstall { name }` / `SkillScan`，均复用现有 `扫描 → 对账 → 落盘 → 重新装配` 链 |

front matter 解析规则（不引入 YAML 依赖）：

- 复用 `domain.rs` 的 `split_front_matter`（支持 `key: value` 与 `key: [a, b]`）。
- 取 `name`（必填，缺失回落到 zip 内的目录名）、`description`（必填，缺失则拒绝安装）、`version`（缺省 `1.0.0`）、`license`/`allowed-tools`（仅保留展示，不参与权限，权限仍由工具面与审批决定）。
- name 规整：小写、只保留 `[a-z0-9._-]`，长度 ≤ 64，必须与生成目录名一致（防路径穿越）。

验收：

- 导入一个含 `SKILL.md` 的 zip → 能力页出现"未安装"条目 → 点安装 → 启用 → 对话中可 `skill.load`。
- 恶意包（`../../evil.md`、绝对路径、符号链接）逐条被拒并显示原因，磁盘无残留。
- 重复导入同名技能报"已存在，请先删除"，原目录不变。
- 删掉 `plugins/skills/<name>/SKILL.md` 后扫描 → 条目标记 broken（不消失）。

---

### R3 · UI：能力页技能菜单 + 领域页技能引用

依赖：R2。改动量：快照/命令/slint 三层。

| 项 | 文件 | 内容 |
|---|---|---|
| 3.1 | `wpa-engine/src/snapshot.rs:122` | `SkillRow` 扩展：`version / installed / enabled / broken / trigger / dir / chars / has_assets` |
| 3.2 | `wpa-engine/src/snapshot.rs:133` | `DomainCardRow` 加 `skills: Vec<String>` |
| 3.3 | `wpa-engine/src/base.rs` | 快照填充：全局技能列表 + 领域已引用技能 |
| 3.4 | `wpa-desktop/src/engine_thread.rs` | `Cmd::DomainSetSkills { id, skills }`：写回 `domain.toml`（走 `write_domain_file` 的原子写 + 文件白名单校验）→ 重新装载 → 刷新 |
| 3.5 | `wpa-desktop/ui/app.slint` | **左侧导航新增一级「技能」页**（index 12，与「能力」平级）：左栏技能列表（名称/版本/状态/字数，可点选）+ 右栏详情（版本·状态·何时用·目录·按钮：安装/启用/停用/卸载/删除目录），底部导入与打开目录；`skills` 组从能力页组树与领域组 chips 中排除 |
| 3.6 | `wpa-desktop/ui/app.slint` | 领域页新增「引用的技能」卡片：从已启用技能多选，未启用项标灰并注明"全局未启用，勾选也不生效" |
| 3.7 | `wpa-desktop/src/lib.rs` | 回调接线：`skill-import / skill-* / domain-set-skills` |

验收：

- 能力页能看到技能列表与状态；导入/安装/启用/删除全链路可用，操作后无需重启。
- 领域页勾选两个技能 → `domains/<id>/domain.toml` 出现 `skills = [...]` → 重载后该领域 system prompt 的"可用技能目录"只含这两条。
- 未勾选任何技能的领域，目录为空（不出现全局技能）。

---

### R4 · AI 生成领域配置改造

依赖：无（可与 R1–R3 并行）。改动量：2 个文件 + 1 份规范资源。

| 项 | 文件 | 内容 |
|---|---|---|
| 4.1 | `domains/` 同级新资源 `data/domain_gen/SPEC.md`（首次物化，内容内置为常量） | 四节规范：每节的「用途 / 必须字段 / 骨架 / 硬要求」；constraints 字段名以解析器为准（`id / text / severity(must\|should\|info) / tools / min_risk / target_contains`），并写明"每条 must 至少要有一个判定条件，否则编译不成 guard" |
| 4.2 | `wpa-engine/src/domain.rs` | `ensure_gen_spec(data_root)`：缺失才写，已存在不覆盖（同 `ensure_default`） |
| 4.3 | `wpa-engine/src/domain.rs:1120` | `gen_prompt` 重写：system = 硬规则 + SPEC 全文；user = 概要 + id/name/kind + 保留的 groups。**删除 domain.toml 原文注入** |
| 4.4 | `wpa-engine/src/domain.rs:1172` | `apply_generated` 加强：① constraints 单独 `toml::from_str::<ConstraintFile>`；② 每条 `text` 非空、`severity ∈ {must,should,info}`；③ must 至少一个 `tools/min_risk/target_contains`；④ knowledge.md 至少一个 `## `；⑤ workflow.md 有 front matter 且 `inject ∈ {always,on_keyword,manual}`；⑥ groups 必须是已知组 id 且非空（原非空时）。任一失败整体回滚并点名文件与字段 |
| 4.5 | `wpa-engine/src/domain.rs:1203` | 生成成功返回报告：文件名 + 红线总数/可执行数，由 `engine_thread` 拼进 toast |
| 4.6 | `wpa-desktop/src/engine_thread.rs:2607` | toast 文案改为"已生成并替换：…（红线 N 条，其中可执行 M 条；原文件备份 .bak）" |
| 4.7 | `wpa-desktop/ui/app.slint:2674` | 按钮下方说明改为"按概要 + 生成规范（data/domain_gen/SPEC.md）生成"，并加一个"打开生成规范"入口 |

system 硬规则（写死在代码里，不放 SPEC，防止用户改坏）：

```
只输出一个 JSON 对象，不要解释、不要 Markdown 围栏。
键固定为 domain.toml / workflow.md / knowledge.md / constraints.toml，值都是文件的完整文本。
必须保留用户给出的 [domain].id 与 groups 声明。
四份内容必须围绕用户概要中的对象、动作、交付物展开，禁止输出与领域无关的通用助手话术。
禁止照抄 SPEC.md 里骨架示例的文字，只借鉴字段结构。
```

验收：

- 概要写"给律所做合同审查"，生成结果的 persona/workflow/knowledge 都出现"合同/条款/风险"等概要术语，不出现"通用型智能体"。
- constraints 生成后能编译出 ≥1 条 guard（toast 显示可执行条数 > 0）。
- 故意让模型返回缺 `text` 的约束 → 生成被拒、四份文件回到生成前状态、`.bak` 保留。
- 删除 `data/domain_gen/SPEC.md` 后启动 → 自动重新物化，生成功能仍可用。

---

## 4. 数据结构变更汇总

| 对象 | 变更 | 兼容性 |
|---|---|---|
| `DomainMeta` | 新增 `skills: Vec<String>`（`#[serde(default)]`） | 旧文件缺失 = 不引用，可装载 |
| `SkillNote` | 新增 `dir: PathBuf` | 内部结构，无序列化 |
| `SkillRow`（快照） | 加 version/installed/enabled/broken/dir/chars/has_assets | UI 侧同步 |
| `DomainCardRow` | 加 `skills: Vec<String>` | 同上 |
| `PnCManifest` | 不改（`skill` 字段已存在） | — |
| `registry.toml` | 新增组 `skills` 与条目 `skills.<name>` | 老注册表缺该组时自动补建 |
| `data/domain_gen/SPEC.md` | 新文件 | 缺失自动物化 |
| `domain.toml` | 新增 `skills` 数组 | 旧文件不受影响 |

---

## 5. 风险与回退

| 风险 | 处置 |
|---|---|
| 收编放宽导致空包被收 | 只放行 `[[skill]]` 非空的条目；`kind` 未知仍拒 |
| zip 解包逃逸/炸弹 | 白名单条目路径、拒绝 `..` 与绝对路径、拒符号链接、条目数与总字节双上限；解包先到临时目录，校验通过再原子移入 |
| 技能正文膨胀 prompt | 目录只放 name+trigger；正文只经 `skill.load` 进入，且 8k 截断 |
| 看板刷新抖动 | 只重建任务区模型，不整页 apply_snapshot |
| 模型把用户任务覆盖掉 | `replace_agent_todos` 已只删 `owner=="agent"`，本次不改；注入段文案明确"不要修改用户任务" |
| 生成规范被改坏导致模板雷同 | system 硬规则独立于 SPEC；校验只认结构不认文风，坏结果会被结构校验拦下 |
| 大改后回退困难 | 按 R1→R4 分批提交，每批独立可编译、可回退；R1 不含结构变更，回退零风险 |

---

## 6. 待确认的三个决策点

1. **技能组是否出现在「能力 → 组管理」的组列表里**：方案默认出现（`skills` 是可启用/禁用的一组），与 `file`/`net` 同级；若你希望它单独一个菜单、不出现在组列表，需要额外过滤。
2. **领域未声明 `skills` 时是否回落到"全部已启用技能"**：方案选"不回落"（与 groups 语义一致）；若希望平滑迁移可改成回落。
3. **`TaskAdd` 改 owner="" 会让新任务从"待办"移到"待规划"**：这是修正而非退化，但会改变你现有习惯，需确认。
