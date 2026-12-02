//! 旧内核 48 项断言的行为基线（P0-4）。
//!
//! 背景：`agent-core` 的 48 项测试是删掉旧内核之前唯一的回归参照。绝大部分
//! 行为按设计外移成了组件（经验库、技能目录、/recall、网络目标范围校验），
//! 不能搬进内核——搬进来就等于把旧胖核心原样养回来。这里是**经判定后确认
//! 必须由内核自己守住**的那部分，逐条落成断言。
//!
//! 每项断言都对应旧内核的一处行为；判定为"该外移到组件"的那些不在这里，
//! 因为搬进内核等于把旧胖核心原样养回来。

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use base_llm::{
    ChatMessage, Completion, CompletionUsage, LlmError, LlmProvider, ToolCall, ToolSchema,
};
use serde_json::{json, Value};
use wpa_api::{RiskTier, Tool, ToolCtx, ToolResult};
use wpa_core::tools::truncate as truncate_tool_output;
use wpa_core::{Agent, AgentError};

// ---------------------------------------------------------------------------
// 脚手架
// ---------------------------------------------------------------------------

struct Script {
    steps: Mutex<VecDeque<Completion>>,
    seen: Mutex<Vec<Vec<ChatMessage>>>,
}

impl Script {
    fn new(steps: Vec<Completion>) -> Arc<Self> {
        Arc::new(Self {
            steps: Mutex::new(steps.into()),
            seen: Mutex::new(Vec::new()),
        })
    }

    fn requests(&self) -> Vec<Vec<ChatMessage>> {
        self.seen.lock().unwrap().clone()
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

fn calls(items: &[(&str, Value)]) -> Completion {
    Completion {
        content: None,
        tool_calls: items
            .iter()
            .enumerate()
            .map(|(i, (name, args))| ToolCall {
                id: format!("call-{i}"),
                name: (*name).to_string(),
                arguments: args.to_string(),
            })
            .collect(),
        usage: CompletionUsage::default(),
        reasoning: None,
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
        _tools: &[ToolSchema],
    ) -> Result<Completion, LlmError> {
        self.seen.lock().unwrap().push(messages.to_vec());
        self.steps
            .lock()
            .unwrap()
            .pop_front()
            .ok_or_else(|| LlmError::Config("脚本里没有更多回复了".into()))
    }
}

static SEQ: AtomicU64 = AtomicU64::new(0);

fn workspace(tag: &str) -> PathBuf {
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let base = std::env::var("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target"));
    let dir = base.join("test-tmp").join(format!("wpa-baseline-{tag}-{n}"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::canonicalize(&dir).unwrap()
}

/// 计数工具：记录被调用次数，可选在首次调用时置取消标志。
///
/// 用它验证"批量工具调用中途停止"——真正的 `read` 跑得太快，来不及在两次
/// 调用之间置位；用一个可控工具才能稳定复现这个时序。
struct Probe {
    name: &'static str,
    hits: Arc<AtomicUsize>,
    cancel: Option<Arc<AtomicBool>>,
    /// 参数是否必填（用于缺参断言）。
    require: Option<&'static str>,
}

#[async_trait]
impl Tool for Probe {
    fn name(&self) -> &str {
        self.name
    }
    fn brief(&self) -> String {
        format!("探针 {}", self.name)
    }
    fn input_schema(&self) -> Value {
        match self.require {
            Some(k) => json!({"type": "object", "required": [k]}),
            None => json!({"type": "object"}),
        }
    }
    fn risk(&self) -> RiskTier {
        RiskTier::None
    }
    async fn call(&self, _ctx: &ToolCtx, _args: Value) -> ToolResult {
        self.hits.fetch_add(1, Ordering::SeqCst);
        if let Some(c) = &self.cancel {
            c.store(true, Ordering::SeqCst);
        }
        ToolResult::success("probe-ok")
    }
}

// ---------------------------------------------------------------------------
// 1. 取消：不写历史、不占轮次（旧：cancelled_turn_skips_history_and_rolls_back_turn_no）
// ---------------------------------------------------------------------------

#[tokio::test]
async fn cancel_before_turn_leaves_no_trace() {
    let script = Script::new(vec![text("不应被调用")]);
    let mut agent = Agent::new(script.clone());
    let token = agent.cancel_token();
    token.store(true, Ordering::SeqCst);

    let err = agent.turn("你好").await.expect_err("置位取消后必须直接退出");
    assert!(matches!(err, AgentError::Cancelled), "实际：{err:?}");
    assert!(
        script.requests().is_empty(),
        "已取消的回合不得发起 LLM 请求（那是在白花钱）"
    );
    assert_eq!(agent.turn_no(), 0, "取消不占轮次");
    assert!(agent.history().is_empty(), "取消不写历史");

    // 清掉标志后必须能继续工作——否则一次误点"停止"会把会话废掉。
    token.store(false, Ordering::SeqCst);
    agent.turn("继续").await.expect("清除取消后应正常");
    assert_eq!(agent.turn_no(), 1);
}

// ---------------------------------------------------------------------------
// 2. 取消：批量调用中途停止，剩余工具不再执行
// ---------------------------------------------------------------------------

#[tokio::test]
async fn cancel_mid_turn_stops_remaining_tool_calls() {
    let token = Arc::new(AtomicBool::new(false));
    let first_hits = Arc::new(AtomicUsize::new(0));
    let second_hits = Arc::new(AtomicUsize::new(0));

    let script = Script::new(vec![
        // 一次响应里请求两个工具；第一个执行时置位取消。
        calls(&[("probe.first", json!({})), ("probe.second", json!({}))]),
        text("不该走到这里"),
    ]);
    let mut agent = Agent::new(script.clone()).with_cancel_token(token.clone());
    agent
        .add_tool(Arc::new(Probe {
            name: "probe.first",
            hits: first_hits.clone(),
            cancel: Some(token.clone()),
            require: None,
        }))
        .unwrap();
    agent
        .add_tool(Arc::new(Probe {
            name: "probe.second",
            hits: second_hits.clone(),
            cancel: None,
            require: None,
        }))
        .unwrap();

    let err = agent.turn("同时跑两个").await.expect_err("应在中途取消");
    assert!(matches!(err, AgentError::Cancelled), "实际：{err:?}");
    assert_eq!(first_hits.load(Ordering::SeqCst), 1, "第一个工具应已执行");
    assert_eq!(
        second_hits.load(Ordering::SeqCst),
        0,
        "取消后剩余工具不得执行"
    );
}

// ---------------------------------------------------------------------------
// 3. 缺必填参数：执行前拒绝（旧：missing_required_argument_is_rejected）
// ---------------------------------------------------------------------------

#[tokio::test]
async fn missing_required_argument_is_rejected_before_execution() {
    let root = workspace("required");
    let hits = Arc::new(AtomicUsize::new(0));
    let script = Script::new(vec![
        // 参数合法但缺必填字段 `text`。
        calls(&[("probe.need_text", json!({}))]),
        text("收到"),
    ]);
    let mut agent = Agent::new(script.clone()).with_root(&root);
    agent
        .add_tool(Arc::new(Probe {
            name: "probe.need_text",
            hits: hits.clone(),
            cancel: None,
            require: Some("text"),
        }))
        .unwrap();

    agent.turn("试试").await.expect("回合本身应正常结束");
    assert_eq!(hits.load(Ordering::SeqCst), 0, "缺参不得执行工具");
    let reqs = script.requests();
    let tool_msg = reqs[1]
        .iter()
        .rev()
        .find(|m| m.role == base_llm::ChatRole::Tool)
        .expect("应有 tool 消息");
    assert!(
        tool_msg.content.contains("缺少必填参数") && tool_msg.content.contains("text"),
        "错误必须指名缺了哪个字段：{}",
        tool_msg.content
    );
}

// ---------------------------------------------------------------------------
// 4. 畸形 JSON：fail-closed 不执行（旧：malformed_arguments_are_rejected）
// ---------------------------------------------------------------------------

#[tokio::test]
async fn malformed_arguments_are_rejected() {
    let hits = Arc::new(AtomicUsize::new(0));
    let bad = Completion {
        content: None,
        tool_calls: vec![ToolCall {
            id: "call-bad".into(),
            name: "probe.json".into(),
            arguments: r#"{"text": "#.into(),
        }],
        usage: CompletionUsage::default(),
        reasoning: None,
    };
    let script = Script::new(vec![bad, text("收到")]);
    let mut agent = Agent::new(script.clone());
    agent
        .add_tool(Arc::new(Probe {
            name: "probe.json",
            hits: hits.clone(),
            cancel: None,
            require: None,
        }))
        .unwrap();

    agent.turn("坏参数").await.expect("回合应能继续");
    assert_eq!(hits.load(Ordering::SeqCst), 0, "畸形参数不得执行");
    let reqs = script.requests();
    let tool_msg = reqs[1]
        .iter()
        .rev()
        .find(|m| m.role == base_llm::ChatRole::Tool)
        .unwrap();
    assert!(tool_msg.content.contains("不是合法 JSON"), "{}", tool_msg.content);
}

// ---------------------------------------------------------------------------
// 5. 未知工具：如实报错（旧：hidden_tool_is_rejected_at_execution_gate）
// ---------------------------------------------------------------------------

#[tokio::test]
async fn unknown_tool_is_reported_not_executed() {
    let script = Script::new(vec![
        calls(&[("ghost.tool", json!({"host": "127.0.0.1"}))]),
        text("收到"),
    ]);
    let mut agent = Agent::new(script.clone());
    agent.turn("调用不存在的工具").await.expect("回合应能继续");

    let reqs = script.requests();
    let tool_msg = reqs[1]
        .iter()
        .rev()
        .find(|m| m.role == base_llm::ChatRole::Tool)
        .unwrap();
    assert!(
        tool_msg.content.contains("未注册") || tool_msg.content.contains("不存在"),
        "必须如实告知工具不存在，而不是假装执行成功：{}",
        tool_msg.content
    );
}

// ---------------------------------------------------------------------------
// 6. 截断：头尾都保留（旧：trim_detail_keeps_head_and_tail）
// ---------------------------------------------------------------------------

#[test]
fn truncate_keeps_head_and_tail() {
    // 中间一段独特的标记必须被砍，头尾标记必须都在。
    // 头部要塞满 head 预算（2/3 × 400 ≈ 266），否则"头"里会混进中间段，
    // 断言就会误判成"实现没砍中间"。
    let head = format!("HEADMARK{}", "h".repeat(300));
    let middle = "MIDDLEMARK".repeat(400);
    let tail = format!("{}{}", "t".repeat(300), "TAILMARK");
    let long = format!("{head}{middle}{tail}");

    let out = truncate_tool_output(&long, 400);
    assert!(out.contains("HEADMARK"), "头部必须保留");
    assert!(out.contains("TAILMARK"), "尾部必须保留（报错通常在末尾）");
    assert!(!out.contains("MIDDLEMARK"), "中间应被砍掉");
    assert!(out.contains("已截断"), "必须显式说明被截断了");
}

// ---------------------------------------------------------------------------
// 8. 一次响应多个工具：结果按请求顺序回填（旧：parallel_tools_execute_and_fill_in_order）
// ---------------------------------------------------------------------------

#[tokio::test]
async fn tool_results_keep_request_order() {
    let script = Script::new(vec![
        calls(&[
            ("probe.a", json!({"n": 1})),
            ("probe.b", json!({"n": 2})),
            ("probe.c", json!({"n": 3})),
        ]),
        text("汇总完成"),
    ]);
    let mut agent = Agent::new(script.clone());
    let hits = Arc::new(AtomicUsize::new(0));
    for name in ["probe.a", "probe.b", "probe.c"] {
        agent
            .add_tool(Arc::new(Probe {
                name: leak(name),
                hits: hits.clone(),
                cancel: None,
                require: None,
            }))
            .unwrap();
    }

    agent.turn("三个一起跑").await.expect("回合应正常");
    assert_eq!(hits.load(Ordering::SeqCst), 3, "三个工具都应执行");

    // 第二次请求里，tool 消息的 tool_call_id 必须严格按请求顺序出现。
    // 这条是防回归用的：一旦内核为了提速改成并发执行，顺序会先崩在这里。
    let reqs = script.requests();
    let ids: Vec<&str> = reqs[1]
        .iter()
        .filter_map(|m| m.tool_call_id.as_deref())
        .collect();
    assert_eq!(ids, vec!["call-0", "call-1", "call-2"], "结果必须按请求顺序回填");
}

/// 把运行期字符串提升成 `&'static str`（仅测试用，进程内泄漏可忽略）。
fn leak(s: &str) -> &'static str {
    Box::leak(s.to_string().into_boxed_str())
}

// ---------------------------------------------------------------------------
// 7. 取消后状态一致性：历史与轮次都不受影响
// ---------------------------------------------------------------------------

#[tokio::test]
async fn cancel_after_successful_turn_keeps_previous_history() {
    let script = Script::new(vec![text("第一轮答复"), text("不应被调用")]);
    let mut agent = Agent::new(script);
    agent.turn("第一轮").await.expect("第一轮正常");
    let before = agent.history().len();
    assert!(before > 0);

    let token = agent.cancel_token();
    token.store(true, Ordering::SeqCst);
    assert!(agent.turn("第二轮").await.is_err());

    assert_eq!(agent.history().len(), before, "已完成的回合不得被取消影响");
    assert_eq!(agent.turn_no(), 1, "轮次回滚到取消前");
}
