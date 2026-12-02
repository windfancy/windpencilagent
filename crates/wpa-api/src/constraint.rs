//! 业务约束：领域说明书里"必须遵守"的条目，装配期进提示词、执行期可拦截。
//!
//! 只有 `Must` 且带 `tools` / `min_risk` / `target_contains` 的条目才能被编译成
//! 拦截谓词；其余降级为提示并留痕——**不给一句自然语言伪造拦截能力**。

use serde::{Deserialize, Serialize};

/// 规范条目（领域对智能体的业务约束）。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Constraint {
    pub id: String,
    pub text: String,
    #[serde(default)]
    pub severity: ConstraintSeverity,
    /// 适用工具（精确名或 `前缀.*`）；空 = 不按工具过滤。
    #[serde(default)]
    pub tools: Vec<String>,
    /// 风险门槛（`low`/`medium`/`high`/`critical`）：达到才拦。
    #[serde(default)]
    pub min_risk: Option<String>,
    /// 目标子串：命中调用参数里的目标才拦。
    #[serde(default)]
    pub target_contains: Vec<String>,
}

/// 约束强度：`Must` 违反即拒绝；`Should` 提示；`Info` 仅背景。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ConstraintSeverity {
    Must,
    #[default]
    Should,
    Info,
}
