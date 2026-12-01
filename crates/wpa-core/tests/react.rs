//! ReAct 主循环的端到端断言：用脚本化 provider 驱动，真实的工具与真实组件钩子。
//!
//! 覆盖四条主链路：
//! 1. 不调工具 → 直接回答；
//! 2. 调工具 → 结果回注 → 再回答；
//! 3. 高危工具 → 审批拒绝时不执行、不落盘；
//! 4. 组件钩子 deny → 工具根本不执行，且 follow-up 进下一回合上下文。

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use base_llm::{ChatMessage, ChatRole, Completion, CompletionUsage, LlmError, LlmProvider, ToolCall, ToolSchema};
use serde_json::json;
use wpa_core::{Agent, AgentConfig, AgentError, AgentEvent, AllowList, DenyAll};

// ---------------------------------------------------------------------------
// 脚本化 provider
// ---------------------------------------------------------------------------

struct Script {
    steps: Mutex<VecDeque<Completion>>,
    seen: Mutex<Vec<Vec<ChatMessage>>>,
    seen_tools: Mutex<Vec<Vec<String>>>,
}

impl Script {
    fn new(steps: Vec<Completion>) -> Arc<Self> {
        Arc::new(Self {
            steps: Mutex::new(steps.into()),
            seen: Mutex::new(Vec::new()),
            seen_tools: Mutex::new(Vec::new()),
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

fn calls(items: &[(&str, serde_json::Value)]) -> Completion {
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
        tools: &[ToolSchema],
    ) -> Result<Completion, LlmError> {
        self.seen.lock().unwrap().push(messages.to_vec());
        self.seen_tools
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

// ---------------------------------------------------------------------------
// 工具
// ---------------------------------------------------------------------------

static SEQ: AtomicU64 = AtomicU64::new(0);

fn workspace(tag: &str) -> PathBuf {
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    // target/ 而非 %TEMP%：沙箱里的系统临时目录可能不可写。
    let base = std::env::var("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target"));
    let dir = base.join("test-tmp").join(format!("wpa-react-{tag}-{n}"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::canonicalize(&dir).unwrap()
}

fn last_tool_message(req: &[ChatMessage]) -> &ChatMessage {
    req.iter()
        .rev()
        .find(|m| m.role == ChatRole::Tool)
        .expect("请求里应当有 tool 消息")
}

/// 往 wasm 末尾追加 `wpa.manifest` custom section。
///
/// 夹具二进制由组件源码编译而来，清单是**装载时注入**的（与生产一致：
/// 组件作者写清单，构建期打进 custom section）。
fn inject_manifest(mut wasm: Vec<u8>, json: &str) -> Vec<u8> {
    const NAME: &str = "wpa.manifest";
    let mut payload = Vec::new();
    payload.push(NAME.len() as u8);
    payload.extend_from_slice(NAME.as_bytes());
    payload.extend_from_slice(json.as_bytes());

    wasm.push(0x00);
    let mut len = payload.len();
    loop {
        let mut b = (len & 0x7f) as u8;
        len >>= 7;
        if len != 0 {
            b |= 0x80;
        }
        wasm.push(b);
        if len == 0 {
            break;
        }
    }
    wasm.extend_from_slice(&payload);
    wasm
}

fn guard_manifest() -> &'static str {
    r#"{"id":"guard.destructive","name":"拦截","version":"0.1.0","abi":"wpa@1.0.0",
        "sandbox":"standard","description":"纯钩子组件","capabilities":[],
        "depends-on":[],"phases":[],"hook-priority":10}"#
}

// ---------------------------------------------------------------------------
// 用例
// ---------------------------------------------------------------------------

#[tokio::test]
async fn plain_answer_does_not_touch_tools() {
    let root = workspace("plain");
    let p = Script::new(vec![text("好的，不需要工具")]);
    let mut agent = Agent::new(p.clone())
        .with_root(&root)
        .with_builtin_tools()
        .unwrap();

    let out = agent.turn("你好").await.unwrap();
    assert_eq!(out.text, "好的，不需要工具");
    assert_eq!(out.steps, 1);
    assert_eq!(out.tool_calls, 0);

    let req = &p.requests()[0];
    assert_eq!(req[0].role, ChatRole::System);
    assert!(req[0].content.contains("可用工具"), "系统提示词要带工具清单");
    assert!(req[0].content.contains("`read`"), "内置工具应出现在清单里");
}

#[tokio::test]
async fn tool_result_flows_back_into_next_request() {
    let root = workspace("read-back");
    std::fs::write(root.join("a.txt"), "hello-tool\n").unwrap();

    let p = Script::new(vec![
        calls(&[("read", json!({"path": "a.txt"}))]),
        text("文件内容已读到"),
    ]);
    let mut agent = Agent::new(p.clone())
        .with_root(&root)
        .with_builtin_tools()
        .unwrap();

    let out = agent.turn("读一下 a.txt").await.unwrap();
    assert_eq!(out.tool_calls, 1);
    assert_eq!(out.steps, 2);

    let reqs = p.requests();
    assert_eq!(reqs.len(), 2);
    let tool_msg = last_tool_message(&reqs[1]);
    assert!(
        tool_msg.content.contains("hello-tool"),
        "工具结果必须回注给模型：{}",
        tool_msg.content
    );
    assert_eq!(tool_msg.tool_call_id.as_deref(), Some("call-0"));
}

#[tokio::test]
async fn high_risk_tool_without_approval_channel_is_not_executed() {
    let root = workspace("approval");
    let p = Script::new(vec![
        calls(&[("bash", json!({"command": "echo hi > out.txt"}))]),
        text("命令未执行"),
    ]);
    // 默认审批策略是 DenyAll。
    let mut agent = Agent::new(p.clone())
        .with_root(&root)
        .with_builtin_tools()
        .unwrap();

    let out = agent.turn("写个文件").await.unwrap();
    assert_eq!(out.tool_calls, 1);
    let reqs = p.requests();
    let tool_msg = last_tool_message(&reqs[1]);
    assert!(
        tool_msg.content.contains("未获审批"),
        "应如实回报未获审批：{}",
        tool_msg.content
    );
    assert!(!root.join("out.txt").exists(), "被拒的命令绝不能落盘");
}

#[tokio::test]
async fn allow_list_lets_listed_tool_run() {
    let root = workspace("allowlist");
    let p = Script::new(vec![
        calls(&[("bash", json!({"command": "echo allowed"}))]),
        text("done"),
    ]);
    let mut agent = Agent::new(p.clone())
        .with_root(&root)
        .with_builtin_tools()
        .unwrap()
        .with_approval(Arc::new(AllowList::new(["bash"])));

    let out = agent.turn("跑一下").await.unwrap();
    assert_eq!(out.tool_calls, 1);
    let reqs = p.requests();
    let tool_msg = last_tool_message(&reqs[1]);
    assert!(
        tool_msg.content.contains("allowed"),
        "白名单工具应真实执行：{}",
        tool_msg.content
    );
}

#[tokio::test]
async fn component_deny_stops_the_tool_and_injects_follow_up() {
    let root = workspace("guard");
    let wasm = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../wasm-host/tests/fixtures/guard.wasm");
    assert!(wasm.exists(), "缺少夹具：{}", wasm.display());

    let host = Arc::new(
        wasm_host::ComponentHost::new(
            wasm_host::HostConfig::default(),
            Arc::new(wasm_host::NullAudit),
        )
        .unwrap(),
    );
    let dir = workspace("guard-copy");
    let path = dir.join("guard.wasm");
    std::fs::write(
        &path,
        inject_manifest(std::fs::read(&wasm).unwrap(), guard_manifest()),
    )
    .unwrap();
    host.load(&path).unwrap();

    let p = Script::new(vec![
        calls(&[("bash", json!({"command": "rm -rf build"}))]),
        text("我不会执行破坏性命令"),
        text("第二轮"),
    ]);
    let mut agent = Agent::new(p.clone())
        .with_root(&root)
        .with_host(host)
        .with_builtin_tools()
        .unwrap()
        // 审批放行，确保拦截确实来自组件而不是审批层。
        .with_approval(Arc::new(AllowList::new(["bash"])));

    let out = agent.turn("清一下构建目录").await.unwrap();
    assert_eq!(out.tool_calls, 1);
    let reqs = p.requests();
    let tool_msg = last_tool_message(&reqs[1]);
    assert!(
        tool_msg.content.contains("被组件拒绝"),
        "组件 deny 必须拦住工具：{}",
        tool_msg.content
    );

    // guard 在 turn-start 里通过 session 资源读回合号并写入注记，
    // 内核应把注记并进系统提示词——这是"组件能读到宿主状态"的证据。
    let reqs = p.requests();
    let second = reqs.get(1).expect("应有第二次请求");
    assert!(
        second[0].content.contains("第 1 回合"),
        "组件注记未进入上下文：{}",
        second[0].content
    );

    // turn-end 的 follow-up 在下一回合开头注入，这里跑第二轮来验证它真的进了上下文。
    agent.turn("继续").await.unwrap();
    let reqs = p.requests();
    let third = reqs.last().unwrap();
    assert!(
        third
            .iter()
            .any(|m| m.content.contains("建议复核文件改动")),
        "guard 的 follow-up 应进入下一回合上下文"
    );
}

#[tokio::test]
async fn follow_up_reaches_next_turn_context() {
    let root = workspace("followup");
    let p = Script::new(vec![text("第一轮完成"), text("第二轮完成")]);
    let mut agent = Agent::new(p.clone())
        .with_root(&root)
        .with_builtin_tools()
        .unwrap();

    agent.turn("第一轮").await.unwrap();
    agent.turn("第二轮").await.unwrap();

    // 没有组件时不该凭空产生 follow-up；这里验证的是"没有也不出错"，
    // 真正的注入链路由 `component_deny_stops_the_tool_and_injects_follow_up` 覆盖。
    let reqs = p.requests();
    assert_eq!(reqs.len(), 2);
    assert!(reqs[1]
        .iter()
        .any(|m| m.content.contains("第二轮")));
}

#[tokio::test]
async fn step_budget_stops_endless_tool_loops() {
    let root = workspace("budget");
    std::fs::write(root.join("a.txt"), "x").unwrap();
    let p = Script::new(vec![
        calls(&[("read", json!({"path": "a.txt"}))]),
        calls(&[("read", json!({"path": "a.txt"}))]),
        calls(&[("read", json!({"path": "a.txt"}))]),
    ]);
    let mut agent = Agent::new(p)
        .with_root(&root)
        .with_builtin_tools()
        .unwrap()
        .with_config(AgentConfig {
            max_steps: 2,
            ..Default::default()
        });

    let err = agent.turn("一直读").await.unwrap_err();
    assert!(matches!(err, AgentError::StepBudget(2)), "实际：{err:?}");
}

#[tokio::test]
async fn context_budget_drops_oldest_group_but_keeps_latest() {
    let root = workspace("compact");
    let p = Script::new(vec![
        text("a"),
        text("b"),
        text("c"),
    ]);
    let mut agent = Agent::new(p.clone())
        .with_root(&root)
        .with_builtin_tools()
        .unwrap()
        .with_config(AgentConfig {
            context_budget: 40,
            ..Default::default()
        });

    agent.turn("第一条很长很长很长很长很长很长的问题").await.unwrap();
    agent.turn("第二条很长很长很长很长很长很长的问题").await.unwrap();
    agent.turn("第三条").await.unwrap();

    let reqs = p.requests();
    let last = reqs.last().unwrap();
    let joined = last.iter().map(|m| m.content.clone()).collect::<Vec<_>>().join("\n");
    assert!(joined.contains("第三条"), "最近一轮必须保留");
    assert!(
        !joined.contains("第一条"),
        "超预算后最早的一组应被丢弃：{joined}"
    );
}

#[tokio::test]
async fn compaction_emits_structured_event() {
    let root = workspace("compact-event");
    let seen: Arc<Mutex<Vec<AgentEvent>>> = Arc::new(Mutex::new(Vec::new()));
    let sink = seen.clone();
    let p = Script::new(vec![text("a"), text("b"), text("c")]);
    let mut agent = Agent::new(p)
        .with_root(&root)
        .with_builtin_tools()
        .unwrap()
        .with_config(AgentConfig {
            context_budget: 40,
            ..Default::default()
        })
        .with_events(Arc::new(move |e: &AgentEvent| {
            sink.lock().unwrap().push(e.clone());
        }));

    agent
        .turn("第一条很长很长很长很长很长很长的问题")
        .await
        .unwrap();
    agent
        .turn("第二条很长很长很长很长很长很长的问题")
        .await
        .unwrap();
    agent.turn("第三条").await.unwrap();

    let ev = seen.lock().unwrap();
    let (dropped, kept) = ev
        .iter()
        .find_map(|e| match e {
            AgentEvent::Compacted {
                dropped,
                kept_messages,
                ..
            } => Some((*dropped, *kept_messages)),
            _ => None,
        })
        .expect("压缩后必须发出结构化 Compacted 事件，而不是只给一句 Notice");
    assert!(dropped >= 1, "至少要折叠一组：{dropped}");
    assert!(kept >= 2, "当前一轮（问+答）必须保留：{kept}");
    // 事件里的 turn 必须与当时回合号一致，否则 UI 归因会错位。
    assert!(ev.iter().any(|e| matches!(e, AgentEvent::Compacted { turn, .. } if *turn >= 2)));
}

#[tokio::test]
async fn approval_policy_is_deny_all_by_default() {
    // 直接断言默认值的语义，避免将来有人把默认改成 AllowAll 而测试全绿。
    let root = workspace("default-approval");
    let p = Script::new(vec![
        calls(&[("bash", json!({"command": "echo x"}))]),
        text("ok"),
    ]);
    let mut agent = Agent::new(p.clone())
        .with_root(&root)
        .with_builtin_tools()
        .unwrap();
    agent.turn("x").await.unwrap();
    let reqs = p.requests();
    let tool_msg = last_tool_message(&reqs[1]);
    assert!(tool_msg.content.contains("未获审批"), "{}", tool_msg.content);
    let _ = DenyAll;
}
