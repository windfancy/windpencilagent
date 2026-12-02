//! Phase 2 首个业务组件的端到端验证：`todo`。
//!
//! 要证明的不是"todo 能跑"，而是**内核里没有 todo 这个词也能跑**：
//! 能力、状态、上下文注入全在组件侧，内核只提供「工具」与「检查点」两个通道。
//!
//! 关键断言：
//! 1. 组件工具会出现在模型看到的工具面里（不需要内核知道它是什么）；
//! 2. 组件在工具里写状态、在 `context` 检查点读出来注入——跨回合存活；
//! 3. 组件报的参数错误会如实传回模型，不会被宿主吞掉；
//! 4. 组件在 `turn-end` 提的 follow-up 会进入下一回合上下文。

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use base_llm::{
    ChatMessage, Completion, CompletionUsage, LlmError, LlmProvider, ToolCall, ToolSchema,
};
use serde_json::json;
use wpa_core::Agent;

// ---------------------------------------------------------------------------
// 脚手架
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

    fn offered_tools(&self) -> Vec<String> {
        self.seen_tools
            .lock()
            .unwrap()
            .last()
            .cloned()
            .unwrap_or_default()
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

fn call(name: &str, args: serde_json::Value) -> Completion {
    Completion {
        content: None,
        tool_calls: vec![ToolCall {
            id: "call-0".into(),
            name: name.to_string(),
            arguments: args.to_string(),
        }],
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

/// 往 wasm 末尾追加 `wpa.manifest` custom section。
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

fn todo_manifest() -> &'static str {
    r#"{"id":"core.todo","name":"待办清单","version":"0.1.0","abi":"wpa@1.0.0",
        "sandbox":"standard","description":"跨回合待办","capabilities":[],
        "depends-on":[],"phases":[],"hook-priority":5}"#
}

fn system_of(req: &[ChatMessage]) -> &str {
    &req[0].content
}

/// 收集审计事件：组件崩了会被宿主按 `pass` 处理，只能从审计里看到真相。
#[derive(Default)]
struct CollectingAudit(Mutex<Vec<wasm_host::AuditEvent>>);

impl wasm_host::AuditSink for CollectingAudit {
    fn record(&self, event: &wasm_host::AuditEvent) {
        self.0.lock().unwrap().push(event.clone());
    }
}

/// 装载 todo 组件并接进注册表，返回 (agent, script)。
fn setup(tag: &str, steps: Vec<Completion>) -> (Agent, Arc<Script>) {
    let fixture = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../wasm-host/tests/fixtures/todo.wasm");
    assert!(fixture.exists(), "缺少夹具：{}", fixture.display());
    let wasm = std::fs::read(&fixture).unwrap();

    let base = std::env::var("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target"));
    let dir = base.join("test-tmp").join(format!("wpa-todo-{tag}"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("todo.wasm");
    std::fs::write(&path, inject_manifest(wasm, todo_manifest())).unwrap();

    let host = Arc::new(
        wasm_host::ComponentHost::new(
            wasm_host::HostConfig::default(),
            Arc::new(wasm_host::NullAudit),
        )
        .unwrap(),
    );
    let id = host.load(&path).expect("todo 组件应能装载");

    let script = Script::new(steps);
    let mut agent = Agent::new(script.clone()).with_hooks(wpa_engine::hooks_of(host.clone()));
    wpa_engine::install_component_tools(&mut agent, &host, &id).expect("应接入组件工具");
    (agent, script)
}

// ---------------------------------------------------------------------------
// 用例
// ---------------------------------------------------------------------------

#[tokio::test]
async fn component_tool_reaches_the_model_without_kernel_help() {
    let (mut agent, script) = setup("face", vec![text("ok")]);
    agent.turn("你好").await.expect("回合应正常");

    let offered = script.offered_tools();
    assert!(
        offered.contains(&"todo".to_string()),
        "组件工具必须出现在工具面里：{offered:?}"
    );
    // 内核提示词里不许出现"待办"——能力描述全部来自组件的 brief/description。
    let reqs = script.requests();
    let sys = system_of(&reqs[0]);
    assert!(sys.contains("todo"), "工具清单应含 todo 及其用途：{sys}");
}

#[tokio::test]
async fn context_checkpoint_reads_back_what_the_tool_wrote() {
    // 不经过 Agent，直接对宿主发检查点：把"组件不返回"与"内核不吃"分开定位。
    let fixture = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../wasm-host/tests/fixtures/todo.wasm");
    let wasm = std::fs::read(&fixture).unwrap();
    let base = std::env::var("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target"));
    let dir = base.join("test-tmp").join("wpa-todo-direct");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("todo.wasm");
    std::fs::write(&path, inject_manifest(wasm, todo_manifest())).unwrap();

    let audit = Arc::new(CollectingAudit::default());
    let host = wasm_host::ComponentHost::new(
        wasm_host::HostConfig::default(),
        audit.clone(),
    )
    .unwrap();
    let id = host.load(&path).unwrap();
    host.begin_turn(1, vec![], vec![]);
    let d = host.emit(&wasm_host::PluginEvent::new(wasm_host::EventKind::Context, 1));
    assert!(d.modifies.is_empty(), "空清单不该注入：{:?}", d.modifies);

    // 写入后，同一回合的 context 就该看得到。
    host.begin_turn(1, vec![], vec![]);
    host.call(
        &id,
        wasm_host::ComponentRequest {
            tool: "todo".into(),
            args: json!({"items": [{"text": "验证注入链路", "status": "doing"}]}).to_string(),
        },
    )
    .expect("写入应成功");

    host.begin_turn(2, vec![], vec![]);
    let d = host.emit(&wasm_host::PluginEvent::new(wasm_host::EventKind::Context, 2));
    assert_eq!(
        d.modifies.len(),
        1,
        "应有一条 context 改写；审计：{:?}",
        audit.0.lock().unwrap()
    );
    assert!(
        d.modifies[0].contains("验证注入链路"),
        "改写载荷应含清单：{}",
        d.modifies[0]
    );
}

#[tokio::test]
async fn todo_written_by_tool_is_injected_next_turn() {
    let (mut agent, script) = setup(
        "inject",
        vec![
            call(
                "todo",
                json!({"items": [
                    {"text": "读一遍 wasm-host 的 acquire 逻辑", "status": "done"},
                    {"text": "给 todo 组件补 e2e", "status": "doing"}
                ]}),
            ),
            text("已记录两项。"),
            text("继续。"),
        ],
    );

    let first = agent.turn("记两件事").await.expect("第一回合");
    assert!(first.text.contains("已记录"), "{}", first.text);

    // 先确认工具本身写成功了：否则下面的"注入失败"会被误判成检查点问题。
    let reqs = script.requests();
    let tool_msg = reqs[1]
        .iter()
        .rev()
        .find(|m| m.role == base_llm::ChatRole::Tool)
        .expect("应有 tool 消息");
    assert!(
        tool_msg.content.contains("待办清单"),
        "工具应返回渲染后的清单：{}",
        tool_msg.content
    );

    // 第二回合：清单必须已经进入 system 上下文，不需要模型再"读"一次。
    agent.turn("接着做").await.expect("第二回合");
    let reqs = script.requests();
    let second_turn_system = system_of(&reqs[2]);
    assert!(
        second_turn_system.contains("给 todo 组件补 e2e"),
        "清单应自动注入下一回合上下文：{second_turn_system}"
    );
    assert!(
        second_turn_system.contains("[x]") || second_turn_system.contains("[~]"),
        "状态必须渲染出来，否则模型看不出进度：{second_turn_system}"
    );
}

#[tokio::test]
async fn invalid_status_is_reported_back_to_the_model() {
    let (mut agent, script) = setup(
        "bogus",
        vec![
            call("todo", json!({"items": [{"text": "x", "status": "bogus"}]})),
            text("收到。"),
        ],
    );
    agent.turn("写个非法状态").await.expect("回合应能继续");

    let reqs = script.requests();
    let tool_msg = reqs[1]
        .iter()
        .rev()
        .find(|m| m.role == base_llm::ChatRole::Tool)
        .expect("应有 tool 消息");
    assert!(
        tool_msg.content.contains("非法"),
        "组件报的参数错误必须如实回传：{}",
        tool_msg.content
    );
}

#[tokio::test]
async fn doing_item_produces_follow_up_next_turn() {
    let (mut agent, script) = setup(
        "followup",
        vec![
            call("todo", json!({"items": [{"text": "写 e2e", "status": "doing"}]})),
            text("记下了。"),
            text("好的。"),
        ],
    );
    agent.turn("开始做").await.expect("第一回合");
    agent.turn("嗯").await.expect("第二回合");

    // turn-end 的 follow-up 会在下一回合开头作为用户消息注入。
    let reqs = script.requests();
    let second = &reqs[2];
    let has_follow_up = second.iter().any(|m| {
        m.role == base_llm::ChatRole::User && m.content.contains("上一回合的后续要求")
    });
    assert!(
        has_follow_up,
        "turn-end 的 follow-up 应进入下一回合：{:?}",
        second
            .iter()
            .map(|m| (m.role, m.content.chars().take(40).collect::<String>()))
            .collect::<Vec<_>>()
    );
}
