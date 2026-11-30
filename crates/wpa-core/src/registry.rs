//! 工具注册表：内置工具 + 组件工具共用一张表。
//!
//! 重名**拒绝**而不是覆盖。理由：组件是外部产物，如果它能静默顶掉内置 `read`，
//! 用户看到的行为变化将无法归因；而启动期报错能立刻指出是哪个组件干的。

use std::collections::BTreeMap;
use std::sync::Arc;

use base_llm::ToolSchema;
use wpa_api::{Tool, RiskTier};

use crate::approval::risk_name;

#[derive(Debug, thiserror::Error)]
pub enum RegistryError {
    #[error("工具名冲突：`{0}` 已被注册（组件工具不得覆盖内置工具）")]
    Conflict(String),
}

#[derive(Default)]
pub struct ToolRegistry {
    tools: BTreeMap<String, Arc<dyn Tool>>,
}

impl ToolRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn insert(&mut self, tool: Arc<dyn Tool>) -> Result<(), RegistryError> {
        let name = tool.name().to_string();
        if self.tools.contains_key(&name) {
            return Err(RegistryError::Conflict(name));
        }
        self.tools.insert(name, tool);
        Ok(())
    }

    pub fn get(&self, name: &str) -> Option<Arc<dyn Tool>> {
        self.tools.get(name).cloned()
    }

    pub fn contains(&self, name: &str) -> bool {
        self.tools.contains_key(name)
    }

    pub fn len(&self) -> usize {
        self.tools.len()
    }

    pub fn is_empty(&self) -> bool {
        self.tools.is_empty()
    }

    pub fn names(&self) -> Vec<String> {
        self.tools.keys().cloned().collect()
    }

    pub fn remove(&mut self, name: &str) -> bool {
        self.tools.remove(name).is_some()
    }

    /// 传给 provider 的工具定义。
    pub fn schemas(&self) -> Vec<ToolSchema> {
        self.tools
            .values()
            .map(|t| ToolSchema {
                name: t.name().to_string(),
                description: t.description(),
                parameters: t.input_schema(),
            })
            .collect()
    }

    /// 给系统提示词用的清单：`(name, brief, risk)`。
    pub fn briefs(&self) -> Vec<(String, String, String)> {
        self.tools
            .values()
            .map(|t| {
                (
                    t.name().to_string(),
                    t.brief(),
                    risk_name(t.risk()).to_string(),
                )
            })
            .collect()
    }

    /// 按名字查参数级风险；未知工具返回 `Critical`（fail-closed）。
    pub fn risk_for(&self, name: &str, args: &serde_json::Value) -> RiskTier {
        self.tools
            .get(name)
            .map(|t| t.risk_for(args))
            .unwrap_or(RiskTier::Critical)
    }

    /// 按 schema 的 `required` 检查缺参，返回缺失的字段名。
    ///
    /// 为什么统一在这里拦：让工具各自报"缺少 path / 缺少 url"会导致同一个
    /// 错误有 N 种说法，模型学不到统一规律；而且工具实现一旦漏检，缺参就会
    /// 变成"用默认值跑一遍"——静默执行比报错危险得多。
    ///
    /// `null` 视为缺失（模型常用 `null` 表示"这个字段我不给"）。
    /// 未知工具返回空：那是"不在可见工具面"的问题，由调用方单独报错。
    pub fn missing_required(&self, name: &str, args: &serde_json::Value) -> Vec<String> {
        let Some(tool) = self.tools.get(name) else {
            return Vec::new();
        };
        let schema = tool.input_schema();
        let Some(req) = schema.get("required").and_then(|v| v.as_array()) else {
            return Vec::new();
        };
        req.iter()
            .filter_map(|v| v.as_str())
            .filter(|k| match args.get(*k) {
                Some(v) => v.is_null(),
                None => true,
            })
            .map(str::to_string)
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use serde_json::{json, Value};
    use wpa_api::{ToolCtx, ToolResult};

    struct Dummy(&'static str);

    #[async_trait]
    impl Tool for Dummy {
        fn name(&self) -> &str {
            self.0
        }
        fn brief(&self) -> String {
            "dummy".into()
        }
        fn input_schema(&self) -> Value {
            json!({"type": "object"})
        }
        async fn call(&self, _ctx: &ToolCtx, _args: Value) -> ToolResult {
            ToolResult::success("ok")
        }
    }

    #[test]
    fn duplicate_name_is_rejected_not_overwritten() {
        let mut r = ToolRegistry::new();
        r.insert(Arc::new(Dummy("read"))).unwrap();
        let err = r.insert(Arc::new(Dummy("read"))).unwrap_err();
        assert!(matches!(err, RegistryError::Conflict(n) if n == "read"));
        assert_eq!(r.len(), 1);
    }

    #[test]
    fn unknown_tool_risk_is_critical() {
        let r = ToolRegistry::new();
        assert_eq!(r.risk_for("nope", &json!({})), RiskTier::Critical);
    }

    #[test]
    fn schemas_cover_every_registered_tool() {
        let mut r = ToolRegistry::new();
        r.insert(Arc::new(Dummy("a"))).unwrap();
        r.insert(Arc::new(Dummy("b"))).unwrap();
        let names: Vec<_> = r.schemas().into_iter().map(|s| s.name).collect();
        assert_eq!(names, vec!["a".to_string(), "b".to_string()]);
    }
}
