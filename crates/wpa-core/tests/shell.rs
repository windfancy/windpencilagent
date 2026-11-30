//! 会话外壳五件套：提示词注入、占用估算、会话快照、流式增量。
//!
//! 这些能力是桌面端切到新内核的**硬前提**——没有它们，切换后会出现
//! "领域设定消失 / 进度条归零 / 关掉应用对话全丢 / 不再逐字上屏"，
//! 而这四种退化都不会报错，只会让用户觉得"新内核变傻了"。

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use base_llm::{
    ChatMessage, ChatRole, Completion, CompletionUsage, LlmError, LlmProvider, LlmStreaming,
    ToolSchema,
};
use wpa_core::{Agent, AgentEvent};

// ---------------------------------------------------------------------------
// 脚本化 provider（可选流式）
// ---------------------------------------------------------------------------

struct Script {
    steps: Mutex<VecDeque<Completion>>,
    seen: Mutex<Vec<Vec<ChatMessage>>>,
    /// 非 None 时 `as_streamer()` 返回它：模拟"支持 SSE"的 provider。
    streamer: Option<Streamer>,
}

/// 逐段吐出预设增量的流式句柄。产物必须与 `complete()` 完全一致。
struct Streamer {
    chunks: Vec<String>,
}

#[async_trait]
impl LlmStreaming for Streamer {
    async fn stream_complete(
        &self,
        _messages: &[ChatMessage],
        _tools: &[ToolSchema],
        sink: &(dyn for<'s> Fn(&'s str) + Send + Sync),
    ) -> Result<Completion, LlmError> {
        let mut all = String::new();
        for c in &self.chunks {
            sink(c);
            all.push_str(c);
        }
        Ok(Completion {
            content: Some(all),
            tool_calls: Vec::new(),
            usage: CompletionUsage {
                prompt_tokens: 7,
                completion_tokens: 3,
            },
            reasoning: None,
        })
    }
}

impl Script {
    fn new(steps: Vec<Completion>) -> Arc<Self> {
        Arc::new(Self {
            steps: Mutex::new(steps.into()),
            seen: Mutex::new(Vec::new()),
            streamer: None,
        })
    }

    fn streaming(chunks: &[&str]) -> Arc<Self> {
        Arc::new(Self {
            steps: Mutex::new(VecDeque::new()),
            seen: Mutex::new(Vec::new()),
            streamer: Some(Streamer {
                chunks: chunks.iter().map(|s| s.to_string()).collect(),
            }),
        })
    }

    fn requests(&self) -> Vec<Vec<ChatMessage>> {
        self.seen.lock().unwrap().clone()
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
    fn as_streamer(&self) -> Option<&dyn LlmStreaming> {
        self.streamer.as_ref().map(|s| s as &dyn LlmStreaming)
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

fn system_of(req: &[ChatMessage]) -> &str {
    req.iter()
        .find(|m| m.role == ChatRole::System)
        .map(|m| m.content.as_str())
        .expect("每次请求都必须带 system 消息")
}

// ---------------------------------------------------------------------------
// 1. 提示词注入：顺序与去重
// ---------------------------------------------------------------------------

#[tokio::test]
async fn persona_and_sections_land_in_the_right_order() {
    let script = Script::new(vec![text("好的")]);
    let mut agent = Agent::new(script.clone())
        .with_persona("你是运维领域的执行助手。")
        .with_prompt_sections(vec![
            "## 业务红线\n不要在不确认的情况下重启生产服务。".to_string(),
            "## 项目记忆\n上次部署踩过端口冲突。".to_string(),
            // 空白段必须被丢掉，不能留出一堆空行把提示词撑长
            "   \n".to_string(),
        ]);

    agent.turn("看看情况").await.expect("回合应成功");

    let req = script.requests();
    let sys = system_of(&req[0]);
    let persona_at = sys.find("运维领域").expect("persona 必须进提示词");
    let skeleton_at = sys.find("## 工作方式").expect("骨架必须在");
    let red_at = sys.find("业务红线").expect("注入段必须在");
    let mem_at = sys.find("项目记忆").expect("第二段注入也必须在");
    let tools_at = sys.find("## 可用工具").expect("工具清单必须在");

    assert!(persona_at < skeleton_at, "persona 应在骨架之前：{sys}");
    assert!(skeleton_at < red_at, "注入段应在骨架之后：{sys}");
    assert!(red_at < mem_at, "注入段之间保持装配层给的顺序：{sys}");
    assert!(mem_at < tools_at, "工具清单应在所有注入段之后：{sys}");
    assert!(!sys.contains("\n\n\n\n"), "空白段不应留下多余空行");
}

#[tokio::test]
async fn empty_persona_falls_back_to_the_skeleton() {
    let script = Script::new(vec![text("好")]);
    let mut agent = Agent::new(script.clone()).with_persona("   ");
    agent.turn("hi").await.unwrap();

    let req = script.requests();
    let sys = system_of(&req[0]);
    assert!(sys.starts_with("你是 windpencilagent 的执行内核"), "{sys}");
}

// ---------------------------------------------------------------------------
// 2. 上下文占用估算
// ---------------------------------------------------------------------------

#[tokio::test]
async fn context_tokens_counts_system_plus_history() {
    let script = Script::new(vec![text("这是回答内容。")]);
    let mut agent = Agent::new(script);
    let system_only = agent.context_tokens();
    assert!(system_only > 0, "只有系统提示词时也不该是 0");

    agent.turn("你好").await.unwrap();
    let after = agent.context_tokens();
    assert!(
        after > system_only,
        "一轮对话后占用必须增长：{system_only} → {after}"
    );
}

// ---------------------------------------------------------------------------
// 3. 会话快照往返
// ---------------------------------------------------------------------------

#[tokio::test]
async fn session_roundtrip_restores_history_and_turn_number() {
    let first = Script::new(vec![text("第一回合的回答")]);
    let mut agent = Agent::new(first).with_session("s-1");
    agent.turn("第一问").await.unwrap();
    let json = agent.export_session().expect("导出应成功");

    // 新进程里恢复：换一个 provider，历史必须原样接上
    let second = Script::new(vec![text("第二回合的回答")]);
    let mut restored = Agent::new(second.clone()).with_session("s-1");
    restored.restore_session(&json).expect("恢复应成功");
    restored.turn("第二问").await.unwrap();

    let req = second.requests();
    let roles: Vec<&ChatRole> = req[0].iter().map(|m| &m.role).collect();
    assert!(
        roles.contains(&&ChatRole::User),
        "恢复后第一回合的 user 消息必须还在：{roles:?}"
    );
    let joined = req[0]
        .iter()
        .map(|m| m.content.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(joined.contains("第一问"), "历史丢失：{joined}");
    assert!(joined.contains("第一回合的回答"), "历史丢失：{joined}");
    assert!(joined.contains("第二问"), "本轮输入必须在末尾");
}

#[tokio::test]
async fn restore_rejects_orphan_tool_message() {
    let mut agent = Agent::new(Script::new(vec![]));
    // 只有 tool 结果、没有对应的 assistant 调用：provider 会直接 400，
    // 所以在恢复阶段就拒掉，并保证不改动现有会话。
    let bad = r#"{"session_id":"s","turn":3,"history":[
        {"role":"user","content":"hi"},
        {"role":"tool","content":"结果","tool_call_id":"nope"}
    ]}"#;
    let err = agent.restore_session(bad).expect_err("必须拒绝");
    assert!(format!("{err}").contains("没有对应的 assistant 调用"), "{err}");
    assert_eq!(agent.context_tokens(), {
        let fresh = Agent::new(Script::new(vec![]));
        fresh.context_tokens()
    });
}

// ---------------------------------------------------------------------------
// 4. 流式增量
// ---------------------------------------------------------------------------

#[tokio::test]
async fn streaming_emits_deltas_then_one_final_text() {
    let script = Script::streaming(&["你", "好", "，世界"]);
    let seen: Arc<Mutex<Vec<AgentEvent>>> = Arc::new(Mutex::new(Vec::new()));
    let sink_seen = seen.clone();

    let mut agent = Agent::new(script).with_events(Arc::new(move |e: &AgentEvent| {
        sink_seen.lock().unwrap().push(e.clone());
    }));
    let out = agent.turn("打个招呼").await.expect("流式回合应成功");

    let events = seen.lock().unwrap().clone();
    let deltas: Vec<String> = events
        .iter()
        .filter_map(|e| match e {
            AgentEvent::AssistantDelta { delta, .. } => Some(delta.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(deltas.concat(), "你好，世界", "增量必须完整：{deltas:?}");

    let finals: Vec<&String> = events
        .iter()
        .filter_map(|e| match e {
            AgentEvent::AssistantText { text, .. } => Some(text),
            _ => None,
        })
        .collect();
    assert_eq!(finals.len(), 1, "最终文本只该发一次：{finals:?}");
    assert_eq!(finals[0], "你好，世界");
    assert_eq!(out.text, "你好，世界");
    assert_eq!(out.usage.prompt_tokens, 7, "流式路径的用量也要记账");
}
