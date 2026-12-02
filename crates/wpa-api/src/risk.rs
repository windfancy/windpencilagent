//! 风险档位：唯一被内核、装配层、组件宿主共同使用的策略枚举。

use serde::{Deserialize, Serialize};

/// 风险档位（与基座执行链一一对应；`High`/`Critical` 必进人工审批）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RiskTier {
    #[default]
    None,
    Low,
    Medium,
    High,
    Critical,
}

impl RiskTier {
    /// 是否需要人工审批（fail-closed：只有明确的 None/Low/Medium 免审）。
    pub fn needs_approval(self) -> bool {
        matches!(self, Self::High | Self::Critical)
    }

    /// 稳定字符串（配置、清单、日志共用）。
    pub fn as_str(self) -> &'static str {
        match self {
            RiskTier::None => "none",
            RiskTier::Low => "low",
            RiskTier::Medium => "medium",
            RiskTier::High => "high",
            RiskTier::Critical => "critical",
        }
    }

    /// 从字符串解析；未知值按 `High`（宁可多问一次，不可静默放行）。
    pub fn parse(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "none" => RiskTier::None,
            "low" => RiskTier::Low,
            "medium" => RiskTier::Medium,
            "high" => RiskTier::High,
            "critical" => RiskTier::Critical,
            _ => RiskTier::High,
        }
    }
}

impl std::fmt::Display for RiskTier {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn approval_gate_is_fail_closed() {
        assert!(!RiskTier::None.needs_approval());
        assert!(!RiskTier::Medium.needs_approval());
        assert!(RiskTier::High.needs_approval());
        assert!(RiskTier::Critical.needs_approval());
    }

    #[test]
    fn unknown_risk_parses_as_high() {
        assert_eq!(RiskTier::parse("nonsense"), RiskTier::High);
        assert_eq!(RiskTier::parse(" LOW "), RiskTier::Low);
    }
}
