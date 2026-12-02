//! # wpa-api —— 内核与外部工具之间**唯一**的契约
//!
//! 这个 crate 只剩两件东西：
//!
//! 1. **工具形状**：[`Tool`] / [`ToolCtx`] / [`ToolResult`]。内核的 4 个内置工具、
//!    wasm 组件导出的工具、未来的远程工具，都实现同一个 trait；
//! 2. **事件形状**：[`Decision`] / [`EventKind`] / [`PluginEvent`] / [`Verdict`]，
//!    内核在 10 个检查点投递给 [`Hooks`](hooks::Hooks) 的实现。
//!
//! 另有两个被策略层共用的枚举：[`RiskTier`] 与 [`Constraint`]。
//!
//! ## 为什么砍到这么小
//!
//! 旧版本里这里有 2,395 行：四类群组（Knowledge/Tools/Logic/Skills）、
//! `GroupRegistry`、`Planner`、`SkillPack`、`TreeManifest`、`GroupRuntime`……
//! 那是 dll 插件树时代的 ABI。R19 删掉插件树后，这些类型的外部引用**全部为 0**
//! （逐个 grep 过），只剩"看起来像个契约层"的作用。
//!
//! 契约层的价值是**被依赖**，不是**看起来完整**。现在留在这里的每一项，
//! 都能指出至少一个使用方；指不出的已经删掉。
//!
//! ## 依赖方向
//!
//! 本 crate 不依赖任何实现 crate（`kern-*` / `base-*` / `wasm-host` / `wpa-*`），
//! 只依赖 serde / async-trait。任何反向依赖都会让"契约"变成"实现的一部分"。

pub mod constraint;
pub mod hooks;
pub mod risk;
pub mod tool;

pub use constraint::{Constraint, ConstraintSeverity};
pub use hooks::{Decision, EventKind, PluginEvent, Verdict};
pub use risk::RiskTier;
pub use tool::{missing_required, Tool, ToolCtx, ToolResult};

/// 契约层统一错误类型。
#[derive(Debug, thiserror::Error)]
pub enum ApiError {
    /// 注册冲突（重名工具 / 非法工具名）。
    #[error("注册冲突：{0}")]
    Conflict(String),
    /// 调用方给的参数不满足 schema。
    #[error("契约违反：{0}")]
    Contract(String),
}
