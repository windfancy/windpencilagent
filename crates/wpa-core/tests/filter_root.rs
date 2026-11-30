//! 工具面过滤 + 工作区根逐轮解析（P4-2a 剩余三件里的两件）。
//!
//! 这两件事在旧链路里都是"装配期一次性算好"，代价是：
//! - 阶段推进后工具面只能单向收缩（裁掉的回不来）；
//! - `ws.switch` 之后必须重建整个会话才生效。
//!
//! 测试守三条：
//! 1. 过滤对**模型可见面**与**调用现场**同时生效（看得见 = 调得动）；
//! 2. 过滤可以在回合之间换（不是一次定死）；
//! 3. 根解析每回合跑，返回 `None` 时真的变成"没有工作区"（fail-closed）。

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use base_llm::{
    ChatMessage, ChatRole, Completion, CompletionUsage, LlmError, LlmProvider, ToolCall,
    ToolSchema,
};
use serde_json::{json, Value};
use wpa_api::{Tool, ToolCtx, ToolResult};
use wpa_core::{Agent, AllowSet, SwitchableRoot, SwitchableSet};

// ---------------------------------------------------------------------------
// 脚手架
// ---------------------------------------------------------------------------

struct Script {
    steps: Mutex<VecDeque<Completion>>,
    seen: Mutex<Vec<Vec<ChatMessage>>>,
    tools_seen: Mutex<Vec<Vec<String>>>,
}

impl Script {
    fn new(steps: Vec<Completion>) -> Arc<Self> {
        Arc::new(Self {
            steps: Mutex::new(steps.into()),
            seen: Mutex::new(Vec::new()),
            tools_seen: Mutex::new(Vec::new()),
        })
    }

    fn last_tools(&self) -> Vec<String> {
        self.tools_seen.lock().unwrap().last().cloned().unwrap_or_default()
    }

    fn last_system(&self) -> String {
        let req = self.seen.lock().unwrap().last().cloned().unwrap_or_default();
        req.iter()
            .find(|m| m.role == ChatRole::System)
            .map(|m| m.content.clone())
            .unwrap_or_default()
    }
}

#[async_trait]
impl LlmProvider for Script {
    fn provider_name(&self) -> &str {
        "script"
    }
    fn model(&self) -> &str {
        "script-model"
    }
    async fn complete(
        &self,
        messages: &[ChatMessage],
        tools: &[ToolSchema],
    ) -> Result<Completion, LlmError> {
        self.seen.lock().unwrap().push(messages.to_vec());
        self.tools_seen
            .lock()
            .unwrap()
            .push(tools.iter().map(|t| t.name.clone()).collect());
        self.steps
            .lock()
            .unwrap()
            .pop_front()
            .ok_or_else(|| LlmError::Config("脚本里没有更多回复了".into()))
    }
}

fn text(t: &str) -> Completion {
    Completion {
        content: Some(t.to_string()),
        tool_calls: Vec::new(),
        usage: CompletionUsage::default(),
        reasoning: None,
    }
}

fn call_tool(name: &str) -> Completion {
    Completion {
        content: None,
        tool_calls: vec![ToolCall {
            id: format!("call-{name}"),
            name: name.to_string(),
            arguments: "{}".into(),
        }],
        usage: CompletionUsage::default(),
        reasoning: None,
    }
}

/// 记录每次调用看到的工作区根。
struct RootProbe {
    seen: Arc<Mutex<Vec<Option<PathBuf>>>>,
}

#[async_trait]
impl Tool for RootProbe {
    fn name(&self) -> &str {
        "probe.root"
    }
    fn brief(&self) -> String {
        "记录本回合的工作区根".into()
    }
    fn input_schema(&self) -> Value {
        json!({"type": "object"})
    }
    async fn call(&self, ctx: &ToolCtx, _args: Value) -> ToolResult {
        self.seen.lock().unwrap().push(ctx.workspace_root.clone());
        ToolResult::success("ok")
    }
}

fn tmp(tag: &str) -> PathBuf {
    let base = std::env::var("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target"));
    let d = base.join("test-tmp").join(format!("wpacore-{tag}"));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

// ---------------------------------------------------------------------------
// 1. 过滤：模型可见面
// ---------------------------------------------------------------------------

#[tokio::test]
async fn filter_hides_tools_from_both_schema_list_and_prompt() {
    let script = Script::new(vec![text("好")]);
    let mut agent = Agent::new(script.clone())
        .with_builtin_tools()
        .unwrap()
        .with_tool_filter(Arc::new(AllowSet::new(["read"])));

    agent.turn("看看").await.unwrap();

    assert_eq!(script.last_tools(), vec!["read".to_string()], "只该下发 read");
    let sys = script.last_system();
    assert!(sys.contains("`read`"), "工具清单里应有 read：{sys}");
    assert!(!sys.contains("`bash`"), "被过滤的工具不该出现在清单里：{sys}");
}

#[tokio::test]
async fn no_filter_means_everything_is_visible() {
    let script = Script::new(vec![text("好")]);
    let mut agent = Agent::new(script.clone()).with_builtin_tools().unwrap();
    agent.turn("看看").await.unwrap();
    let mut names = script.last_tools();
    names.sort();
    assert_eq!(names, vec!["bash", "edit", "read", "write"]);
}

// ---------------------------------------------------------------------------
// 2. 过滤：调用现场
// ---------------------------------------------------------------------------

#[tokio::test]
async fn calling_a_hidden_tool_is_refused_with_the_right_reason() {
    // 模型"记得"bash，但本轮工具面里只有 read。
    let script = Script::new(vec![call_tool("bash"), text("换个办法")]);
    let mut agent = Agent::new(script.clone())
        .with_builtin_tools()
        .unwrap()
        .with_tool_filter(Arc::new(AllowSet::new(["read"])));

    let out = agent.turn("试试").await.expect("回合本身应成功");
    assert_eq!(out.tool_calls, 1);

    let tool_msg = agent
        .history()
        .iter()
        .find(|m| m.role == ChatRole::Tool)
        .expect("应有工具回执");
    assert!(
        tool_msg.content.contains("不在本轮可用工具面内"),
        "必须说清是工具面限制而不是名字写错：{}",
        tool_msg.content
    );
    assert!(
        !tool_msg.content.contains("不存在"),
        "不能说成'工具不存在'——那会让模型反复改名重试：{}",
        tool_msg.content
    );
}

// ---------------------------------------------------------------------------
// 3. 过滤可换（阶段推进/回退都成立）
// ---------------------------------------------------------------------------

#[tokio::test]
async fn switchable_filter_takes_effect_on_the_next_turn() {
    let script = Script::new(vec![text("一"), text("二")]);
    let filter = SwitchableSet::new();
    let mut agent = Agent::new(script.clone())
        .with_builtin_tools()
        .unwrap()
        .with_tool_filter(filter.clone());

    agent.turn("第一轮").await.unwrap();
    assert_eq!(script.last_tools().len(), 4, "未设过滤时全可见");

    filter.set(["read", "bash"]);
    agent.turn("第二轮").await.unwrap();
    let mut now = script.last_tools();
    now.sort();
    assert_eq!(now, vec!["bash", "read"], "换过滤后下一轮立即生效");

    // 回退：证明不是单向收缩
    filter.set_all();
    let script2 = Script::new(vec![text("三")]);
    let mut agent2 = Agent::new(script2.clone())
        .with_builtin_tools()
        .unwrap()
        .with_tool_filter(filter.clone());
    agent2.turn("第三轮").await.unwrap();
    assert_eq!(script2.last_tools().len(), 4, "放开过滤后应恢复全可见");
}

// ---------------------------------------------------------------------------
// 4. 工作区根逐轮解析
// ---------------------------------------------------------------------------

#[tokio::test]
async fn root_resolver_applies_per_turn_and_supports_switching() {
    let a = tmp("root-a");
    let b = tmp("root-b");
    let resolver = SwitchableRoot::new(Some(a.clone()));

    let seen = Arc::new(Mutex::new(Vec::new()));
    let script = Script::new(vec![call_tool("probe.root"), text("好"), call_tool("probe.root"), text("好")]);

    let mut agent = Agent::new(script)
        .with_tool_filter(Arc::new(AllowSet::new(["probe.root"])))
        .with_root_resolver(resolver.clone());
    agent
        .add_tool(Arc::new(RootProbe { seen: seen.clone() }))
        .unwrap();

    agent.turn("第一轮").await.unwrap();
    resolver.switch(Some(b.clone()));
    agent.turn("第二轮").await.unwrap();

    let got = seen.lock().unwrap().clone();
    assert_eq!(got.len(), 2);
    assert_eq!(
        got[0].as_deref(),
        Some(std::fs::canonicalize(&a).unwrap().as_path()),
        "第一轮用 A"
    );
    assert_eq!(
        got[1].as_deref(),
        Some(std::fs::canonicalize(&b).unwrap().as_path()),
        "切换后下一轮用 B（不重建 Agent）"
    );
}

#[tokio::test]
async fn resolver_returning_none_clears_the_root_instead_of_keeping_the_old_one() {
    let a = tmp("root-none");
    let resolver = SwitchableRoot::new(Some(a.clone()));
    let seen = Arc::new(Mutex::new(Vec::new()));
    let script = Script::new(vec![call_tool("probe.root"), text("好"), call_tool("probe.root"), text("好")]);

    let mut agent = Agent::new(script)
        .with_tool_filter(Arc::new(AllowSet::new(["probe.root"])))
        .with_root_resolver(resolver.clone());
    agent
        .add_tool(Arc::new(RootProbe { seen: seen.clone() }))
        .unwrap();

    agent.turn("有空间").await.unwrap();
    resolver.switch(None::<PathBuf>);
    agent.turn("无空间").await.unwrap();

    let got = seen.lock().unwrap().clone();
    assert!(got[0].is_some());
    assert!(
        got[1].is_none(),
        "切到无空间必须真的变成 None（fail-closed），不能退回旧根：{got:?}"
    );
    assert!(agent.workspace_root().is_none());
}

#[tokio::test]
async fn without_a_resolver_the_static_root_stays() {
    let a = tmp("root-static");
    let seen = Arc::new(Mutex::new(Vec::new()));
    let script = Script::new(vec![call_tool("probe.root"), text("好")]);
    let mut agent = Agent::new(script)
        .with_root(a.clone())
        .with_tool_filter(Arc::new(AllowSet::new(["probe.root"])));
    agent
        .add_tool(Arc::new(RootProbe { seen: seen.clone() }))
        .unwrap();
    agent.turn("x").await.unwrap();
    assert_eq!(
        seen.lock().unwrap()[0].as_deref(),
        Some(std::fs::canonicalize(&a).unwrap().as_path())
    );
}
