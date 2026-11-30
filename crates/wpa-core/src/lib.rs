//! # wpa-core —— 极简内核
//!
//! 只做四件事：
//! 1. **ReAct 主循环**（[`Agent`]）：LLM ⇄ 工具，直到不再请求工具；
//! 2. **工具契约**（[`wpa_api::Tool`]）：内置 4 个 + 任意 WASM 组件工具，形状一致；
//! 3. **事件总线**（[`Agent::emit`]）：10 个检查点投递给组件，返回值可拦截/审批/改写；
//! 4. **装配**：把 `ComponentHost` 里的组件工具接进来，其余一概不管。
//!
//! 刻意**不做**：todo/plan/skill/memory/压缩/持久化/领域包。这些都外移为组件，
//! 由事件钩子读写会话上下文——内核不认识这些词。
//!
//! ## 与其他 crate 的关系
//!
//! ```text
//! wpa-core ──► wpa-api     （契约，唯一对外形状）
//!          ──► base-llm    （三协议 LLM 网关）
//!          ──► kern-core   （ScopeGuard / RiskLevel 原语）
//!          ──► wasm-host   （组件工具与钩子）
//! ```

pub mod agent;
pub mod approval;
pub mod component;
pub mod events;
pub mod filter;
pub mod policy;
pub mod prompt;
pub mod registry;
pub mod services;
pub mod tokens;
pub mod tools;

pub use agent::{Agent, AgentConfig, AgentError, SessionSnapshot, TurnOutcome};
pub use approval::{AllowAll, AllowList, Approval, ApprovalOutcome, ApprovalRequest, DenyAll};
pub use component::ComponentTool;
pub use events::{AgentEvent, EventSink};
pub use filter::{
    AllowSet, FixedRoot, SwitchableRoot, SwitchableSet, ToolFilter, WorkspaceRoot,
};
pub use policy::Policy;
pub use prompt::{system_prompt, PROMPT_VERSION};
pub use tokens::estimate as estimate_tokens;
pub use registry::ToolRegistry;
pub use services::{InvokePolicy, RegistryServices};
pub use tools::{BashTool, EditTool, ReadTool, WriteTool};
