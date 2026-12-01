//! 会话落盘端到端：真 Agent + 真 sled 库 + 假 provider。
//!
//! 验的是切换 `engine_thread` 的那条判定标准——**关掉应用重开，对话还在**。
//! 这里用"drop 句柄后重开同一个目录"模拟重启。

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use base_llm::{
    ChatMessage, Completion, CompletionUsage, LlmError, LlmProvider, LlmStreaming, ToolSchema,
};
use wpa_core::Agent;
use wpa_engine::{SessionMeta, SessionPersist};

struct Script {
    steps: Mutex<VecDeque<Completion>>,
}

impl Script {
    fn new(steps: Vec<Completion>) -> Arc<Self> {
        Arc::new(Self {
            steps: Mutex::new(steps.into()),
        })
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
        _messages: &[ChatMessage],
        _tools: &[ToolSchema],
    ) -> Result<Completion, LlmError> {
        self.steps
            .lock()
            .unwrap()
            .pop_front()
            .ok_or_else(|| LlmError::Config("脚本里没有更多回复了".into()))
    }
    fn as_streamer(&self) -> Option<&dyn LlmStreaming> {
        None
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

/// 独立临时目录（同一测试内多次 open 要用不同目录，sled 是独占锁）。
///
/// 用 cargo 给集成测试准备的 `CARGO_TARGET_TMPDIR`：系统 TEMP 在本机沙箱里
/// 会被拒绝访问（`os error 5`），而 target/ 下可写。
fn tmp_dir(tag: &str) -> std::path::PathBuf {
    let p = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!(
        "wpa_sess_{tag}_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    std::fs::create_dir_all(&p).unwrap();
    p
}

fn meta() -> SessionMeta {
    SessionMeta {
        workspace: "proj-a".into(),
        profile: "local".into(),
        cwd: "D:/tmp/proj-a".into(),
    }
}

#[tokio::test]
async fn turn_is_persisted_and_restored_after_reopen() {
    let dir = tmp_dir("restore");

    // 第一个进程：跑两轮
    {
        let mut persist = SessionPersist::open(&dir, "s-1", meta()).unwrap();
        let mut agent = Agent::new(Script::new(vec![text("第一答"), text("第二答")]));
        persist.turn(&mut agent, "第一个问题").await.unwrap();
        persist.turn(&mut agent, "第二个问题").await.unwrap();

        assert!(persist.is_written());
        assert_eq!(agent.history().len(), 4, "两问两答");
        let rec = persist.list().into_iter().find(|r| r.id == "s-1").unwrap();
        assert_eq!(rec.turns, 2);
        assert_eq!(rec.title, "第一个问题");
        assert_eq!(rec.workspace, "proj-a");
        assert!(rec.state.as_ref().unwrap().messages.len() >= 4);
    }

    // 第二个进程：重开库，恢复
    {
        let persist = SessionPersist::open(&dir, "s-1", meta()).unwrap();
        let mut agent = Agent::new(Script::new(vec![text("接上文")]));
        assert!(persist.restore(&mut agent).unwrap(), "应当恢复出历史");

        let h = agent.history();
        assert_eq!(h.len(), 4);
        assert_eq!(h[0].content, "第一个问题");
        assert_eq!(h[1].content, "第一答");
        assert_eq!(h[3].content, "第二答");
        assert_eq!(agent.turn_no(), 2, "回合号也要恢复");
    }
}

#[tokio::test]
async fn unknown_session_is_not_created_until_first_turn() {
    let dir = tmp_dir("lazy");
    let persist = SessionPersist::open(&dir, "s-new", meta()).unwrap();
    assert!(!persist.is_written(), "打开不该凭空建一条空会话");
    assert!(persist.list().is_empty());

    let mut agent = Agent::new(Script::new(vec![]));
    assert!(!persist.restore(&mut agent).unwrap(), "新会话恢复返回 false");
}

#[tokio::test]
async fn delete_removes_the_record() {
    let dir = tmp_dir("delete");
    let mut persist = SessionPersist::open(&dir, "s-del", meta()).unwrap();
    let mut agent = Agent::new(Script::new(vec![text("答")]));
    persist.turn(&mut agent, "问").await.unwrap();
    assert_eq!(persist.list().len(), 1);

    assert!(persist.delete().unwrap());
    assert!(persist.list().is_empty(), "删除后列表应为空");
}

#[tokio::test]
async fn reopen_keeps_single_record_per_session() {
    let dir = tmp_dir("single");
    {
        let mut persist = SessionPersist::open(&dir, "s-one", meta()).unwrap();
        let mut agent = Agent::new(Script::new(vec![text("一"), text("二")]));
        persist.turn(&mut agent, "甲").await.unwrap();
        persist.turn(&mut agent, "乙").await.unwrap();
    }
    {
        let mut persist = SessionPersist::open(&dir, "s-one", meta()).unwrap();
        let mut agent = Agent::new(Script::new(vec![text("三")]));
        persist.restore(&mut agent).unwrap();
        persist.turn(&mut agent, "丙").await.unwrap();

        let all = persist.list();
        assert_eq!(all.len(), 1, "同一 id 只能有一条记录，不能每回合新增");
        assert_eq!(all[0].turns, 3);
        assert_eq!(agent.history().len(), 6);
    }
}
