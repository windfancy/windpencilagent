//! 审批：`High` / `Critical` 工具调用必须过这一关。
//!
//! 默认实现是 [`DenyAll`]——**不是** [`AllowAll`]。内核被直接嵌进新前端时，
//! "忘了配审批"的后果必须是"高危工具不可用"，而不是"整台机器随便跑"。

use std::collections::BTreeSet;

use async_trait::async_trait;
use serde_json::Value;
use wpa_api::RiskTier;

/// 待审批的一次调用。
#[derive(Debug, Clone)]
pub struct ApprovalRequest {
    pub tool: String,
    pub args: Value,
    pub risk: RiskTier,
    /// 组件给出的 `ask` 原因（若有）。
    pub reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApprovalOutcome {
    Approve,
    Deny(String),
}

#[async_trait]
pub trait Approval: Send + Sync + 'static {
    async fn decide(&self, req: &ApprovalRequest) -> ApprovalOutcome;
}

/// 一律拒绝。内核默认值，也是"无人值守"场景下的正确值。
pub struct DenyAll;

#[async_trait]
impl Approval for DenyAll {
    async fn decide(&self, req: &ApprovalRequest) -> ApprovalOutcome {
        ApprovalOutcome::Deny(format!(
            "{}（{}）需要人工审批，但当前未配置审批通道",
            req.tool,
            risk_name(req.risk)
        ))
    }
}

/// 一律放行。**仅供测试与显式信任场景**，不要在无人值守的默认装配里使用。
pub struct AllowAll;

#[async_trait]
impl Approval for AllowAll {
    async fn decide(&self, _req: &ApprovalRequest) -> ApprovalOutcome {
        ApprovalOutcome::Approve
    }
}

/// 白名单放行：列表里的工具不需要审批，其余仍然拒绝。
///
/// 适合"只信任 `bash`、其余高危一律拒"这类粗粒度策略。
pub struct AllowList(BTreeSet<String>);

impl AllowList {
    pub fn new(tools: impl IntoIterator<Item = impl Into<String>>) -> Self {
        Self(tools.into_iter().map(Into::into).collect())
    }
}

#[async_trait]
impl Approval for AllowList {
    async fn decide(&self, req: &ApprovalRequest) -> ApprovalOutcome {
        if self.0.contains(&req.tool) {
            ApprovalOutcome::Approve
        } else {
            ApprovalOutcome::Deny(format!("{} 不在审批白名单内", req.tool))
        }
    }
}

/// 契约里的小写风险名，用于审计与提示。
pub fn risk_name(r: RiskTier) -> &'static str {
    match r {
        RiskTier::None => "none",
        RiskTier::Low => "low",
        RiskTier::Medium => "medium",
        RiskTier::High => "high",
        RiskTier::Critical => "critical",
    }
}

/// 从契约字符串解析风险档（组件清单给的是字符串）。
pub fn parse_risk(s: &str) -> RiskTier {
    match s.trim().to_ascii_lowercase().as_str() {
        "none" => RiskTier::None,
        "low" => RiskTier::Low,
        "medium" => RiskTier::Medium,
        "high" => RiskTier::High,
        "critical" => RiskTier::Critical,
        // 未知档位按最高处理：宁可多要一次审批，不能少要。
        _ => RiskTier::Critical,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn req(tool: &str, risk: RiskTier) -> ApprovalRequest {
        ApprovalRequest {
            tool: tool.into(),
            args: serde_json::json!({}),
            risk,
            reason: None,
        }
    }

    #[tokio::test]
    async fn deny_all_is_the_default_posture() {
        let out = DenyAll.decide(&req("bash", RiskTier::High)).await;
        assert!(matches!(out, ApprovalOutcome::Deny(_)));
    }

    #[tokio::test]
    async fn allow_list_only_trusts_listed_tools() {
        let a = AllowList::new(["bash"]);
        assert_eq!(
            a.decide(&req("bash", RiskTier::High)).await,
            ApprovalOutcome::Approve
        );
        assert!(matches!(
            a.decide(&req("write", RiskTier::High)).await,
            ApprovalOutcome::Deny(_)
        ));
    }

    #[test]
    fn unknown_risk_parses_to_critical() {
        assert_eq!(parse_risk("weird"), RiskTier::Critical);
        assert_eq!(parse_risk("HIGH"), RiskTier::High);
    }
}
