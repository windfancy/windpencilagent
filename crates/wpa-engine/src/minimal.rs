//! 极简内核的**薄 façade**：只做装配，不含任何业务判断。
//!
//! 存在理由（§10.4 E1）：`wpa-desktop` / `wpa-cli` 依赖本 crate 的公开面。
//! 若直接删掉引擎，P1–P4 全程都在红构建上推进。这里把 `AppConfig` 翻译成
//! `wpa_core::Agent`，其余旧模块维持原状，直到各自外移为组件。
//!
//! 刻意**不**在这里做的事：注册旧工具、装载领域包、注入记忆/计划/技能。
//! 那些能力要么已外移，要么还没有对应组件——装配层堆回去就等于白改。

use std::path::PathBuf;

use wpa_api::Tool;
use wpa_core::{Agent, AgentConfig, AllowAll, DenyAll};

use crate::config::AppConfig;

pub use wpa_core::{
    AgentError, AgentEvent, Approval, ApprovalOutcome, ApprovalRequest, BashTool, EditTool,
    EventSink, ReadTool, TurnOutcome, WriteTool,
};

/// 装配参数。字段都显式，避免"默认值里藏着提权"。
#[derive(Debug, Clone, Default)]
pub struct MinimalOpts {
    /// 工作区根目录。`None` = 文件/命令类工具全部拒绝（fail-closed）。
    pub workspace_root: Option<PathBuf>,
    /// 只读会话。
    pub read_only: bool,
    /// 是否放行高危工具。`false` 时 `bash` 一律需要审批，而默认没有审批通道 ⇒ 不可用。
    pub auto_approve: bool,
}

/// 从应用配置装配一个极简 Agent。
///
/// 返回 `(agent, warnings)`：warnings 是"配置里写了但没能生效"的条目，
/// 例如模型档案初始化失败。调用方应展示它们，而不是静默吞掉。
pub fn minimal_agent(cfg: &AppConfig, opts: MinimalOpts) -> Result<(Agent, Vec<String>), String> {
    let mut warnings = Vec::new();

    let chain = cfg.llm.resolve_chain(None);
    let (provider, w) = crate::llm::FallbackProvider::build(&chain);
    warnings.extend(w);
    let provider = provider.ok_or_else(|| "未配置可用模型：无法装配极简内核".to_string())?;

    let rounds = cfg.agent.max_tool_rounds;
    let max_steps = if rounds == 0 { 24 } else { rounds.clamp(1, 64) };

    let mut agent = Agent::new(provider)
        .with_config(AgentConfig {
            max_steps,
            ..Default::default()
        })
        .with_scope(cfg.scope.authorized.clone())
        .with_denylist(cfg.scope.denylist.clone())
        .with_read_only(opts.read_only);
    if let Some(root) = opts.workspace_root {
        agent = agent.with_root(root);
    } else {
        warnings.push("未指定工作区根目录：read/write/edit/bash 将全部拒绝执行".into());
    }

    // 审批：只有显式开启才放行。`auto_approve` 是"我知道自己在做什么"的开关，
    // 不能因为某个默认值恰好是 true 就悄悄生效。
    if opts.auto_approve || cfg.run.auto_approve {
        agent = agent.with_approval(std::sync::Arc::new(AllowAll));
        warnings.push("已启用自动批准：高危工具（bash）不会再询问".into());
    } else {
        agent = agent.with_approval(std::sync::Arc::new(DenyAll));
    }

    agent = agent
        .with_builtin_tools()
        .map_err(|e| format!("注册内置工具失败：{e}"))?;

    Ok((agent, warnings))
}

/// 把额外工具接进已装配好的 Agent（组件工具、外部实现都走这里）。
pub fn attach(agent: &mut Agent, tool: std::sync::Arc<dyn Tool>) -> Result<(), String> {
    agent.add_tool(tool).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_provider_is_a_loud_error_not_a_silent_empty_agent() {
        let cfg = AppConfig::default();
        // Agent 没有 Debug（内部有 provider trait 对象），所以不能用 unwrap_err。
        match minimal_agent(&cfg, MinimalOpts::default()) {
            Ok(_) => panic!("未配置模型时必须报错，而不是给出一个没有模型的 agent"),
            Err(e) => assert!(e.contains("未配置可用模型"), "实际：{e}"),
        }
    }
}
