//! 内核侧的钩子接口：**只有 trait，没有任何 wasm 类型**。
//!
//! 这是"内核不知道 wasm 存在"的那道边界。宿主（组件运行时）在装配层实现它，
//! 内核只管在 10 个检查点上问一句"要不要拦/批/改"。
//!
//! 为什么是 `checkpoint` 一个方法而不是 `before_tool` / `after_turn` 等十个方法：
//! 调用方本来就只有一处（`Agent::checkpoint`），拆成十个只会让实现方写十段
//! 样板，还会让"检查点漏接"变成编译期发现不了的运行时缺陷。

use std::sync::Arc;

use wpa_api::hooks::{Decision, PluginEvent};

/// 流程干涉接口。实现方**不得**阻塞——它跑在主循环的线程上。
///
/// 组装层的实现通常只是转调组件宿主；单测里用 [`NoHooks`] 即可。
pub trait Hooks: Send + Sync {
    /// 投递一个检查点，返回合并后的裁决。
    fn checkpoint(&self, ev: &PluginEvent) -> Decision;

    /// 取走组件在调用期间累积的提示（会进 system prompt 的"经验"段）。
    ///
    /// 默认空实现：不用这个能力的宿主不必写。
    fn drain_notes(&self) -> Vec<String> {
        Vec::new()
    }
}

/// 什么都不做的钩子。
///
/// 存在的意义是让 `Agent` 不必持有 `Option<Arc<dyn Hooks>>`——空实现的
/// 分支判断比 `Option` 少一层，且 `examples/minimal.rs` 可以直接用它。
pub struct NoHooks;

impl Hooks for NoHooks {
    fn checkpoint(&self, _ev: &PluginEvent) -> Decision {
        Decision::default()
    }
}

/// 装配层传进来的钩子句柄。
pub type HooksRef = Arc<dyn Hooks>;
