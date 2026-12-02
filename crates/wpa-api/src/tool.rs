//! 最小工具契约：内核内置工具与 WASM 组件工具的共同形状。
//!
//! 一个工具只有四件事要回答：叫什么、什么时候用、参数长什么样、执行结果是什么。
//! 内置的 `read` / `write` / `edit` / `bash` 与组件导出的 `kb.search` 实现同一个
//! trait——**执行来源不同，形状必须相同**，否则注册表、提示词、审批链都要分叉。
//!
//! ## fail-closed 约定
//!
//! [`ToolCtx`] 里的 `workspace_root` 为 `None` 时，文件类工具必须**拒绝执行**
//! 而不是回落到进程当前目录——否则一个未配置工作区的会话会静默获得整个磁盘。

use std::path::PathBuf;

use async_trait::async_trait;
use serde_json::Value;

use crate::risk::RiskTier;

/// 一个可被 Agent 调用的工具。
#[async_trait]
pub trait Tool: Send + Sync + 'static {
    /// 全局唯一名（`read` / `kb.search` / `todo`）。重名由注册表拒绝，不做静默覆盖。
    fn name(&self) -> &str;

    /// 一句话说明，进系统提示词的工具清单（必须能让模型判断"什么时候用"）。
    fn brief(&self) -> String;

    /// 完整说明，进 function-calling 的 `description`。默认等于 `brief`。
    fn description(&self) -> String {
        self.brief()
    }

    /// JSON Schema（OpenAI function-calling 规范）。
    fn input_schema(&self) -> Value;

    /// 静态典型风险档位（展示用）。
    fn risk(&self) -> RiskTier {
        RiskTier::Low
    }

    /// 参数级风险——审批判定的**真正依据**。
    ///
    /// 默认回落静态档位；有动态判定的工具（如 `bash` 按命令内容）必须覆写。
    fn risk_for(&self, _args: &Value) -> RiskTier {
        self.risk()
    }

    /// 执行一次调用。实现方负责截断输出（给模型的内容要有上限）。
    async fn call(&self, ctx: &ToolCtx, args: Value) -> ToolResult;
}

/// 按 JSON Schema 的 `required` 检查缺参，返回缺失的字段名。
///
/// 放在契约层而不是各调用方：注册表（直接调用）与 `use`（转调）必须用**同一套**
/// 判定，否则"直接调会报缺参、转调却拿着空值跑一遍"——静默执行比报错危险。
///
/// `null` 视为缺失（模型常用 `null` 表示"这个字段我不给"）。
pub fn missing_required(schema: &Value, args: &Value) -> Vec<String> {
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

/// 一次工具调用的上下文。**纯数据**：不持有任何运行时句柄，
/// 这样 `wpa-api` 仍然可以被独立 workspace 的树引用。
#[derive(Debug, Clone, Default)]
pub struct ToolCtx {
    pub session_id: String,
    /// 当前回合序号，从 1 计。
    pub turn: u64,
    /// 工作区根目录。`None` = 未配置，文件类工具必须拒绝（fail-closed）。
    pub workspace_root: Option<PathBuf>,
    /// 授权目标清单（空 = 未声明）。
    pub scope: Vec<String>,
    /// 拒绝清单，优先级高于 `scope`。
    pub denylist: Vec<String>,
    /// 只读会话：写类工具必须拒绝，而不是"尽力而为"。
    pub read_only: bool,
}

impl ToolCtx {
    pub fn new(session_id: impl Into<String>) -> Self {
        Self {
            session_id: session_id.into(),
            turn: 0,
            workspace_root: None,
            scope: Vec::new(),
            denylist: Vec::new(),
            read_only: false,
        }
    }

    pub fn with_root(mut self, root: impl Into<PathBuf>) -> Self {
        self.workspace_root = Some(root.into());
        self
    }

    pub fn with_turn(mut self, turn: u64) -> Self {
        self.turn = turn;
        self
    }

    pub fn with_scope(mut self, scope: Vec<String>) -> Self {
        self.scope = scope;
        self
    }

    pub fn with_denylist(mut self, denylist: Vec<String>) -> Self {
        self.denylist = denylist;
        self
    }

    pub fn read_only(mut self, yes: bool) -> Self {
        self.read_only = yes;
        self
    }
}

/// 工具执行结果。
///
/// `content` 是给模型看的正文（已截断）；`detail` 是给报告/审计的结构化明细，
/// 两者分开的好处是：截断不会破坏审计数据。
#[derive(Debug, Clone, Default)]
pub struct ToolResult {
    pub ok: bool,
    pub content: String,
    pub detail: Option<Value>,
    pub duration_ms: u64,
}

impl ToolResult {
    pub fn success(content: impl Into<String>) -> Self {
        Self {
            ok: true,
            content: content.into(),
            detail: None,
            duration_ms: 0,
        }
    }

    pub fn failure(content: impl Into<String>) -> Self {
        Self {
            ok: false,
            content: content.into(),
            detail: None,
            duration_ms: 0,
        }
    }

    pub fn with_detail(mut self, detail: Value) -> Self {
        self.detail = Some(detail);
        self
    }

    pub fn with_duration(mut self, ms: u64) -> Self {
        self.duration_ms = ms;
        self
    }
}
