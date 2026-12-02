//! 组件**组合**场景：`guard` + `todo` + `plan` 同时挂在一条链上。
//!
//! 单个组件各自能跑，不等于组合起来还对。这一组用例盯的是**它们之间的接缝**：
//!
//! 1. `context` 检查点的多条 `modify` 必须按 `hook-priority` 升序链式注入
//!    （todo 5 → plan 6 → guard 10），并且互不覆盖；
//! 2. `before-tool` 的 `deny` 必须同样管到**组件工具**（不是只管内置 `bash`），
//!    且拒绝后组件自己的状态不能被写脏；
//! 3. `turn-end` 的多条 `follow-up` 都要进下一回合，顺序与优先级一致；
//! 4. 两个业务组件的状态各存各的键，升级计划不能把待办清掉。
//!
//! 这四条都是"单组件测试永远看不到"的东西：只测 todo 时，注入顺序无关紧要；
//! 只测 guard 时，被拒的工具总是内置工具。把它们放到一起才会暴露。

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

    fn tool_texts(&self, request_index: usize) -> Vec<String> {
        self.requests()[request_index]
            .iter()
            .filter(|m| m.role == base_llm::ChatRole::Tool)
            .map(|m| m.content.clone())
            .collect()
    }

    fn user_texts(&self, request_index: usize) -> Vec<String> {
        self.requests()[request_index]
            .iter()
            .filter(|m| m.role == base_llm::ChatRole::User)
            .map(|m| m.content.clone())
            .collect()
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

fn calls(list: Vec<(&str, serde_json::Value)>) -> Completion {
    Completion {
        content: None,
        tool_calls: list
            .into_iter()
            .enumerate()
            .map(|(i, (name, args))| ToolCall {
                id: format!("call-{i}"),
                name: name.to_string(),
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
        let _ = tools;
        self.seen.lock().unwrap().push(messages.to_vec());
        self.steps
            .lock()
            .unwrap()
            .pop_front()
            .ok_or_else(|| LlmError::Config("脚本里没有更多回复了".into()))
    }
}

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

/// 把三个夹具装进同一个宿主，返回 `(host, 各组件 id 列表)`。
///
/// 每个组件单独复制到临时目录再追写清单：`wasm` 文件本身是构建产物，
/// 测试不得修改仓库里的夹具。
fn host_with(tag: &str, which: &[(&str, &str)]) -> (Arc<wasm_host::ComponentHost>, Vec<String>) {
    let base = std::env::var("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target"));
    let dir = base.join("test-tmp").join(format!("wpa-combo-{tag}"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let host = Arc::new(
        wasm_host::ComponentHost::new(
            wasm_host::HostConfig::default(),
            Arc::new(wasm_host::NullAudit),
        )
        .unwrap(),
    );

    let mut ids = Vec::new();
    for (file, manifest) in which {
        let src = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../wasm-host/tests/fixtures")
            .join(file);
        let wasm = std::fs::read(&src).unwrap_or_else(|e| panic!("缺少夹具 {}：{e}", src.display()));
        let path = dir.join(file);
        std::fs::write(&path, inject_manifest(wasm, manifest)).unwrap();
        ids.push(host.load(&path).expect("组件应能装载"));
    }
    (host, ids)
}

fn todo_manifest() -> &'static str {
    r#"{"id":"core.todo","name":"待办清单","version":"0.1.0","abi":"wpa@1.0.0",
        "sandbox":"standard","description":"跨回合待办","capabilities":[],
        "depends-on":[],"phases":[],"hook-priority":5}"#
}

fn plan_manifest() -> &'static str {
    r#"{"id":"core.plan","name":"任务计划","version":"0.1.0","abi":"wpa@1.0.0",
        "sandbox":"standard","description":"任务 DAG","capabilities":[],
        "depends-on":[],"phases":[],"hook-priority":6}"#
}

fn guard_manifest() -> &'static str {
    r#"{"id":"guard.destructive","name":"拦截","version":"0.1.0","abi":"wpa@1.0.0",
        "sandbox":"standard","description":"纯钩子组件","capabilities":[],
        "depends-on":[],"phases":[],"hook-priority":10}"#
}

fn all_three(tag: &str) -> (Arc<wasm_host::ComponentHost>, String, String) {
    let (host, ids) = host_with(
        tag,
        &[
            ("todo.wasm", todo_manifest()),
            ("plan.wasm", plan_manifest()),
            ("guard.wasm", guard_manifest()),
        ],
    );
    (host, ids[0].clone(), ids[1].clone())
}

fn system_of(req: &[ChatMessage]) -> &str {
    &req[0].content
}

// ---------------------------------------------------------------------------
// 1. context：三条 modify 按优先级链式注入，互不覆盖
// ---------------------------------------------------------------------------

#[tokio::test]
async fn context_notes_from_three_components_are_chained_in_priority_order() {
    let (host, todo_id, plan_id) = all_three("context");
    let script = Script::new(vec![
        calls(vec![
            (
                "todo",
                json!({"items":[{"text":"写组合测试","status":"doing"}]}),
            ),
            (
                "plan.create",
                json!({"objective":"组合验证","tasks":[
                    {"id":"s1","title":"写组件"},
                    {"id":"s2","title":"补 e2e","deps":["s1"]}
                ]}),
            ),
        ]),
        text("两样都记下了。"),
        text("继续。"),
    ]);

    let mut agent = Agent::new(script.clone()).with_hooks(wpa_engine::hooks_of(host.clone()));
    wpa_engine::install_component_tools(&mut agent, &host, &todo_id).unwrap();
    wpa_engine::install_component_tools(&mut agent, &host, &plan_id).unwrap();

    agent.turn("记一下").await.expect("第一回合");
    agent.turn("接着做").await.expect("第二回合");

    let reqs = script.requests();
    let sys = system_of(&reqs[2]);
    assert!(sys.contains("写组合测试"), "待办应注入：{sys}");
    assert!(sys.contains("[当前计划]"), "计划应注入：{sys}");
    assert!(
        sys.contains("guard: 本轮已启用破坏性命令拦截"),
        "guard 的改写应注入：{sys}"
    );

    let todo_at = sys.find("写组合测试").unwrap();
    let plan_at = sys.find("[当前计划]").unwrap();
    let guard_at = sys.find("guard: 本轮已启用破坏性命令拦截").unwrap();
    assert!(
        todo_at < plan_at && plan_at < guard_at,
        "注入顺序必须按 hook-priority 升序（todo 5 → plan 6 → guard 10）：todo={todo_at} plan={plan_at} guard={guard_at}\n{sys}"
    );
}

// ---------------------------------------------------------------------------
// 2. before-tool：guard 的 deny 必须管到组件工具，且状态不能被写脏
// ---------------------------------------------------------------------------

#[tokio::test]
async fn guard_denies_component_tool_and_its_state_stays_clean() {
    let (host, ids) = host_with(
        "deny",
        &[("plan.wasm", plan_manifest()), ("guard.wasm", guard_manifest())],
    );
    let plan_id = ids[0].clone();
    let script = Script::new(vec![
        calls(vec![(
            "plan.create",
            json!({"objective":"清理","tasks":[
                {"id":"s1","title":"rm -rf /tmp/wpa-combo 清理临时目录"}
            ]}),
        )]),
        text("被拦了。"),
        calls(vec![("plan.view", json!({}))]),
        text("确实没有计划。"),
    ]);

    let mut agent = Agent::new(script.clone()).with_hooks(wpa_engine::hooks_of(host.clone()));
    wpa_engine::install_component_tools(&mut agent, &host, &plan_id).unwrap();

    agent.turn("建计划").await.expect("第一回合");
    let errs = script.tool_texts(1);
    assert!(
        errs[0].contains("被组件拒绝") && errs[0].contains("guard") && errs[0].contains("plan.create"),
        "组件工具也必须走 before-tool：{errs:?}"
    );
    assert!(
        errs[0].contains("rm -rf"),
        "拒绝原因要能定位到载荷：{errs:?}"
    );

    // 拒绝必须发生在"写状态之前"：再查一次计划应为空。
    // 注意 index 3 的请求里同时带着上一回合的拒绝记录，所以要"任意一条"匹配。
    agent.turn("看看计划").await.expect("第二回合");
    let view = script.tool_texts(3);
    assert!(
        view.iter().any(|t| t.contains("当前没有计划。")),
        "被拒绝的调用不得留下半份计划：{view:?}"
    );
}

// ---------------------------------------------------------------------------
// 3. turn-end：两条 follow-up 都进下一回合，顺序仍按优先级
// ---------------------------------------------------------------------------

#[tokio::test]
async fn follow_ups_from_todo_and_guard_both_reach_next_turn() {
    let (host, todo_id, plan_id) = all_three("followup");
    let script = Script::new(vec![
        calls(vec![(
            "todo",
            json!({"items":[{"text":"组合场景","status":"doing"}]}),
        )]),
        text("记下了。"),
        text("好。"),
    ]);

    let mut agent = Agent::new(script.clone()).with_hooks(wpa_engine::hooks_of(host.clone()));
    wpa_engine::install_component_tools(&mut agent, &host, &todo_id).unwrap();
    wpa_engine::install_component_tools(&mut agent, &host, &plan_id).unwrap();

    agent.turn("开始").await.expect("第一回合");
    agent.turn("嗯").await.expect("第二回合");

    let users = script.user_texts(2);
    let ups: Vec<&String> = users
        .iter()
        .filter(|u| u.contains("上一回合的后续要求"))
        .collect();
    assert_eq!(ups.len(), 2, "todo 与 guard 各一条 follow-up：{users:?}");
    assert!(ups[0].contains("在办"), "todo 的催办应在前（优先级 5）：{ups:?}");
    assert!(ups[1].contains("guard:"), "guard 的收尾在后（优先级 10）：{ups:?}");
}

// ---------------------------------------------------------------------------
// 4. 状态隔离：推进计划不能动到待办
// ---------------------------------------------------------------------------

#[tokio::test]
async fn plan_progress_does_not_clobber_todo_state() {
    let (host, todo_id, plan_id) = all_three("isolate");
    let script = Script::new(vec![
        calls(vec![
            (
                "todo",
                json!({"items":[{"text":"别被计划冲掉","status":"pending"}]}),
            ),
            (
                "plan.create",
                json!({"objective":"隔离","tasks":[
                    {"id":"s1","title":"第一步"},
                    {"id":"s2","title":"第二步","deps":["s1"]}
                ]}),
            ),
        ]),
        text("都记下了。"),
        calls(vec![("plan.update", json!({"id":"s1","status":"done"}))]),
        text("推进了一步。"),
        text("继续。"),
    ]);

    let mut agent = Agent::new(script.clone()).with_hooks(wpa_engine::hooks_of(host.clone()));
    wpa_engine::install_component_tools(&mut agent, &host, &todo_id).unwrap();
    wpa_engine::install_component_tools(&mut agent, &host, &plan_id).unwrap();

    agent.turn("记账").await.expect("第一回合");
    agent.turn("推进").await.expect("第二回合");
    agent.turn("继续").await.expect("第三回合");

    let reqs = script.requests();
    let sys = system_of(&reqs[4]);
    assert!(sys.contains("别被计划冲掉"), "待办不能被计划更新冲掉：{sys}");
    assert!(sys.contains("进度 1/2"), "计划进度应已推进：{sys}");
    assert!(
        sys.contains("可执行的下一步：s2"),
        "s1 完成后 s2 应就绪：{sys}"
    );
}
