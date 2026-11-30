# windpencilagent 基线测量 — WASM 改造前

> 采集时间：2026-11-30 19:59 GMT+8
> 采集点：commit `7a67a99`（会话取消/流式中断/多模型适配已提交并推送）
> 用途：与 P5 release 交付做前后对比，验证"极简核心"目标是否达成。

## 1. 源码规模

| 指标 | 实测值 | 目标值 | 备注 |
|---|---:|---:|---|
| crate 数量 | 20 | 7 | workspace members |
| crates 源码总行数 | 52,151 | ~9,000 | 逐 crate `src/**/*.rs` 累加 |
| 依赖总数（Cargo.lock 条目） | 677 | 记录项，不设硬目标 | Wasmtime 会显著增加，需实测 |

### 各 crate 行数（Top）

| crate | 行数 |
|---|---:|
| wpa-engine | 13,567 |
| agent-core | 4,657 |
| toolkit-core | 4,435 |
| wpa-desktop | 4,382 |
| plugin-host | 3,846 |
| base-llm | 2,522 |
| tree-core | 2,303 |
| base-store | 2,050 |
| wpa-api | 1,913 |
| wpa-kit | 1,812 |

## 2. 构建产物（release）

| 产物 | 大小 |
|---|---:|
| `windpencilagent.exe`（桌面端） | 26 MB |
| `windpencilagent-cli.exe` | 11 MB |
| `pnc-probe.exe`（外部探测器） | 186 KB |
| **合计** | **37 MB** |

注：P1 删除 `pnc-probe.exe` 后减少 186KB；Wasmtime 预计增加数 MB 到十几 MB，需在 spike 中实测。体积预算建议：release 三件套（桌面+CLI+组件宿主相关）不超过 **当前 +8MB**，超标则裁剪 Wasmtime feature。

## 3. 主循环与插件（结构基线）

| 指标 | 实测值 |
|---|---|
| `agent-core/src/chat.rs` 行数 | 3,770+ |
| `ChatSession` 字段数 | 35 |
| 内置工具数（`register_base_tools` + 智能体层） | 20+ |
| 插件 ABI | C ABI，`HostApi` 23 个函数指针，导出 5 符号 |
| 插件加载外部进程依赖 | 1（`pnc-probe.exe`） |
| WASM 代码 | 0（全项目仅一处注释提及） |

## 4. 构建验证

- `cargo check --workspace`：通过（dev profile, 33.46s，0 error）。

## 5. 未采集项（P5 补齐）

- 启动内存 RSS / 峰值内存：需运行期采样工具，Windows 下可用 Performance Monitor 或 `[System.Diagnostics.Process]`。
- 典型任务 token 消耗与端到端延迟：需固定 prompt 集，改造前后各跑一轮对比。
- 这两项不阻塞 P1 开工，P5 release 交付前补齐即可。
