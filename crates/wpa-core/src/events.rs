//! UI 事件：内核 → 前端的单向流。
//!
//! 与**组件钩子**严格分开：
//! - 本模块的 [`AgentEvent`] 是"给界面看的"，不可回写流程；
//! - 组件钩子走 `wasm_host::PluginEvent`，返回值能改变流程。
//!
//! 两者混用会出现"UI 回调里改流程"的隐式耦合，调试时极难定位，
//! 所以哪怕字段相似也坚持两套类型。

use std::sync::Arc;

/// 一次回合内的可见事件。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentEvent {
    TurnStart {
        turn: u64,
    },
    /// 模型最终文本（非流式 provider 一次给全）。
    AssistantText {
        turn: u64,
        text: String,
    },
    /// 流式增量（仅支持 SSE 的 provider 会发）。
    ///
    /// 与 [`AgentEvent::AssistantText`] **不是**二选一：增量用于逐字上屏，
    /// 最终文本在流结束后照常发一次。前端若用增量拼气泡，收到最终文本时
    /// 应当**替换**而不是追加——否则同一段话会出现两遍。
    AssistantDelta {
        turn: u64,
        delta: String,
    },
    /// 模型原生推理（reasoning / thinking）。只用于展示，不回注历史。
    Reasoning {
        turn: u64,
        text: String,
    },
    /// 工具即将执行（已过策略与审批，或即将进入审批）。
    ToolStart {
        turn: u64,
        tool: String,
        args: String,
        risk: String,
    },
    ToolEnd {
        turn: u64,
        tool: String,
        ok: bool,
        preview: String,
        duration_ms: u64,
    },
    /// 一条面向用户/运维的提示（拒绝、截断、熔断、上下文压缩等）。
    Notice(String),
    TurnEnd {
        turn: u64,
        steps: usize,
        ok: bool,
    },
}

impl AgentEvent {
    pub fn turn_of(&self) -> u64 {
        match self {
            Self::TurnStart { turn }
            | Self::AssistantText { turn, .. }
            | Self::AssistantDelta { turn, .. }
            | Self::Reasoning { turn, .. }
            | Self::ToolStart { turn, .. }
            | Self::ToolEnd { turn, .. }
            | Self::TurnEnd { turn, .. } => *turn,
            Self::Notice(_) => 0,
        }
    }
}

/// UI 事件接收器。用 `Fn` 而非 channel：前端可能是同步的 Slint 弱引用升级。
///
/// 实现方**不得**在其中执行阻塞 IO——它跑在主循环的线程上。
pub type EventSink = Arc<dyn Fn(&AgentEvent) + Send + Sync>;
