//! 组件回调核心工具（`tools.invoke`）的提供者。
//!
//! R20 上移自 `wpa-core/src/services.rs`：这是"内核工具面 → 组件"的适配，
//! 属于装配层，内核不该为了实现它去依赖 `wasm-host`。
//!
//! ## 为什么不是"直接调一次内核的工具执行链"
//!
//! 内核的工具执行链在 `run_one_tool` 里：组件拒绝 → 参数校验 → 审批 → 执行。
//! 那条链是 **async** 的，而 `tools.invoke` 是从 WASM 主机的同步入口进来的
//! （宿主正持着组件 Store 的锁）。要在里面 await 审批，就得在阻塞线程上
//! `block_on` 一个"要等用户点按钮"的 future——用户没点，整个组件调用一直挂着；
//! 用户在别处点了取消，取消又送不进来。这是死锁的经典形状。
//!
//! 所以这里**不做审批，做策略**：组件能调哪些工具、风险上限多少，在装配期
//! 用 [`InvokePolicy`] 定死。默认"一个都不许 + 上限 Low"，等于组件刚接上时
//! 调不动任何东西；要放开必须显式列出工具名。
//!
//! 语义边界：
//! - 宿主已保证"不许钩子内回调 / 不许调自己的工具 / 深度上限 1"，这里不重复；
//! - `tools.list_tools` 返回的是**同一份过滤结果**：看得见 = 调得动。
//!   给出看得见却调不动的清单，只会让模型反复试错。

use std::collections::BTreeSet;
use std::future::Future;
use std::sync::Arc;

use wasm_host::{ComponentReply, DetailBody, InvokeCtx, ServiceError, ToolSpec};
use wpa_api::{RiskTier, ToolCtx};
use wpa_core::approval::{parse_risk, risk_name};

/// 组件可回调的工具面。
#[derive(Debug, Clone)]
pub struct InvokePolicy {
    /// 允许回调的工具名。**空 = 一个也不许**（不是"全许"）。
    pub allow: BTreeSet<String>,
    /// 风险上限。超过一律拒绝——高危工具应当由内核直接调用并走审批，
    /// 不该被组件"代劳"。默认 `Low`：`read` 可用，`write`/`bash` 不可用。
    pub max_risk: RiskTier,
}

impl Default for InvokePolicy {
    fn default() -> Self {
        Self {
            allow: BTreeSet::new(),
            max_risk: RiskTier::Low,
        }
    }
}

impl InvokePolicy {
    /// 显式给出允许清单与风险上限。
    pub fn new(allow: impl IntoIterator<Item = impl Into<String>>, max_risk: RiskTier) -> Self {
        Self {
            allow: allow.into_iter().map(Into::into).collect(),
            max_risk,
        }
    }

    fn permits(&self, tool: &str, risk: RiskTier) -> Result<(), ServiceError> {
        if !self.allow.contains(tool) {
            return Err(ServiceError::denied(format!(
                "`{tool}` 未列入组件可调用清单（当前允许 {} 个工具）",
                self.allow.len()
            )));
        }
        if risk > self.max_risk {
            return Err(ServiceError::denied(format!(
                "`{tool}` 的风险档为 {}，超过组件可调用的上限 {}",
                risk_name(risk),
                risk_name(self.max_risk)
            )));
        }
        Ok(())
    }
}

/// 基于内核工具表的回调提供者。
pub struct RegistryServices {
    registry: Arc<wpa_core::ToolRegistry>,
    policy: InvokePolicy,
}

impl RegistryServices {
    pub fn new(registry: Arc<wpa_core::ToolRegistry>, policy: InvokePolicy) -> Self {
        Self { registry, policy }
    }

    pub fn policy(&self) -> &InvokePolicy {
        &self.policy
    }
}

/// 在阻塞线程上驱动一个 future。
///
/// 必须在 `spawn_blocking` 里调用：`Handle::block_on` 在异步执行上下文里会 panic
/// （tokio 的显式保护）。生产路径正是 `ComponentTool::call` 里的 `spawn_blocking`；
/// 若有人从 async 直接调本模块，会得到一条明确的错误而不是 panic。
fn drive<T>(fut: impl Future<Output = T>) -> Result<T, ServiceError> {
    match tokio::runtime::Handle::try_current() {
        Ok(h) => Ok(h.block_on(fut)),
        Err(_) => Err(ServiceError::failed(
            "工具回调需要在 tokio 运行时内的阻塞线程上执行（当前没有运行时）",
        )),
    }
}

/// 把内核工具表映成 WIT 侧的工具清单。
///
/// 这里原先是 `wpa-core::ToolRegistry::specs()`，R20 搬过来：内核不该知道
/// `ToolSpec` 这个宿主侧结构。代价是每次 `tools.list_tools` 都要重新拼一次
/// ——可接受，组件调这个接口本来就不频繁。
fn tool_specs(registry: &wpa_core::ToolRegistry) -> Vec<ToolSpec> {
    registry
        .names()
        .into_iter()
        .filter_map(|n| registry.get(&n))
        .map(|t| ToolSpec {
            name: t.name().to_string(),
            brief: t.brief(),
            description: t.description(),
            input_schema: t.input_schema().to_string(),
            capabilities: Vec::new(),
            risk: risk_name(t.risk()).to_string(),
        })
        .collect()
}

impl wasm_host::ComponentServices for RegistryServices {
    fn tools(&self, _component: &str) -> Vec<ToolSpec> {
        tool_specs(&self.registry)
            .into_iter()
            .filter(|t| self.policy.permits(&t.name, parse_risk(&t.risk)).is_ok())
            .collect()
    }

    fn invoke(&self, cx: InvokeCtx) -> Result<ComponentReply, ServiceError> {
        let Some(tool) = self.registry.get(&cx.tool) else {
            return Err(ServiceError::invalid(format!(
                "没有名为 `{}` 的工具（可能在装配后被卸载）",
                cx.tool
            )));
        };

        let args: serde_json::Value = serde_json::from_str(&cx.args)
            .map_err(|e| ServiceError::invalid(format!("参数不是合法 JSON：{e}")))?;

        // 先查清单再查风险：清单外的工具连"你风险多高"都不该被告知。
        self.policy.permits(&cx.tool, tool.risk_for(&args))?;

        let missing = self.registry.missing_required(&cx.tool, &args);
        if !missing.is_empty() {
            return Err(ServiceError::invalid(format!(
                "缺少必填参数：{}（本次未执行）",
                missing.join("、")
            )));
        }

        let ctx = ToolCtx {
            session_id: cx.session_id,
            turn: cx.turn,
            workspace_root: cx.workspace_root,
            scope: cx.scope,
            denylist: cx.denylist,
            read_only: cx.read_only,
        };

        let out = drive(async move { tool.call(&ctx, args).await })?;
        Ok(ComponentReply {
            ok: out.ok,
            summary: out.content,
            detail: out.detail.map(|d| DetailBody::Json(d.to_string())),
            duration_ms: out.duration_ms,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use serde_json::{json, Value};
    use wasm_host::ComponentServices;
    use wpa_api::ToolResult;
    use wpa_core::ToolRegistry;

    struct Echo(&'static str, RiskTier);

    #[async_trait]
    impl wpa_api::Tool for Echo {
        fn name(&self) -> &str {
            self.0
        }
        fn brief(&self) -> String {
            "回声".into()
        }
        fn input_schema(&self) -> Value {
            json!({"type":"object","required":["text"],"properties":{"text":{"type":"string"}}})
        }
        fn risk(&self) -> RiskTier {
            self.1
        }
        async fn call(&self, ctx: &ToolCtx, args: Value) -> ToolResult {
            // 上下文必须原样传进来：这是"组件拿不到会话根"类缺陷的唯一防线。
            let text = args
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or_default();
            ToolResult::success(format!(
                "{}@t{}@{}",
                text,
                ctx.turn,
                ctx.workspace_root
                    .as_ref()
                    .map(|p| p.display().to_string())
                    .unwrap_or_else(|| "-".into())
            ))
        }
    }

    fn registry() -> Arc<ToolRegistry> {
        let r = Arc::new(ToolRegistry::new());
        r.insert(Arc::new(Echo("read", RiskTier::Low))).unwrap();
        r.insert(Arc::new(Echo("write", RiskTier::Medium))).unwrap();
        r
    }

    fn cx(tool: &str, args: &str) -> InvokeCtx {
        InvokeCtx {
            component: "p.test".into(),
            tool: tool.into(),
            args: args.into(),
            turn: 7,
            session_id: "s1".into(),
            workspace_root: Some(std::path::PathBuf::from("/w")),
            scope: vec![],
            denylist: vec![],
            read_only: false,
        }
    }

    /// 调用必须发生在阻塞线程上（生产路径就是 `spawn_blocking`）。
    async fn in_blocking<T, F>(f: F) -> T
    where
        F: FnOnce() -> T + Send + 'static,
        T: Send + 'static,
    {
        tokio::task::spawn_blocking(f).await.unwrap()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn empty_allow_list_exposes_nothing() {
        let s = RegistryServices::new(registry(), InvokePolicy::default());
        assert!(s.tools("p.test").is_empty(), "默认不许任何工具可见");
        let e = in_blocking(move || s.invoke(cx("read", r#"{"text":"x"}"#)))
            .await
            .unwrap_err();
        assert!(matches!(e, ServiceError::Denied(_)), "实际：{e:?}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn risk_ceiling_is_enforced_even_when_listed() {
        // 列进了清单，但风险超过上限：仍然拒绝。
        let s = RegistryServices::new(
            registry(),
            InvokePolicy::new(["read", "write"], RiskTier::Low),
        );
        let names: Vec<_> = s.tools("p.test").into_iter().map(|t| t.name).collect();
        assert_eq!(names, vec!["read".to_string()], "write 超过上限，不该可见");

        let e = in_blocking(move || s.invoke(cx("write", r#"{"text":"x"}"#)))
            .await
            .unwrap_err();
        assert!(matches!(e, ServiceError::Denied(_)), "实际：{e:?}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn context_reaches_the_invoked_tool() {
        let s = RegistryServices::new(registry(), InvokePolicy::new(["read"], RiskTier::Low));
        let r = in_blocking(move || s.invoke(cx("read", r#"{"text":"hi"}"#)))
            .await
            .unwrap();
        assert!(r.ok);
        assert_eq!(r.summary, "hi@t7@/w");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn missing_required_args_are_rejected_before_execution() {
        let s = RegistryServices::new(registry(), InvokePolicy::new(["read"], RiskTier::Low));
        let e = in_blocking(move || s.invoke(cx("read", "{}")))
            .await
            .unwrap_err();
        assert!(matches!(e, ServiceError::InvalidArgs(_)), "实际：{e:?}");
        assert!(
            e.message().contains("text"),
            "要指出缺哪个参数：{}",
            e.message()
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn unknown_tool_is_invalid_args_not_a_crash() {
        let s = RegistryServices::new(registry(), InvokePolicy::new(["read"], RiskTier::Low));
        let e = in_blocking(move || s.invoke(cx("nope", "{}")))
            .await
            .unwrap_err();
        assert!(matches!(e, ServiceError::InvalidArgs(_)), "实际：{e:?}");
    }
}
