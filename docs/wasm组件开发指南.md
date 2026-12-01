# WASM 组件开发指南

> 状态：**现行**。适用对象：给本产品新写一个 wasm 组件的人（含未来的自己）。
> 取代 [插件开发规范.md](./插件开发规范.md)——那份写的是 dll SDK（ABI v1），已随 D4 废弃。
> 现有的三个样板：`components-src/file-tools`（base world，零 import）、
> `components-src/knowledge`、`components-src/skill`（full world，只读文件 + kv）。

---

## 1. 先判断：该做成组件吗

**该做组件**：能力属于"一类内容或一类外部系统"，实现细节可能整体替换。
例：知识库的检索算法、技能的清单格式——内核不该知道 md 的 `##` 约定或 jsonl 字段名。

**不该做组件**：内核自己的机制。例：审批、工具过滤、上下文压缩、会话落盘。
把这些做成组件，等于让插件决定"自己能不能被审批"，是安全模型上的自毁。

判据一句话：**换一种实现，内核要不要改？** 要改就放内核，不改就做组件。

---

## 2. 目录骨架

```text
components-src/<name>/
├── Cargo.toml          # 独立 workspace（不并进主 workspace）
└── src/
    ├── lib.rs          # 组件实现
    └── guest_rt.rs     # no_std 运行时垫片：文件读写/字符串/JSON 最小集
```

**源码不能放 `components/`**：宿主扫描 `components/` 找 `.wasm`，源码工程里的
`target/` 会被扫成"缺清单的坏组件"，启动日志一片告警。产物才放 `components/`。

`Cargo.toml` 关键点：

```toml
[lib]
crate-type = ["cdylib"]

[dependencies]
wit-bindgen = "0.4x"

[workspace]        # 必须有：否则会被上层 workspace 抓走，编译目标错乱
```

---

## 3. 选 world

三层 world 在 `wit/` 下，**按最小需要选**，不是按"以后可能要用"选。

| world | 什么时候用 | 能拿到什么 |
|---|---|---|
| `base-plugin` | 纯计算/纯文本处理，不碰外部世界 | 无 import（`file-tools` 就是这样，33KB） |
| `standard-plugin` | 需要预置数据、看板存储 | `kv`、`types` |
| `full-plugin` | 需要读磁盘文件 / 联网 / 起进程 / 回调其它工具 | 上述 + `filesystem`、`network`、`process`、`host-tools` |

```rust
wit_bindgen::generate!({ path: "../../wit", world: "full-plugin" });
```

> `types` 的 import 不算能力面（纯类型定义，没有副作用）。
> 宿主侧对 full 的判定是**只拒未知接口**：早期要求"六能力全 import"，
> 结果只读组件被判越权，白挡了一轮。

---

## 4. 拿不到 cwd 和数据目录，用预置

组件是沙箱里的 guest，**没有 cwd、没有环境变量**。要知道"数据放哪"，靠宿主预置：

```rust
// 宿主装配时写入 app.data = <绝对路径>，组件启动即可读
let data_dir = kv::get("app", "data")?;   // 例：D:\App\data
```

宿主侧对应 `HostConfig.presets`。名字是 `app.data` / `app.version` 这类固定键，
新增预置键要同时改宿主装配与本文档——**组件猜路径是最常见的"装上了但读不到"**.

---

## 5. 文件访问：相对路径按 exe 同级解析

`[components].fs_roots` 里写 `data/knowledge` 是**相对 exe 同级目录**，不是相对 cwd。
宿主 `FsPolicy::prepare` 会把相对路径拼到 `app_root()` 上，再判断是否落在授权根内。

- 越界（`..` 穿越、指向授权根之外）→ 调用失败，错误信息明确说"未授予 filesystem 能力"；
- `fs_roots` **没配** → 同样明确报错。**不要**在组件里把"读不到"降级成"返回空结果"——
  那会让模型以为知识库是空的，反复重试或干脆放弃。

---

## 6. 清单：`pack` 烧进 custom section

`cargo build --target wasm32-wasip2` 出来的是**裸组件**，没有清单。宿主扫描时不实例化
任何第三方代码就能答"装了什么"，靠的就是这份清单——所以它必须在打包期写入：

```bash
cargo build --release --target wasm32-wasip2
../../target/release/windpencilagent-cli.exe pack \
  target/wasm32-wasip2/release/knowledge_tools.wasm \
  --id knowledge.tools --group knowledge --group-name 知识库 --priority 40 \
  --risk low --sandbox full --out ../../components/knowledge.tools.wasm
```

要点：

- `--id` 必须带命名空间（`kb.search` 的要求同源），否则组里会出现裸名字；
- `--group` 是**装配层**概念：组信息写在 custom section，**不进 WIT**。
  加进 WIT 会让 `plugin-manifest` 这个稳定 record 变体，已编译的组件实例化直接失败；
- `pack` 拒绝重复烧清单（防止把 A 的清单盖到 B 上）。

---

## 7. 工具命名与提示词

**工具名用点分层**：`kb.search`、`skill.load`、`file.path_info`。
OpenAI 兼容层发出去前会净化为 `kb_search`（`.` 不合法），收回来再还原成注册表名。
写测试时断言**净化后**的名字。

**提示词段**通过 `exports::core::prompt_sections` 返回，宿主按组的 `priority` 排序后
拼进 system prompt。两条纪律：

1. 只报"当前真实存在的条目"——读不到知识库就别宣称有知识库，否则模型会反复调一个必然失败的工具；
2. 有上限（`MAX_KBS_IN_PROMPT` 这类）。装了 50 个库全列出来 = 每轮白烧几千 token。

---

## 8. 验收三道（缺一不可）

| 层 | 位置 | 证明什么 |
|---|---|---|
| 装载 | `wpa-engine/tests/component_groups.rs` | 清单被识别、组聚合出来、关组后成员真进不来 |
| 调用 | `wpa-engine/tests/knowledge_skill.rs` | 真 wasm + 真磁盘文件，工具能跑、结果正确、权限拒绝时报错可读 |
| 端到端 | `wpa-engine/tests/ask_e2e.rs` | 一轮 `Agent::turn`：提示词注入 → 模型选工具 → 组件执行 → 结果回灌 |

**不要**在测试里写死"仓库 `components/` 里有几个产物"——加一个组件就红一片。
用隔离目录（`component_groups.rs::isolated_dir`）。

**不要**依赖外部 mock 进程（Python/Node 脚本）：端口冲突、进程残留、编码三类偶发红，
且违反"能力自己实现"的项目铁律。要在进程里起 mock，用
`TcpListener::bind("127.0.0.1:0")`（见 `ask_e2e.rs`）。

---

## 9. 踩过的坑

| 症状 | 真因 |
|---|---|
| 装上了，但工具一调就"未授予 filesystem" | `fs_roots` 没配，或写成了绝对路径的另一份数据目录 |
| 组件读到了**错误的**数据 | 用相对路径 + 宿主按 exe 解析，而心里想的是 cwd |
| 模型看不到工具 | 工具面按组过滤掉了（组被 `disabled_groups` 关闭） |
| 启动日志"缺清单的坏组件" | 源码工程放进了 `components/`，或忘了跑 `pack` |
| 加个字段后老组件全实例化失败 | 往 WIT 的 `plugin-manifest` 里加东西了 |
| 提示词每轮变长 | 组件段用"追加"而不是"替换"注入 |
