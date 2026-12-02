//! 组件工具适配：把 `wasm-host` 的 [`ToolSpec`] 接成 [`wpa_api::Tool`]。
//!
//! 这层适配**不在内核里**（R20 之前它叫 `wpa-core/src/component.rs`）。原因：
//! 内核只该认识 `Tool` 与 `Hooks` 两个 trait；"组件有工具面"是宿主的事。
//! 放在装配层后，`cargo tree -p wpa-core` 不再出现 wasmtime。
//!
//! ## 为什么要 `spawn_blocking`
//!
//! `ComponentHost::call` 是同步的（Store 需要 `&mut`，且已由宿主加锁）。
//! 直接在 async 上下文里调用会占住一个 runtime worker 长达组件超时时间，
//! 期间其它任务（含取消、UI 心跳）全部停摆。所以每次调用都甩到阻塞线程池。

use std::sync::Arc;

use async_trait::async_trait;
use serde_json::{json, Value};
use wasm_host::{ComponentHost, ComponentRequest, DetailBody, ToolSpec};
use wpa_api::{RiskTier, Tool, ToolCtx, ToolResult};

pub struct ComponentTool {
    host: Arc<ComponentHost>,
    component: String,
    spec: ToolSpec,
    schema: Value,
}

impl ComponentTool {
    /// 构造失败 = schema 不是合法 JSON。装载期就报错，不留到调用时才炸。
    pub fn new(host: Arc<ComponentHost>, component: &str, spec: ToolSpec) -> Result<Self, String> {
        let schema: Value = serde_json::from_str(&spec.input_schema).map_err(|e| {
            format!(
                "组件 `{component}` 的工具 `{}` 的 input-schema 不是合法 JSON：{e}",
                spec.name
            )
        })?;
        if !schema.is_object() {
            return Err(format!(
                "组件 `{component}` 的工具 `{}` 的 input-schema 必须是 JSON 对象",
                spec.name
            ));
        }
        Ok(Self {
            host,
            component: component.to_string(),
            spec,
            schema,
        })
    }

    pub fn component_id(&self) -> &str {
        &self.component
    }
}

#[async_trait]
impl Tool for ComponentTool {
    fn name(&self) -> &str {
        &self.spec.name
    }

    fn brief(&self) -> String {
        if self.spec.brief.trim().is_empty() {
            self.spec.description.clone()
        } else {
            self.spec.brief.clone()
        }
    }

    fn description(&self) -> String {
        if self.spec.description.trim().is_empty() {
            self.spec.brief.clone()
        } else {
            self.spec.description.clone()
        }
    }

    fn input_schema(&self) -> Value {
        self.schema.clone()
    }

    fn risk(&self) -> RiskTier {
        wpa_core::approval::parse_risk(&self.spec.risk)
    }

    async fn call(&self, ctx: &ToolCtx, args: Value) -> ToolResult {
        let host = self.host.clone();
        let id = self.component.clone();
        let tool = self.spec.name.clone();
        let args = serde_json::to_string(&args).unwrap_or_else(|_| "{}".into());

        // 把本回合的完整上下文同步给宿主：组件读到的 `turn-context` 与
        // `tools.invoke` 拿到的 `ToolCtx` 都必须来自内核，而不是组件自己声明的。
        // 回合号也要刷，否则组件在工具里存的状态会挂到上一回合。
        host.begin_call(wasm_host::CallScope {
            turn: ctx.turn,
            session_id: ctx.session_id.clone(),
            workspace_root: ctx.workspace_root.clone(),
            scope: ctx.scope.clone(),
            denylist: ctx.denylist.clone(),
            read_only: ctx.read_only,
        });

        let joined = tokio::task::spawn_blocking(move || {
            host.call(&id, ComponentRequest { tool, args })
        })
        .await;

        match joined {
            Ok(Ok(reply)) => {
                let detail = match reply.detail {
                    Some(DetailBody::Json(s)) => serde_json::from_str(&s).ok(),
                    Some(DetailBody::Text(s)) => Some(json!({ "text": s })),
                    Some(DetailBody::FileRef(f)) => Some(json!({
                        "path": f.path, "mime": f.mime, "bytes": f.bytes
                    })),
                    None => None,
                };
                let mut r = if reply.ok {
                    ToolResult::success(reply.summary)
                } else {
                    ToolResult::failure(reply.summary)
                };
                r.detail = detail;
                r.duration_ms = reply.duration_ms;
                r
            }
            // 业务错误（参数错/越权）在宿主层已经是人话（`参数错误：…`），
            // 这里只补组件名前缀；再套一层"组件调用失败"会变成
            // "组件 `x` 调用失败：组件调用失败：…"，读起来像两次故障。
            Ok(Err(wasm_host::HostError::Call(msg))) => {
                ToolResult::failure(format!("`{}` {msg}", self.component))
            }
            Ok(Err(e)) => ToolResult::failure(format!("组件 `{}` 调用失败：{e}", self.component)),
            Err(e) => ToolResult::failure(format!(
                "组件 `{}` 调用被中断（阻塞任务失败）：{e}",
                self.component
            )),
        }
    }
}

/// 把一个已装载组件的工具全部接进注册表。
///
/// 返回接入了几个。组件不存在/工具面读不出来时返回错误——不静默当"零个工具"，
/// 否则用户会看到"组件装好了但模型从不调用它"，且没有任何线索。
///
/// 这段逻辑原先在 `wpa-core` 的 `Agent::add_component_tools`，R20 上移到此：
/// 内核不该知道"组件有工具面"，它只该接收已经构造好的 `Arc<dyn Tool>`。
pub fn install_component_tools(
    agent: &mut wpa_core::Agent,
    host: &Arc<ComponentHost>,
    id: &str,
) -> Result<usize, wpa_core::AgentError> {
    let specs = host
        .tools(id)
        .map_err(|e| wpa_core::AgentError::Component(format!("{id}: {e}")))?;
    let mut n = 0;
    for spec in specs {
        let tool = ComponentTool::new(host.clone(), id, spec)
            .map_err(wpa_core::AgentError::Component)?;
        agent.add_tool(Arc::new(tool))?;
        n += 1;
    }
    Ok(n)
}
