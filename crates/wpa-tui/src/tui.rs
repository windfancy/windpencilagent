//! 终端前端：只把 `Vec<PageSpec>` 画成字符界面，只把按键翻译成"宿主动作"。
//!
//! ## 边界
//!
//! - 不认识 todo / memory / skill 的任何存储格式：这些页的数据来自组件自己声明的
//!   `views()`，本文件只按 block 的形状排版；
//! - 不做业务判断：行内动作只有"宿主登记过的名字"能触发（`pages::is_known_action`）；
//! - 内核（`wpa-core`）完全不知道它存在：本 crate 依赖 engine + ui-model，反向没有依赖。
//!
//! ## 线程模型
//!
//! 终端线程只做渲染与按键；回合跑在独立线程里（自己建 current_thread runtime），
//! 通过三块共享状态通信：事件队列、审批队列、回合结果。终端永远不阻塞在模型调用上。

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use crossterm::{execute, terminal};
use ratatui::prelude::*;
use ratatui::widgets::{Block as TuiBlock, Borders, List, ListItem, Paragraph, Wrap};

use wpa_engine::config::AppConfig;
use wpa_engine::{ApprovalBridge, ApprovalChoice, MinimalOpts, PendingApproval, SessionPersist};
use wpa_ui_model::{Block, PageSpec, Tone};

/// 回合结束后回填给界面的结果。
type TurnResult = Result<String, String>;

#[derive(Default)]
struct Shared {
    /// 内核发来的界面事件（增量文本、工具起止、提示）。
    events: Mutex<Vec<wpa_core::AgentEvent>>,
    /// 等待用户裁决的审批。
    approvals: Mutex<Vec<PendingApproval>>,
    /// 已完成回合的结果（取走即清空）。
    done: Mutex<Option<TurnResult>>,
}

/// 一条聊天记录（只用于显示，真正的历史在内核里）。
struct ChatLine {
    role: &'static str,
    text: String,
}

struct App {
    cfg: AppConfig,
    /// 配置文件路径：动作里"写回配置"要用（以前按 app_root 猜，换目录就写错）
    cfg_path: PathBuf,
    /// 空间注册表：与桌面端同一份，动作路由要用它做切换 / 新建 / 保存
    ws: Option<workspace_core::WorkspaceRegistry>,
    /// 编辑型页面的选中态（动作路由按它决定"编辑哪一个"）
    psel: wpa_engine::PageSel,
    agent: Arc<Mutex<Option<wpa_core::Agent>>>,
    persist: Option<SessionPersist>,
    session: String,
    report: wpa_engine::InstallReport,
    pages: Vec<PageSpec>,
    cur: usize,
    /// 当前页里"可选中行"的下标（对应本页所有带 key 的行，按渲染顺序）。
    sel: usize,
    chat: Vec<ChatLine>,
    input: String,
    busy: bool,
    status: String,
    /// 破坏性动作的待确认项：`(动作, key)`。终端没有模态框，靠"再执行一次"确认。
    pending_confirm: Option<(String, String)>,
    shared: Arc<Shared>,
    bridge: Arc<ApprovalBridge>,
    cancel: Arc<AtomicBool>,
    /// 上次写入状态栏的时间戳（错误 5 秒后自动消失）。
    status_at: Option<std::time::Instant>,
}

pub fn run(cfg: AppConfig, cfg_path: PathBuf) -> anyhow::Result<()> {
    let mut app = App::new(cfg, cfg_path)?;
    app.main_loop()
}

impl App {
    fn new(cfg: AppConfig, cfg_path: PathBuf) -> anyhow::Result<Self> {
        let session = "default".to_string();
        let cwd = std::env::current_dir().ok();

        // 审批桥：终端里没有弹窗，等待期间由状态栏显示、按 y/n 裁决。
        let (bridge, rx) = ApprovalBridge::new(Duration::from_secs(120));
        let shared = Arc::new(Shared::default());
        {
            // 审批请求是 async 通道：用一条独立线程把它搬进共享队列，
            // 终端主循环只做"取一眼、画出来"，不碰 async。
            let shared = shared.clone();
            std::thread::spawn(move || {
                let mut rx = rx;
                while let Some(p) = rx.blocking_recv() {
                    shared.approvals.lock().unwrap().push(p);
                }
            });
        }

        let cancel = Arc::new(AtomicBool::new(false));
        let opts = MinimalOpts {
            workspace_root: cwd.clone(),
            read_only: false,
            auto_approve: cfg.run.auto_approve,
            approval: Some(bridge.clone()),
            cancel_token: Some(cancel.clone()),
            ..Default::default()
        };
        let (mut agent, report) = wpa_engine::minimal_agent_report(&cfg, opts)
            .map_err(|e| anyhow::anyhow!("装配失败：{e}"))?;
        attach_external_use(&mut agent, &cfg);

        // 事件 → 共享队列。闭包里只做 push，渲染线程负责解释。
        {
            let shared = shared.clone();
            agent = agent.with_events(Arc::new(move |e: &wpa_core::AgentEvent| {
                shared.events.lock().unwrap().push(e.clone());
            }));
        }

        let meta = wpa_engine::SessionMeta {
            workspace: String::new(),
            profile: cfg.llm.model.clone(),
            cwd: cwd.map(|p| p.display().to_string()).unwrap_or_default(),
        };
        let mut persist = match SessionPersist::open(&cfg.data_root(), &session, meta) {
            Ok(p) => Some(p),
            Err(e) => {
                // 不落盘不是致命错误（另一个进程可能占着库），但必须说出来。
                tracing::warn!("会话不会保存：{e}");
                None
            }
        };
        if let Some(p) = &persist {
            if let Err(e) = p.restore(&mut agent) {
                tracing::warn!("会话恢复失败：{e}");
            }
        }

        let ws = workspace_core::WorkspaceRegistry::open(cfg.workspaces_root()).ok();
        let mut app = App {
            cfg,
            cfg_path,
            ws,
            psel: wpa_engine::PageSel::default(),
            agent: Arc::new(Mutex::new(Some(agent))),
            persist: persist.take(),
            session,
            report,
            pages: Vec::new(),
            cur: 0,
            sel: 0,
            chat: Vec::new(),
            input: String::new(),
            busy: false,
            pending_confirm: None,
            status: String::new(),
            shared,
            bridge,
            cancel,
            status_at: None,
        };
        app.restore_chat();
        app.replan();
        Ok(app)
    }

    /// 从内核历史恢复气泡（关掉重开还能看到上下文）。
    fn restore_chat(&mut self) {
        let guard = self.agent.lock().unwrap();
        let Some(agent) = guard.as_ref() else { return };
        let mut restored = Vec::new();
        for m in agent.history() {
            let role = match m.role {
                base_llm::ChatRole::User => "你",
                base_llm::ChatRole::Assistant => "模型",
                _ => continue,
            };
            restored.push(ChatLine { role, text: m.content.clone() });
        }
        drop(guard);
        self.chat.extend(restored);
    }

    /// 切到另一个落盘会话：整体重装配（事件回调要重挂），再恢复历史。
    ///
    /// 为什么不"只换历史"：会话决定的是内核的模型上下文，工具面与审批桥
    /// 都挂在同一次装配上；只改 `session` 字段会让下一回合写进旧的库。
    fn open_session(&mut self, id: &str) {
        if self.busy {
            self.set_status("正在生成：先 Ctrl+C 取消，再切会话");
            return;
        }
        let cwd = std::env::current_dir().ok();
        let opts = MinimalOpts {
            workspace_root: cwd.clone(),
            read_only: false,
            auto_approve: self.cfg.run.auto_approve,
            approval: Some(self.bridge.clone()),
            cancel_token: Some(self.cancel.clone()),
            ..Default::default()
        };
        let (mut agent, report) = match wpa_engine::minimal_agent_report(&self.cfg, opts) {
            Ok(v) => v,
            Err(e) => {
                self.set_status(format!("装配失败：{e}"));
                return;
            }
        };
        attach_external_use(&mut agent, &self.cfg);
        {
            let shared = self.shared.clone();
            agent = agent.with_events(Arc::new(move |e: &wpa_core::AgentEvent| {
                shared.events.lock().unwrap().push(e.clone());
            }));
        }
        let meta = wpa_engine::SessionMeta {
            workspace: String::new(),
            profile: self.cfg.llm.model.clone(),
            cwd: cwd.map(|p| p.display().to_string()).unwrap_or_default(),
        };
        let persist = match wpa_engine::SessionPersist::open(&self.cfg.data_root(), id, meta) {
            Ok(p) => {
                if let Err(e) = p.restore(&mut agent) {
                    self.set_status(format!("会话恢复失败：{e}"));
                }
                Some(p)
            }
            Err(e) => {
                self.set_status(format!("会话打不开（本轮不落盘）：{e}"));
                None
            }
        };
        self.agent = Arc::new(Mutex::new(Some(agent)));
        self.persist = persist;
        self.session = id.to_string();
        self.report = report;
        self.chat.clear();
        self.restore_chat();
        self.replan();
        self.set_status(format!("已切到会话 {id}（{} 条历史）", self.chat.len()));
    }

    /// 重建页面：宿主 9 页 + 组件声明的页。
    ///
    /// 每次回合结束都重建：组件的数据（任务、记忆）在回合里会变，
    /// 不重建就会看到"改了但页面没变"。
    fn replan(&mut self) {
        let mut snap = wpa_engine::Snapshot {
            version: env!("CARGO_PKG_VERSION").to_string(),
            model: self.cfg.llm.model.clone(),
            data_root: self.cfg.data_root().display().to_string(),
            warnings: self.report.warnings.clone(),
            ..Default::default()
        };

        if let Some(agent) = self.agent.lock().unwrap().as_ref() {
            let briefs = agent.tools().briefs();
            snap.tool_count = briefs.len();
            snap.tools = briefs
                .into_iter()
                .map(|(name, brief, risk)| {
                    let from = self
                        .report
                        .loaded
                        .iter()
                        .find(|c| c.tools.iter().any(|t| t == &name))
                        .map(|c| c.id.clone())
                        .unwrap_or_else(|| "core".to_string());
                    wpa_engine::ToolRow { name, group: from, risk, description: brief }
                })
                .collect();
        }

        // 组件页：与桌面端同一个合成函数（文件层面 + 装配层面），
        // 否则"终端里看到的组件"和"桌面里看到的"会不一样。
        let health = self
            .report
            .host
            .as_ref()
            .map(|h| h.health())
            .unwrap_or_default();
        snap.components = wpa_engine::components_admin::rows(
            &self.cfg,
            &self.report.loaded,
            &self.report.views,
            &health,
        );

        if let Some(p) = &self.persist {
            snap.sessions = p
                .list()
                .iter()
                .map(|r| wpa_engine::SessionRow {
                    id: r.id.clone(),
                    title: r.title.clone(),
                    updated_ms: r.updated_ms,
                    turns: r.turns,
                    workspace: r.workspace.clone(),
                    profile: r.profile.clone(),
                })
                .collect();
        }

        snap.domains = wpa_engine::domain::list(&self.cfg.domains_root(), &self.cfg.domain.active)
            .into_iter()
            .map(|d| wpa_engine::DomainCardRow {
                id: d.id,
                name: d.name,
                kind: d.kind,
                summary: d.summary,
                components: d.component_ids,
                skills: d.skills,
                tools: 0,
                knowledge_entries: d.knowledge_entries,
                persona: d.persona,
                workflow_text: d.workflow_text,
                constraints_text: d.constraints_text,
                kb: d.kb,
                external: d.external,
                has_workflow: d.has_workflow,
                active: d.active,
                error: d.error.unwrap_or_default(),
            })
            .collect();

        snap.models = self
            .cfg
            .llm
            .profiles
            .iter()
            .map(|p| wpa_engine::ModelRow {
                name: p.name.clone(),
                model: p.model.clone(),
                base_url: p.base_url.clone(),
                context_window: p.context_window.unwrap_or(32_000),
                tools_ok: p.supports_tools.unwrap_or(true),
                vision: p.supports_vision.unwrap_or(false),
                active: self.cfg.llm.active.as_deref() == Some(p.name.as_str()),
                enabled: p.enabled,
                fallback: self.cfg.llm.fallback.iter().any(|f| f == &p.name),
            })
            .collect();

        // 组件页从组件自己声明的 views 来：**不读组件存储**，只看它声明了什么。
        // 每次都重取：组件的数据（任务、记忆）在回合里会变。
        if let Some(h) = &self.report.host {
            self.report.views = h.all_views();
        }
        let views = self.report.views.clone();
        snap.attach_pages(&self.cfg, &views);
        self.pages = snap.pages.clone();
        if self.cur >= self.pages.len() {
            self.cur = 0;
        }
        self.sel = 0;
    }

    fn main_loop(&mut self) -> anyhow::Result<()> {
        terminal::enable_raw_mode()?;
        let mut stdout = std::io::stdout();
        execute!(stdout, terminal::EnterAlternateScreen)?;
        let backend = CrosstermBackend::new(stdout);
        let mut term = Terminal::new(backend)?;

        let result = self.event_loop(&mut term);

        terminal::disable_raw_mode()?;
        execute!(term.backend_mut(), terminal::LeaveAlternateScreen)?;
        term.show_cursor()?;
        result
    }

    fn event_loop(&mut self, term: &mut Terminal<CrosstermBackend<std::io::Stdout>>) -> anyhow::Result<()> {
        loop {
            self.pump();
            term.draw(|f| self.draw(f))?;
            if event::poll(Duration::from_millis(120))? {
                if let Event::Key(k) = event::read()? {
                    if k.kind == KeyEventKind::Press && self.on_key(k)? {
                        return Ok(());
                    }
                }
            }
        }
    }

    /// 把共享队列里的东西搬进本地状态。
    fn pump(&mut self) {
        // 事件
        let events: Vec<_> = std::mem::take(&mut *self.shared.events.lock().unwrap());
        for e in events {
            use wpa_core::AgentEvent as E;
            match e {
                E::AssistantText { text, .. } => {
                    if let Some(last) = self.chat.last_mut() {
                        if last.role == "模型" && last.text.is_empty() {
                            last.text = text;
                            continue;
                        }
                    }
                    self.chat.push(ChatLine { role: "模型", text });
                }
                E::AssistantDelta { delta, .. } => {
                    if let Some(last) = self.chat.last_mut() {
                        if last.role == "模型" {
                            last.text.push_str(&delta);
                            continue;
                        }
                    }
                    self.chat.push(ChatLine { role: "模型", text: delta });
                }
                E::ToolStart { tool, .. } => {
                    self.chat.push(ChatLine { role: "工具", text: format!("→ {tool}") });
                }
                E::ToolEnd { tool, ok, preview, duration_ms, .. } => {
                    self.chat.push(ChatLine {
                        role: "工具",
                        text: format!(
                            "← {tool} {} {}ms {}",
                            if ok { "ok" } else { "失败" },
                            duration_ms,
                            preview.chars().take(120).collect::<String>()
                        ),
                    });
                }
                E::Notice(t) => self.set_status(t),
                _ => {}
            }
        }

        // 回合结果。先把值取出来再动 `self`：`MutexGuard` 活到语句末尾，
        // 就地 `if let` 会把 `&mut self` 借到整个块里（借用检查器不让过）。
        let done = { self.shared.done.lock().unwrap().take() };
        if let Some(res) = done {
            self.busy = false;
            match res {
                Ok(_) => {}
                Err(e) => {
                    self.chat.push(ChatLine { role: "错误", text: e.clone() });
                    self.set_status(format!("回合失败：{e}"));
                }
            }
            // 落盘 + 重建页面（组件数据可能变了）
            let saved = {
                let agent = self.agent.lock().unwrap();
                match (self.persist.as_mut(), agent.as_ref()) {
                    (Some(p), Some(a)) => p.save(a).err(),
                    _ => None,
                }
            };
            if let Some(e) = saved {
                self.set_status(format!("会话未保存：{e}"));
            }
            self.replan();
        }

        // 状态栏超时清空
        if let Some(t) = self.status_at {
            if t.elapsed() > Duration::from_secs(6) {
                self.status.clear();
                self.status_at = None;
            }
        }
    }

    fn set_status(&mut self, s: impl Into<String>) {
        self.status = s.into();
        self.status_at = Some(std::time::Instant::now());
    }

    // -----------------------------------------------------------------------
    // 按键
    // -----------------------------------------------------------------------

    /// 返回 true = 退出。
    fn on_key(&mut self, k: KeyEvent) -> anyhow::Result<bool> {
        // 审批优先：有审批时 y/n 只用于裁决，不能被打字吃掉。
        let pending = self.shared.approvals.lock().unwrap().first().cloned();
        if let Some(p) = pending {
            match k.code {
                KeyCode::Char('y') | KeyCode::Char('Y') => {
                    self.bridge.resolve(p.id, ApprovalChoice::Once);
                    self.shared.approvals.lock().unwrap().remove(0);
                    self.set_status("已批准");
                    return Ok(false);
                }
                KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc => {
                    self.bridge.resolve(p.id, ApprovalChoice::Deny);
                    self.shared.approvals.lock().unwrap().remove(0);
                    self.set_status("已拒绝");
                    return Ok(false);
                }
                _ => {}
            }
        }

        if k.modifiers.contains(KeyModifiers::CONTROL) && k.code == KeyCode::Char('c') {
            if self.busy {
                self.cancel.store(true, Ordering::SeqCst);
                self.set_status("正在取消…");
                return Ok(false);
            }
            return Ok(true);
        }

        match k.code {
            KeyCode::Tab => {
                if !self.pages.is_empty() {
                    self.cur = (self.cur + 1) % self.pages.len();
                    self.sel = 0;
                    self.pending_confirm = None;
                }
            }
            KeyCode::BackTab => {
                if !self.pages.is_empty() {
                    self.cur = (self.cur + self.pages.len() - 1) % self.pages.len();
                    self.sel = 0;
                    self.pending_confirm = None;
                }
            }
            KeyCode::Up if self.input.is_empty() => {
                self.sel = self.sel.saturating_sub(1);
                self.pending_confirm = None;
            }
            KeyCode::Down if self.input.is_empty() => {
                let n = self.selectable_rows();
                if n > 0 && self.sel + 1 < n {
                    self.sel += 1;
                    self.pending_confirm = None;
                }
            }
            KeyCode::Char(c) if c.is_ascii_digit() && c != '0' && self.input.is_empty() => {
                let idx = c as usize - '1' as usize;
                self.run_action(idx);
            }
            KeyCode::Enter => {
                if self.busy {
                    self.set_status("正在生成，Ctrl+C 取消");
                } else {
                    self.submit();
                }
            }
            KeyCode::Backspace => {
                self.input.pop();
            }
            KeyCode::Char(c) => {
                if self.input.len() < 4000 {
                    self.input.push(c);
                }
            }
            KeyCode::Esc => {
                self.input.clear();
            }
            _ => {}
        }
        Ok(false)
    }

    /// 当前页里可选中行的数量（有 key 的行）。
    fn selectable_rows(&self) -> usize {
        let Some(p) = self.pages.get(self.cur) else { return 0 };
        p.blocks
            .iter()
            .map(|b| match b {
                Block::Entries(v) => v.iter().filter(|r| !r.key.is_empty()).count(),
                Block::Table { rows, .. } => rows.iter().filter(|r| !r.key.is_empty()).count(),
                Block::Board(v) => v.iter().flat_map(|l| l.rows.iter()).filter(|r| !r.key.is_empty()).count(),
                _ => 0,
            })
            .sum()
    }

    /// 触发当前选中行的第 `idx` 个动作（0-based）。
    fn run_action(&mut self, idx: usize) {
        let Some(page) = self.pages.get(self.cur) else { return };
        let mut n = 0usize;
        for b in &page.blocks {
            let rows: Vec<&wpa_ui_model::Row> = match b {
                Block::Entries(v) => v.iter().collect(),
                Block::Table { rows, .. } => rows.iter().collect(),
                Block::Board(v) => v.iter().flat_map(|l| l.rows.iter()).collect(),
                _ => continue,
            };
            for r in rows {
                if r.key.is_empty() {
                    continue;
                }
                if n == self.sel {
                    if let Some(action) = r.actions.get(idx) {
                        let (action, key) = (action.clone(), r.key.clone());
                        self.dispatch(&action, &key);
                    }
                    return;
                }
                n += 1;
            }
        }
    }

    /// 动作 → 引擎路由 → 效果落地。
    ///
    /// 语义只在 `wpa_engine::actions`（与桌面端同一份）；终端这边只把效果翻译成
    /// 状态行、工具调用与重绘。终端没有对话框，选择器类动作只报"去桌面端做"，
    /// 不假装成功。
    fn dispatch(&mut self, action: &str, key: &str) {
        if !wpa_engine::pages::is_known_action(action) {
            self.set_status(format!("未登记的动作：{action}"));
            return;
        }
        // 破坏性动作要两次：第一次只提示，第二次（同动作同 key）才执行。
        // 终端没有模态框，这是最接近"二次确认"的做法。
        if wpa_engine::is_destructive(action) {
            let want = (action.to_string(), key.to_string());
            if self.pending_confirm.as_ref() != Some(&want) {
                self.pending_confirm = Some(want);
                let label = wpa_engine::pages::action_label(action).unwrap_or(action);
                self.set_status(format!(
                    "{label}「{key}」不可撤销：再执行一次确认（换行/切页即取消）"
                ));
                return;
            }
            self.pending_confirm = None;
        } else {
            self.pending_confirm = None;
        }
        let page = self.pages.get(self.cur).map(|p| p.id.clone()).unwrap_or_default();
        let cfg_path = self.cfg_path.clone();
        // 终端不做表单输入：草稿永远为空（表单类动作会明确提示"先填内容"）。
        let mut drafts = std::collections::BTreeMap::new();
        let mut psel = self.psel.clone();
        let out = {
            let mut ctx = wpa_engine::ActionCtx {
                cfg: &mut self.cfg,
                cfg_path: &cfg_path,
                ws: self.ws.as_ref(),
                page: &page,
                drafts: &mut drafts,
                sel: &mut psel,
            };
            wpa_engine::route(action, key, &mut ctx)
        };
        self.psel = psel;
        match out {
            Ok(effects) => self.apply_effects(effects),
            Err(wpa_engine::ActionError::Unknown(a)) => {
                self.set_status(format!("未登记的动作：{a}"))
            }
        }
    }

    fn apply_effects(&mut self, effects: Vec<wpa_engine::Effect>) {
        use wpa_engine::{Effect, Reload};
        for e in effects {
            match e {
                Effect::Say(msg) => self.set_status(msg),
                Effect::Tool { name, args } => self.tool_call(&name, args),
                Effect::Open(dir) => self.set_status(format!("目录：{}", dir.display())),
                Effect::PickFile { title, .. } | Effect::PickDir { title, .. } => self
                    .set_status(format!(
                        "终端没有「{title}」对话框：请用桌面端操作，或直接把文件放进目录"
                    )),
                Effect::Reload(Reload::None) => {}
                Effect::Reload(Reload::Snapshot) => self.replan(),
                Effect::Reload(Reload::Rebuild) => self.rebuild_agent(),
                Effect::Session(cmd) => self.session_cmd(cmd),
                Effect::TestModel(name) => self.probe_model(&name),
                Effect::ResetBreaker(id) => self.set_status(format!(
                    "组件 {id}：终端不持有宿主句柄，重启即复位熔断"
                )),
            }
        }
    }

    /// 真测一次档案连通性。终端同步等（自带 5 秒超时），结果进状态行。
    fn probe_model(&mut self, name: &str) {
        self.set_status(format!("正在测试 {name} …"));
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        match rt.block_on(wpa_engine::llm::probe_model(&self.cfg, name)) {
            Ok(m) => self.set_status(m),
            Err(e) => self.set_status(e),
        }
    }

    /// 会话类动作。终端没有"预览"和"导出"，如实说，不假装。
    fn session_cmd(&mut self, cmd: wpa_engine::SessionCmd) {
        use wpa_engine::SessionCmd;
        match cmd {
            SessionCmd::New => {
                let id = format!("s{}", wpa_engine::actions::now_ms());
                self.open_session(&id);
            }
            SessionCmd::Open(id) => self.open_session(&id),
            SessionCmd::Delete(id) => {
                // 只删落盘记录，不动内核里正在用的会话——用户可能正等着它回答。
                let meta = wpa_engine::SessionMeta {
                    workspace: String::new(),
                    profile: self.cfg.llm.model.clone(),
                    cwd: String::new(),
                };
                match wpa_engine::SessionPersist::open(&self.cfg.data_root(), &id, meta) {
                    Ok(p) => match p.delete() {
                        Ok(true) => {
                            self.set_status(format!("会话 {id} 已删除"));
                            self.replan();
                        }
                        Ok(false) => self.set_status(format!("会话 {id} 不存在")),
                        Err(e) => self.set_status(format!("删除失败：{e}")),
                    },
                    Err(e) => self.set_status(format!("打开失败：{e}")),
                }
            }
            SessionCmd::Export(id) => {
                self.set_status(format!("会话 {id}：终端不支持导出，用桌面端「导出」"))
            }
            SessionCmd::Preview(id) => {
                self.set_status(format!("会话 {id}：终端不支持预览，用桌面端「预览」"))
            }
        }
    }

    /// 重建装配（配置 / 组件 / 领域变了）：沿用当前会话 id 重新装配一遍。
    fn rebuild_agent(&mut self) {
        let id = self.session.clone();
        self.open_session(&id);
        self.replan();
    }

    /// 重新向组件要一次页面（数据可能变了）。
    fn refresh_views(&mut self) {
        self.replan();
    }

    /// 通过工具层执行（组件写操作一律走工具，界面不直接碰存储）。
    fn tool_call(&mut self, tool: &str, args: serde_json::Value) {
        // 先把"工具句柄 + 回合号 + 上下文"从锁里取出来，再放掉锁：
        // 调用期间可能要几百毫秒，一直握着 agent 锁会让后台回合线程干等，
        // 用户看到的是"界面卡住"。
        let payload = {
            let guard = self.agent.lock().unwrap();
            match guard.as_ref() {
                Some(a) => a.tools().get(tool).map(|t| (t, a.turn_no())),
                None => None,
            }
        };
        let Some((handle, turn)) = payload else {
            // 两种失败要分开说，否则"会话未就绪"会把"工具名写错"盖住。
            if self.agent.lock().unwrap().is_none() {
                self.set_status("会话未就绪");
            } else {
                self.set_status(format!("工具 {tool} 未装载"));
            }
            return;
        };
        let ctx = wpa_api::ToolCtx {
            session_id: self.session.clone(),
            turn,
            workspace_root: std::env::current_dir().ok(),
            scope: self.cfg.scope.authorized.clone(),
            denylist: self.cfg.scope.denylist.clone(),
            read_only: false,
        };
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        let out = rt.block_on(handle.call(&ctx, args));
        if out.ok {
            self.set_status(out.content);
        } else {
            self.set_status(format!("{tool} 失败：{}", out.content));
        }
        self.refresh_views();
    }

    // -----------------------------------------------------------------------
    // 发送
    // -----------------------------------------------------------------------

    fn submit(&mut self) {
        let text = self.input.trim().to_string();
        if text.is_empty() {
            return;
        }
        self.input.clear();
        self.chat.push(ChatLine { role: "你", text: text.clone() });
        self.busy = true;
        self.cancel.store(false, Ordering::SeqCst);

        let slot = self.agent.clone();
        let shared = self.shared.clone();
        std::thread::spawn(move || {
            let mut guard = slot.lock().unwrap();
            let Some(agent) = guard.as_mut() else {
                shared.done.lock().unwrap().replace(Err("会话未就绪".into()));
                return;
            };
            let rt = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
                Ok(rt) => rt,
                Err(e) => {
                    shared.done.lock().unwrap().replace(Err(e.to_string()));
                    return;
                }
            };
            let res = rt.block_on(agent.turn(&text));
            shared.done.lock().unwrap().replace(match res {
                Ok(o) => Ok(o.text),
                Err(e) => Err(e.to_string()),
            });
        });
    }

    // -----------------------------------------------------------------------
    // 渲染
    // -----------------------------------------------------------------------

    fn draw(&self, f: &mut Frame) {
        let area = f.area();
        let chunks = Layout::vertical([
            Constraint::Length(3),
            Constraint::Min(3),
            Constraint::Length(3),
        ])
        .split(area);

        // 顶栏：工具数 = 内置 4 个 + 组件注册的。
        let model = if self.cfg.llm.model.is_empty() { "未配置模型" } else { &self.cfg.llm.model };
        let tool_total = 4 + self.report.loaded.iter().map(|c| c.tools.len()).sum::<usize>();
        let title = format!(
            " windpencilagent {} · {} · {} 个工具{}",
            env!("CARGO_PKG_VERSION"),
            model,
            tool_total,
            if self.busy { " · 生成中…" } else { "" }
        );
        f.render_widget(
            Paragraph::new(title).block(TuiBlock::default().borders(Borders::ALL)),
            chunks[0],
        );

        // 左导航 + 右内容
        let body = Layout::horizontal([Constraint::Length(18), Constraint::Min(20)]).split(chunks[1]);
        let items: Vec<ListItem> = self
            .pages
            .iter()
            .enumerate()
            .map(|(i, p)| {
                let mark = if i == self.cur { "▸ " } else { "  " };
                ListItem::new(format!("{mark}{}", p.title))
            })
            .collect();
        f.render_widget(
            List::new(items).block(TuiBlock::default().borders(Borders::ALL).title(" 页面 ")),
            body[0],
        );

        if self.pages.get(self.cur).map(|p| p.id == wpa_ui_model::ids::CHAT).unwrap_or(true) {
            self.draw_chat(f, body[1]);
        } else if let Some(page) = self.pages.get(self.cur) {
            self.draw_page(f, body[1], page);
        }

        // 底栏：审批 > 状态 > 输入
        let pending = self.shared.approvals.lock().unwrap().first().cloned();
        let bottom = if let Some(p) = pending {
            let mut s = format!(
                "审批：{} {} {} — [y] 允许一次  [n] 拒绝",
                p.tool,
                p.risk,
                p.args.chars().take(80).collect::<String>()
            );
            if let Some(r) = p.reason {
                s.push_str(&format!("（{r}）"));
            }
            s
        } else if !self.status.is_empty() {
            self.status.clone()
        } else {
            let mut s = format!("› {}", self.input);
            if self.input.is_empty() {
                s.push_str("（输入消息，Tab 切页，↑↓ 选行，数字键执行动作，Ctrl+C 退出）");
            }
            s
        };
        f.render_widget(
            Paragraph::new(bottom)
                .wrap(Wrap { trim: false })
                .block(TuiBlock::default().borders(Borders::ALL)),
            chunks[2],
        );
    }

    fn draw_chat(&self, f: &mut Frame, area: Rect) {
        // 内宽（左右各一条边框）。滚动量要按**显示宽度**算：中文一字占两列，
        // 按 char 数算出来的行数偏小，贴底时最后几行会被截掉。
        let width = area.width.saturating_sub(2).max(1) as usize;
        let mut lines: Vec<Line> = Vec::new();
        let mut total_rows = 0usize;
        for c in &self.chat {
            let (color, label) = match c.role {
                "你" => (Color::Cyan, "你"),
                "模型" => (Color::Green, "模型"),
                "工具" => (Color::Yellow, "工具"),
                _ => (Color::Red, "错误"),
            };
            lines.push(Line::from(vec![
                Span::styled(format!("{label} "), Style::default().fg(color)),
            ]));
            total_rows += 1;
            for l in c.text.lines() {
                total_rows += wrapped_rows(l, width);
                lines.push(Line::from(format!("  {l}")));
            }
            lines.push(Line::from(""));
            total_rows += 1;
        }
        let para = Paragraph::new(lines)
            .block(TuiBlock::default().borders(Borders::ALL).title(" 对话 "))
            .wrap(Wrap { trim: false });
        // 贴底：只显示最后 area.height 行
        let h = area.height.saturating_sub(2) as usize;
        let scroll = total_rows.saturating_sub(h);
        f.render_widget(para.scroll((scroll.min(u16::MAX as usize) as u16, 0)), area);
    }

    fn draw_page(&self, f: &mut Frame, area: Rect, page: &PageSpec) {
        let mut lines: Vec<Line> = Vec::new();
        let mut selected_line: Option<usize> = None;
        let mut n = 0usize;

        lines.push(Line::from(Span::styled(
            page.title.clone(),
            Style::default().add_modifier(Modifier::BOLD),
        )));
        if !page.desc.is_empty() {
            lines.push(Line::from(Span::styled(
                page.desc.clone(),
                Style::default().fg(Color::DarkGray),
            )));
        }
        lines.push(Line::from(""));

        for b in &page.blocks {
            match b {
                Block::Stats(v) => {
                    let text = v
                        .iter()
                        .map(|s| {
                            if s.hint.is_empty() {
                                format!("{} {}", s.label, s.value)
                            } else {
                                format!("{} {}（{}）", s.label, s.value, s.hint)
                            }
                        })
                        .collect::<Vec<_>>()
                        .join("   ");
                    lines.push(Line::from(Span::styled(text, Style::default().fg(Color::Cyan))));
                    lines.push(Line::from(""));
                }
                Block::Facts(v) => {
                    for (k, val) in v {
                        lines.push(Line::from(format!("{k}：{val}")));
                    }
                    lines.push(Line::from(""));
                }
                Block::Text { title, body } => {
                    if !title.is_empty() {
                        lines.push(Line::from(Span::styled(
                            title.clone(),
                            Style::default().add_modifier(Modifier::UNDERLINED),
                        )));
                    }
                    for l in body.lines() {
                        lines.push(Line::from(format!("  {l}")));
                    }
                    lines.push(Line::from(""));
                }
                Block::Form { fields, submit } => {
                    for fd in fields {
                        let val = if fd.value.is_empty() { "（空）".to_string() } else { fd.value.clone() };
                        lines.push(Line::from(vec![
                            Span::styled(format!("{:<24}", fd.label), Style::default().fg(Color::Gray)),
                            Span::raw(val),
                            Span::styled("  （终端只读，改配置请用桌面端）", Style::default().fg(Color::DarkGray)),
                        ]));
                    }
                    // 提交按钮在终端里不画（只读），但要显示"这一块是可保存的"，
                    // 否则同一份页面契约在 TUI 与 GUI 里看起来像两种结构。
                    if let Some(s) = submit {
                        lines.push(Line::from(Span::styled(
                            format!(
                                "  [{}]（桌面端可提交）",
                                wpa_engine::pages::action_label(s).unwrap_or(s)
                            ),
                            Style::default().fg(Color::DarkGray),
                        )));
                    }
                    lines.push(Line::from(""));
                }
                Block::Entries(rows) => {
                    for r in rows {
                        let mut spans = vec![Span::raw("  ".to_string())];
                        spans.push(Span::styled(
                            r.cells.first().cloned().unwrap_or_default(),
                            tone_style(r.tone),
                        ));
                        if let Some(a) = r.actions.first() {
                            spans.push(Span::styled(
                                format!("   [{}]", wpa_engine::pages::action_label(a).unwrap_or(a)),
                                Style::default().fg(Color::DarkGray),
                            ));
                        }
                        if !r.key.is_empty() {
                            if n == self.sel {
                                selected_line = Some(lines.len());
                            }
                            n += 1;
                        }
                        lines.push(Line::from(spans));
                    }
                    lines.push(Line::from(""));
                }
                Block::Table { columns, rows } => {
                    let header = columns
                        .iter()
                        .map(|c| format!("{:<width$}", c.label, width = c.weight.max(4) as usize))
                        .collect::<String>();
                    lines.push(Line::from(Span::styled(
                        header,
                        Style::default().add_modifier(Modifier::BOLD).fg(Color::Gray),
                    )));
                    for r in rows {
                        let text = columns
                            .iter()
                            .enumerate()
                            .map(|(i, c)| {
                                format!(
                                    "{:<width$}",
                                    r.cells.get(i).cloned().unwrap_or_default(),
                                    width = c.weight.max(4) as usize
                                )
                            })
                            .collect::<String>();
                        if !r.key.is_empty() {
                            if n == self.sel {
                                selected_line = Some(lines.len());
                            }
                            n += 1;
                        }
                        lines.push(Line::from(Span::styled(text, tone_style(r.tone))));
                    }
                    lines.push(Line::from(""));
                }
                Block::Board(lanes) => {
                    for lane in lanes {
                        lines.push(Line::from(Span::styled(
                            format!("── {}（{}）", lane.title, lane.rows.len()),
                            Style::default().fg(Color::Gray),
                        )));
                        for r in &lane.rows {
                            if !r.key.is_empty() {
                                if n == self.sel {
                                    selected_line = Some(lines.len());
                                }
                                n += 1;
                            }
                            let mut spans = vec![Span::raw("  □ ".to_string())];
                            spans.push(Span::styled(
                                r.cells.first().cloned().unwrap_or_default(),
                                tone_style(r.tone),
                            ));
                            if !r.actions.is_empty() {
                                let labels = r
                                    .actions
                                    .iter()
                                    .enumerate()
                                    .map(|(i, a)| {
                                        format!("[{}]{}", i + 1, wpa_engine::pages::action_label(a).unwrap_or(a))
                                    })
                                    .collect::<Vec<_>>()
                                    .join(" ");
                                spans.push(Span::styled(
                                    format!("   {labels}"),
                                    Style::default().fg(Color::DarkGray),
                                ));
                            }
                            lines.push(Line::from(spans));
                        }
                    }
                    lines.push(Line::from(""));
                }
            }
        }

        if lines.is_empty() || lines.iter().all(|l| l.to_string().trim().is_empty()) {
            lines.push(Line::from(Span::styled(
                page.empty.clone(),
                Style::default().fg(Color::DarkGray),
            )));
        }

        if let Some(i) = selected_line {
            if let Some(l) = lines.get_mut(i) {
                *l = l.clone().patch_style(Style::default().bg(Color::DarkGray).fg(Color::White));
            }
        }

        let para = Paragraph::new(lines)
            .block(TuiBlock::default().borders(Borders::ALL).title(format!(" {} ", page.id)))
            .wrap(Wrap { trim: false });
        f.render_widget(para, area);
    }
}

/// 领域私有外部工具 → 内核的 `use`（与桌面端同一口径）。
///
/// 不做"TUI 才走 bash"的分叉：两个前端对同一份 `domain.toml` 必须得出
/// 同一个工具面，否则同一句话在两端能做成的事不一样，排查时无从下手。
fn attach_external_use(agent: &mut wpa_core::Agent, cfg: &AppConfig) {
    let Ok(pack) = wpa_engine::domain::load(&cfg.active_domain_dir()) else {
        return;
    };
    let rep = wpa_engine::install_external_use(agent, &pack.dir, &pack.external);
    for w in &rep.warnings {
        tracing::warn!("外部工具：{w}");
    }
    if !rep.targets.is_empty() {
        tracing::info!("`use` 可调用：{}", rep.targets.join("、"));
    }
}

fn tone_style(t: Tone) -> Style {
    match t {
        Tone::Ok => Style::default(),
        Tone::Warn => Style::default().fg(Color::Yellow),
        Tone::Error => Style::default().fg(Color::Red),
        Tone::Muted => Style::default().fg(Color::DarkGray),
    }
}

/// 一行文本在给定宽度下折成几行（按显示宽度算，CJK 记两列）。
///
/// 用不上 `Paragraph::line_count`：它在 ratatui 0.28 是私有 API
/// （`rendered-line-info` 不稳定特性），这里自己算反而更稳。
fn wrapped_rows(text: &str, width: usize) -> usize {
    use unicode_width::UnicodeWidthStr;
    let w = width.max(1);
    let cols = UnicodeWidthStr::width(text);
    cols.div_ceil(w).max(1)
}
