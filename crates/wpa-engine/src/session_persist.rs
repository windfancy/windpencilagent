//! 会话落盘（P4-2b #10）。
//!
//! **职责边界**：内核不落盘，这里把内核的「形状」（[`SessionSnapshot`]）翻译成
//! `base-store` 的会话记录，并负责读写时机之外的一切细节。调用方只需要：
//!
//! ```ignore
//! let mut p = SessionPersist::open(&cfg.data_root(), &id, meta)?;
//! p.restore(&mut agent)?;          // 拉起时
//! p.turn(&mut agent, "你好").await?; // 每回合（内部跑完立刻落盘）
//! ```
//!
//! **为什么复用 `base-store` 的 `sess` 库**（D5）：只换读写方不换文件，
//! 用户历史会话在切换后仍然读得出来。新内核写 `state.messages`（完整协议流），
//! 同时维护 `messages`（展示行）供旧 UI 的会话列表/搜索继续用。
//!
//! **sled 独占锁**：同一个库同一时刻只能被一个 `Store` 打开。P4-2c 两条链路
//! 并存时，旧链路已经持有 `data/sessions`，新链路 `open` 会失败——这是**预期**
//! 行为，调用方应当降级为「本次不落盘」并给出可见 warning，而不是静默继续。

use std::path::Path;

use base_llm::{ChatMessage, ChatRole};
use base_store::{SessionRecord, SessionState, SessionStore, StoredMessage};
use wpa_core::{Agent, SessionSnapshot};

/// 会话归属信息。空串表示"未绑定"（与 `base-store` 的语义一致）。
#[derive(Debug, Clone, Default)]
pub struct SessionMeta {
    /// 工作空间名（空 = 全局）。
    pub workspace: String,
    /// 模型档案名（空 = 未配置）。
    pub profile: String,
    /// 工作区根（仅作归属记录，执行期以当前装配的工作区为准）。
    pub cwd: String,
}

/// 一条会话的读写句柄。
pub struct SessionPersist {
    store: SessionStore,
    id: String,
    meta: SessionMeta,
    /// 已经写过至少一次（决定是"新建"还是"更新"）。
    written: bool,
}

impl SessionPersist {
    /// 打开会话库并绑定会话 id。
    ///
    /// 记录不存在时不会立刻创建——第一次 [`save`](Self::save) 才落盘，
    /// 避免"点开一次应用就多一条空会话"。
    pub fn open(data_root: &Path, id: impl Into<String>, meta: SessionMeta) -> Result<Self, String> {
        let dir = sessions_dir(data_root);
        let store = SessionStore::open(&dir)
            .map_err(|e| format!("打开会话库失败 {}：{e}", dir.display()))?;
        let id = id.into();
        let written = store.get(&id).is_some();
        Ok(Self { store, id, meta, written })
    }

    pub fn id(&self) -> &str {
        &self.id
    }

    /// 把库里的记录灌进 `agent`。返回是否真的恢复了内容。
    ///
    /// 记录里没有可用的协议流时返回 `Ok(false)`：这不是错误，只是"新会话"。
    pub fn restore(&self, agent: &mut Agent) -> Result<bool, String> {
        let Some(rec) = self.store.get(&self.id) else {
            return Ok(false);
        };
        let (history, from_state) = history_of(&rec);
        if history.is_empty() {
            return Ok(false);
        }
        let snap = SessionSnapshot {
            session_id: self.id.clone(),
            turn: rec.turns,
            history,
        };
        let json = serde_json::to_string(&snap).map_err(|e| format!("会话序列化失败：{e}"))?;
        agent
            .restore_session(&json)
            .map_err(|e| format!("恢复会话失败：{e}"))?;
        if !from_state {
            // 旧记录只有展示行：工具链已经丢了，只能恢复成纯文本历史。
            // 这里不报错（能读回文本比读不回好），但要留下线索。
            return Ok(true);
        }
        Ok(true)
    }

    /// 从 `agent` 取当前状态并落盘。每回合结束调用一次。
    pub fn save(&mut self, agent: &Agent) -> Result<(), String> {
        let snap = agent.snapshot();
        let now = now_ms();
        let mut rec = self.store.get(&self.id).unwrap_or_else(|| SessionRecord {
            id: self.id.clone(),
            title: String::new(),
            workspace: self.meta.workspace.clone(),
            profile: self.meta.profile.clone(),
            cwd: self.meta.cwd.clone(),
            turns: 0,
            prompt_tokens: 0,
            completion_tokens: 0,
            created_ms: now,
            updated_ms: now,
            messages: Vec::new(),
            state: None,
        });

        rec.turns = snap.turn;
        rec.updated_ms = now;
        if rec.title.trim().is_empty() {
            rec.title = title_of(&snap.history);
        }
        rec.messages = display_rows(&snap.history);
        rec.state = Some(SessionState {
            messages: snap.history.iter().map(stored_of).collect(),
            // D2：压缩先硬丢，不做摘要，所以滚动摘要与归档暂不产生。
            rolling_summary: None,
            archived: Vec::new(),
        });

        self.store
            .save(&rec)
            .map_err(|e| format!("会话写入失败（{}）：{e}", self.id))?;
        // sled 是后台批量刷盘：不显式 flush，进程随后退出就会丢最后一批写入
        // ——表现是"这一轮聊完正常，重开应用发现最后一轮不见了"。
        self.store
            .flush()
            .map_err(|e| format!("会话刷盘失败（{}）：{e}", self.id))?;
        self.written = true;
        Ok(())
    }

    /// 跑一回合并立刻落盘。落盘失败**不影响**本回合结果，但会把错误返回。
    pub async fn turn(
        &mut self,
        agent: &mut Agent,
        input: &str,
    ) -> Result<wpa_core::TurnOutcome, String> {
        let out = agent.turn(input).await.map_err(|e| format!("{e}"))?;
        self.save(agent)?;
        Ok(out)
    }

    /// 是否已经写过盘（用于 UI 判断"这条会话要不要出现在列表里"）。
    pub fn is_written(&self) -> bool {
        self.written
    }

    /// 删掉这条会话（"删除会话"按钮）。
    pub fn delete(&self) -> Result<bool, String> {
        self.store
            .delete(&self.id)
            .map_err(|e| format!("删除会话失败（{}）：{e}", self.id))
    }

    /// 列出全部会话（按更新时间倒序），供 UI 的会话列表用。
    pub fn list(&self) -> Vec<SessionRecord> {
        self.store.all()
    }
}

/// 会话库落点：`<data>/sessions`（与旧链路同一个目录）。
pub fn sessions_dir(data_root: &Path) -> std::path::PathBuf {
    data_root.join("sessions")
}

/// 只读列出全部会话（按更新时间倒序）。
///
/// 供"还没有打开任何会话"的界面使用（首屏渲染会话页）。已有
/// [`SessionPersist`] 句柄时应当直接用 [`SessionPersist::list`]，少开一次库
/// ——`base-store` 对同进程同目录做了句柄复用，二次打开是安全的，但没必要。
///
/// 库打不开（目录不可写、被另一个进程锁住）返回错误而不是空表：空表会让用户
/// 以为"会话全丢了"，而实际只是读不到。
pub fn list_sessions(data_root: &Path) -> Result<Vec<SessionRecord>, String> {
    let dir = sessions_dir(data_root);
    let store =
        SessionStore::open(&dir).map_err(|e| format!("打开会话库失败 {}：{e}", dir.display()))?;
    Ok(store.all())
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// 标题：首条用户输入前 24 字（与 `base-store` 的口径一致）。
fn title_of(history: &[ChatMessage]) -> String {
    let first = history
        .iter()
        .find(|m| m.role == ChatRole::User)
        .map(|m| m.content.as_str())
        .unwrap_or("");
    SessionRecord::title_from(first)
}

/// 展示行：只留 user / assistant 的纯文本，供列表预览与旧 UI 搜索。
///
/// 刻意**不带** tool_calls/tool 结果：预览里出现一屏 JSON 是噪音，
/// 而协议流已经在 `state.messages` 里完整保存了。
fn display_rows(history: &[ChatMessage]) -> Vec<StoredMessage> {
    history
        .iter()
        .filter(|m| matches!(m.role, ChatRole::User | ChatRole::Assistant))
        .filter(|m| !m.content.trim().is_empty())
        .map(|m| StoredMessage::plain(role_u8(&m.role), m.content.clone()))
        .collect()
}

fn stored_of(m: &ChatMessage) -> StoredMessage {
    StoredMessage {
        role: role_u8(&m.role),
        text: m.content.clone(),
        tool_calls: m
            .tool_calls
            .as_ref()
            .and_then(|c| serde_json::to_string(c).ok()),
        tool_call_id: m.tool_call_id.clone(),
    }
}

/// 角色编码：0=用户 1=智能体 2=轨迹 3=提示 4=轮次分隔 5=工具结果。
fn role_u8(r: &ChatRole) -> u8 {
    match r {
        ChatRole::User => 0,
        ChatRole::Assistant => 1,
        ChatRole::System => 3,
        ChatRole::Tool => 5,
    }
}

fn role_of(u: u8) -> Option<ChatRole> {
    match u {
        0 => Some(ChatRole::User),
        1 => Some(ChatRole::Assistant),
        3 => Some(ChatRole::System),
        5 => Some(ChatRole::Tool),
        // 2 轨迹 / 4 轮次分隔是 UI 概念，不属于协议流。
        _ => None,
    }
}

/// 从记录还原协议流。第二个返回值表示"是否来自结构化状态"。
///
/// 优先 `state.messages`（完整协议流）；旧记录只有 `messages`（展示行）时
/// 降级为纯文本历史——工具链已经不可还原，但对话内容还在。
fn history_of(rec: &SessionRecord) -> (Vec<ChatMessage>, bool) {
    if let Some(state) = &rec.state {
        if !state.messages.is_empty() {
            let out: Vec<ChatMessage> = state
                .messages
                .iter()
                .filter_map(|m| {
                    let role = role_of(m.role)?;
                    Some(ChatMessage {
                        role,
                        content: m.text.clone(),
                        tool_calls: m
                            .tool_calls
                            .as_ref()
                            .and_then(|c| serde_json::from_str(c).ok()),
                        tool_call_id: m.tool_call_id.clone(),
                    })
                })
                .collect();
            if !out.is_empty() {
                return (out, true);
            }
        }
    }
    let out = rec
        .messages
        .iter()
        .filter_map(|m| {
            let role = role_of(m.role)?;
            Some(ChatMessage {
                role,
                content: m.text.clone(),
                tool_calls: None,
                tool_call_id: None,
            })
        })
        .collect();
    (out, false)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn msg(role: ChatRole, text: &str) -> ChatMessage {
        ChatMessage {
            role,
            content: text.to_string(),
            tool_calls: None,
            tool_call_id: None,
        }
    }

    #[test]
    fn display_rows_only_keep_text_turns() {
        let history = vec![
            msg(ChatRole::User, "你好"),
            ChatMessage {
                role: ChatRole::Assistant,
                content: String::new(),
                tool_calls: Some(vec![base_llm::ToolCall {
                    id: "c1".into(),
                    name: "read".into(),
                    arguments: "{}".into(),
                }]),
                tool_call_id: None,
            },
            ChatMessage {
                role: ChatRole::Tool,
                content: "文件内容".into(),
                tool_calls: None,
                tool_call_id: Some("c1".into()),
            },
            msg(ChatRole::Assistant, "读完了"),
        ];
        let rows = display_rows(&history);
        assert_eq!(rows.len(), 2, "只留 user/assistant 的非空文本行");
        assert_eq!(rows[0].role, 0);
        assert_eq!(rows[1].role, 1);
    }

    #[test]
    fn state_roundtrip_keeps_tool_chain() {
        let snap = SessionSnapshot {
            session_id: "s1".into(),
            turn: 3,
            history: vec![
                msg(ChatRole::User, "读个文件"),
                ChatMessage {
                    role: ChatRole::Assistant,
                    content: String::new(),
                    tool_calls: Some(vec![base_llm::ToolCall {
                        id: "c1".into(),
                        name: "read".into(),
                        arguments: r#"{"path":"a.txt"}"#.into(),
                    }]),
                    tool_call_id: None,
                },
                ChatMessage {
                    role: ChatRole::Tool,
                    content: "内容".into(),
                    tool_calls: None,
                    tool_call_id: Some("c1".into()),
                },
            ],
        };
        let rec = SessionRecord {
            id: "s1".into(),
            title: "读个文件".into(),
            workspace: String::new(),
            profile: String::new(),
            cwd: String::new(),
            turns: snap.turn,
            prompt_tokens: 0,
            completion_tokens: 0,
            created_ms: 0,
            updated_ms: 0,
            messages: display_rows(&snap.history),
            state: Some(SessionState {
                messages: snap.history.iter().map(stored_of).collect(),
                rolling_summary: None,
                archived: Vec::new(),
            }),
        };
        let (history, from_state) = history_of(&rec);
        assert!(from_state, "应优先吃结构化状态");
        assert_eq!(history.len(), 3);
        assert_eq!(history[1].tool_calls.as_ref().unwrap()[0].id, "c1");
        assert_eq!(history[2].tool_call_id.as_deref(), Some("c1"));
    }

    #[test]
    fn legacy_record_degrades_to_text() {
        let rec = SessionRecord {
            id: "old".into(),
            title: "旧会话".into(),
            workspace: String::new(),
            profile: String::new(),
            cwd: String::new(),
            turns: 1,
            prompt_tokens: 0,
            completion_tokens: 0,
            created_ms: 0,
            updated_ms: 0,
            messages: vec![
                StoredMessage::plain(0, "问"),
                StoredMessage::plain(1, "答"),
            ],
            state: None,
        };
        let (history, from_state) = history_of(&rec);
        assert!(!from_state);
        assert_eq!(history.len(), 2);
        assert!(history[1].tool_calls.is_none());
    }

    #[test]
    fn title_uses_first_user_line() {
        let h = vec![msg(ChatRole::User, "  第一行\n第二行")];
        assert_eq!(title_of(&h), "第一行");
    }
}
