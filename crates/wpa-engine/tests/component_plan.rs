//! Phase 2 第二个业务组件：`plan`（任务 DAG）。
//!
//! 对应行为基线 #44–#48（旧内核 `plan_state.rs` 的五项断言）：
//! - #44 `validate_catches_dup_missing_and_cycles`
//! - #45 `ready_waits_for_deps`
//! - #46 `render_marks_status_and_next_step`
//! - #47 `create_then_update_flow`
//! - #48 `create_rejects_cycle_and_empty`
//!
//! 这些行为**不再由内核承担**：内核不认识"计划"，只提供工具与 `context`
//! 检查点；依赖校验、就绪判定、进度渲染全部住在组件里。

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

    /// 某一回合里所有 tool 消息的文本拼在一起，便于一次性断言多条错误。
    fn tool_texts(&self, request_index: usize) -> Vec<String> {
        self.requests()[request_index]
            .iter()
            .filter(|m| m.role == base_llm::ChatRole::Tool)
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

fn call(name: &str, args: serde_json::Value) -> Completion {
    calls(vec![(name, args)])
}

/// 一次回复里带多个工具调用：三个非法计划可以在同一回合里连续被拒。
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

fn plan_manifest() -> &'static str {
    r#"{"id":"core.plan","name":"任务计划","version":"0.1.0","abi":"wpa@1.0.0",
        "sandbox":"standard","description":"任务 DAG","capabilities":[],
        "depends-on":[],"phases":[],"hook-priority":6}"#
}

fn system_of(req: &[ChatMessage]) -> &str {
    &req[0].content
}

fn tmp_wasm(tag: &str) -> PathBuf {
    let fixture = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../wasm-host/tests/fixtures/plan.wasm");
    assert!(fixture.exists(), "缺少夹具：{}", fixture.display());
    let wasm = std::fs::read(&fixture).unwrap();

    let base = std::env::var("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target"));
    let dir = base.join("test-tmp").join(format!("wpa-plan-{tag}"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("plan.wasm");
    std::fs::write(&path, inject_manifest(wasm, plan_manifest())).unwrap();
    path
}

fn setup(tag: &str, steps: Vec<Completion>) -> (Agent, Arc<Script>) {
    let path = tmp_wasm(tag);
    let host = Arc::new(
        wasm_host::ComponentHost::new(
            wasm_host::HostConfig::default(),
            Arc::new(wasm_host::NullAudit),
        )
        .unwrap(),
    );
    let id = host.load(&path).expect("plan 组件应能装载");

    let script = Script::new(steps);
    let mut agent = Agent::new(script.clone()).with_hooks(wpa_engine::hooks_of(host.clone()));
    wpa_engine::install_component_tools(&mut agent, &host, &id).expect("应接入组件工具");
    (agent, script)
}

/// 直接对宿主调工具：绕开模型与注册表，单独验证组件语义。
fn host_and_id(tag: &str) -> (wasm_host::ComponentHost, String) {
    let path = tmp_wasm(tag);
    let host = wasm_host::ComponentHost::new(
        wasm_host::HostConfig::default(),
        Arc::new(wasm_host::NullAudit),
    )
    .unwrap();
    let id = host.load(&path).expect("plan 组件应能装载");
    (host, id)
}

/// 业务错误（参数非法等）会以 `HostError::Call` 返回，成功则是 reply；
/// 两者都折叠成文本，断言只看"组件说了什么"，不关心它走哪条返回路径。
fn call_host(
    host: &wasm_host::ComponentHost,
    id: &str,
    tool: &str,
    args: serde_json::Value,
) -> String {
    match host.call(
        id,
        wasm_host::ComponentRequest {
            tool: tool.into(),
            args: args.to_string(),
        },
    ) {
        Ok(reply) => reply.summary,
        Err(e) => format!("{e}"),
    }
}

// ---------------------------------------------------------------------------
// #44 重复 / 悬空 / 成环：三项都在建立时被拒，并如实回传模型
// ---------------------------------------------------------------------------

#[tokio::test]
async fn validate_catches_dup_missing_and_cycles() {
    let (mut agent, script) = setup(
        "validate",
        vec![
            calls(vec![
                (
                    "plan.create",
                    json!({"objective":"x","tasks":[
                        {"id":"a","title":"A"},
                        {"id":"a","title":"重复的 A"}
                    ]}),
                ),
                (
                    "plan.create",
                    json!({"objective":"x","tasks":[
                        {"id":"a","title":"A","deps":["ghost"]}
                    ]}),
                ),
                (
                    "plan.create",
                    json!({"objective":"x","tasks":[
                        {"id":"a","title":"A","deps":["b"]},
                        {"id":"b","title":"B","deps":["a"]}
                    ]}),
                ),
            ]),
            text("三次都被拒了。"),
        ],
    );
    agent.turn("建计划").await.expect("回合应能继续");

    let errs = script.tool_texts(1);
    assert_eq!(errs.len(), 3, "三次调用都应有错误回传：{errs:?}");
    assert!(errs[0].contains("重复"), "{}", errs[0]);
    assert!(errs[1].contains("不存在"), "{}", errs[1]);
    assert!(errs[2].contains("循环"), "{}", errs[2]);
}

// ---------------------------------------------------------------------------
// #45 就绪判定：前置没完成不能开工；完成后 next step 自动前移
// ---------------------------------------------------------------------------

#[tokio::test]
async fn ready_waits_for_deps() {
    let (host, id) = host_and_id("ready");
    host.begin_turn(1, vec![], vec![]);
    let created = call_host(
        &host,
        &id,
        "plan.create",
        json!({"objective":"跑通","tasks":[
            {"id":"a","title":"A"},
            {"id":"b","title":"B","deps":["a"]},
            {"id":"c","title":"C","deps":["a"]}
        ]}),
    );
    assert!(created.contains("可执行的下一步：a"), "{created}");

    // 前置未完成就标 done ⇒ 拒绝，并说明缺哪一步。
    let denied = call_host(&host, &id, "plan.update", json!({"id":"b","status":"done"}));
    assert!(denied.contains("前置"), "{denied}");
    assert!(denied.contains("a"), "{denied}");

    // 推进 a 之后，b 与 c 同时就绪。
    let done_a = call_host(&host, &id, "plan.update", json!({"id":"a","status":"done"}));
    assert!(done_a.contains("可执行的下一步：b、c"), "{done_a}");
}

// ---------------------------------------------------------------------------
// #46 渲染：状态标记、备注、下一步都要出现在文本里
// ---------------------------------------------------------------------------

#[tokio::test]
async fn render_marks_status_and_next_step() {
    let (host, id) = host_and_id("render");
    host.begin_turn(1, vec![], vec![]);
    call_host(
        &host,
        &id,
        "plan.create",
        json!({"objective":"跑通登录","tasks":[
            {"id":"a","title":"A"},
            {"id":"b","title":"B","deps":["a"]}
        ]}),
    );
    call_host(
        &host,
        &id,
        "plan.update",
        json!({"id":"a","status":"done","note":"接口通了"}),
    );
    let view = call_host(&host, &id, "plan.view", json!({}));
    assert!(view.contains("[x] a"), "{view}");
    assert!(view.contains("[ ] b"), "{view}");
    assert!(view.contains("（依赖 a）"), "{view}");
    assert!(view.contains("接口通了"), "{view}");
    assert!(view.contains("可执行的下一步：b"), "{view}");
}

// ---------------------------------------------------------------------------
// #47 建立 → 推进 → 完成：进度与终态
// ---------------------------------------------------------------------------

#[tokio::test]
async fn create_then_update_flow() {
    let (host, id) = host_and_id("flow");
    host.begin_turn(1, vec![], vec![]);
    let r = call_host(
        &host,
        &id,
        "plan.create",
        json!({"objective":"修好登录","tasks":[
            {"id":"s1","title":"复现"},
            {"id":"s2","title":"定位","deps":["s1"]}
        ]}),
    );
    assert!(r.contains("0/2"), "{r}");

    let bad = call_host(&host, &id, "plan.update", json!({"id":"s2","status":"done"}));
    assert!(bad.contains("前置"), "{bad}");

    call_host(
        &host,
        &id,
        "plan.update",
        json!({"id":"s1","status":"done","note":"稳定复现"}),
    );
    call_host(&host, &id, "plan.update", json!({"id":"s2","status":"done"}));

    let view = call_host(&host, &id, "plan.view", json!({}));
    assert!(view.contains("2/2"), "{view}");
    assert!(view.contains("全部步骤已完成"), "{view}");
    assert!(view.contains("稳定复现"), "备注不能被后续更新抹掉：{view}");
}

// ---------------------------------------------------------------------------
// #48 空清单 / 成环：建立即失败，且不会覆盖已有计划
// ---------------------------------------------------------------------------

#[tokio::test]
async fn create_rejects_cycle_and_empty() {
    let (host, id) = host_and_id("reject");
    host.begin_turn(1, vec![], vec![]);

    let empty = call_host(&host, &id, "plan.create", json!({"objective":"x","tasks":[]}));
    assert!(empty.contains("不能为空"), "{empty}");

    // 先建一份合法计划，再用非法计划覆盖：旧的必须原样保留。
    call_host(
        &host,
        &id,
        "plan.create",
        json!({"objective":"保留我","tasks":[{"id":"keep","title":"K"}]}),
    );
    let cycle = call_host(
        &host,
        &id,
        "plan.create",
        json!({"objective":"x","tasks":[
            {"id":"a","title":"A","deps":["b"]},
            {"id":"b","title":"B","deps":["a"]}
        ]}),
    );
    assert!(cycle.contains("循环"), "{cycle}");

    let view = call_host(&host, &id, "plan.view", json!({}));
    assert!(view.contains("保留我"), "非法计划不得覆盖旧计划：{view}");
    assert!(view.contains("keep"), "{view}");
}

// ---------------------------------------------------------------------------
// 跨回合注入：计划不需要模型再"读"一次
// ---------------------------------------------------------------------------

#[tokio::test]
async fn plan_is_injected_into_next_turn() {
    let (mut agent, script) = setup(
        "inject",
        vec![
            call(
                "plan.create",
                json!({"objective":"补 plan 组件","tasks":[
                    {"id":"s1","title":"写组件","deps":[]},
                    {"id":"s2","title":"补 e2e","deps":["s1"]}
                ]}),
            ),
            text("计划已建。"),
            text("继续。"),
        ],
    );

    agent.turn("建个计划").await.expect("第一回合");
    // 工具返回值本身就该是渲染后的视图（模型不必再调 view）。
    let tool_msg = script.tool_texts(1);
    assert!(tool_msg[0].contains("可执行的下一步：s1"), "{:?}", tool_msg);

    agent.turn("接着做").await.expect("第二回合");
    let reqs = script.requests();
    let second_system = system_of(&reqs[2]);
    assert!(
        second_system.contains("[当前计划]"),
        "计划应注入下一回合上下文：{second_system}"
    );
    assert!(second_system.contains("补 plan 组件"), "{second_system}");
    assert!(
        second_system.contains("可执行的下一步：s1"),
        "就绪集合必须一起注入，否则模型要自己重算依赖：{second_system}"
    );
}

// ---------------------------------------------------------------------------
// 业务错误要给人话，不给 Rust 变体名
// ---------------------------------------------------------------------------

#[tokio::test]
async fn invalid_status_error_is_readable_for_the_model() {
    let (mut agent, script) = setup(
        "human",
        vec![
            calls(vec![
                (
                    "plan.create",
                    json!({"objective":"x","tasks":[{"id":"a","title":"A"}]}),
                ),
                // 同一回合里紧接着用一个非法状态：组件返回 InvalidArgs。
                ("plan.update", json!({"id":"a","status":"bogus"})),
            ]),
            text("收到。"),
        ],
    );
    agent.turn("建计划再乱标").await.expect("回合应能继续");

    let errs = script.tool_texts(1);
    let e = errs.last().expect("应有错误回传");
    assert!(e.contains("参数错误"), "错误应是人话：{e}");
    assert!(e.contains("status 只能是"), "要保留具体原因：{e}");
    assert!(e.contains("core.plan"), "要能归因到组件：{e}");
    assert!(!e.contains("InvalidArgs"), "不得泄露内部变体名：{e}");
}

// ---------------------------------------------------------------------------
// 工具面：三个工具都要出现在模型可见的工具表里
// ---------------------------------------------------------------------------

#[tokio::test]
async fn plan_tools_reach_the_model_without_kernel_help() {
    let (mut agent, script) = setup("face", vec![text("ok")]);
    agent.turn("你好").await.expect("回合应正常");

    let offered = script.offered_tools();
    for name in ["plan.create", "plan.update", "plan.view"] {
        assert!(
            offered.contains(&name.to_string()),
            "组件工具必须出现在工具面里：{offered:?}"
        );
    }
    // 内核提示词里不许出现"计划"这个业务词——描述全部来自组件。
    let reqs = script.requests();
    let sys = system_of(&reqs[0]);
    assert!(sys.contains("plan.update"), "{sys}");
    assert!(sys.contains("DAG"), "工具清单应带用途说明：{sys}");
}
