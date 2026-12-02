//! 引擎线程：UI 与内核的唯一通道。
//!
//! ## 线程模型
//!
//! - **UI 线程**只做渲染与事件转发（Slint 事件循环）；
//! - **引擎线程**独占 tokio runtime、组件宿主、会话与存储，永远不阻塞 UI；
//! - 双向：UI→引擎 走 `std::sync::mpsc`（命令），引擎→UI 走 `slint::invoke_from_event_loop`。
//!
//! 审批（HITL）是唯一例外：内核的审批回调在引擎线程里**阻塞等待** UI 裁决
//! （`ApprovalBridge` oneshot + 超时 fail-closed）。
//!
//! ## 一条链路（R19）
//!
//! 旧后端（`agent-core` 的 `ChatSession` + dll 插件树）已整体移除，
//! 现在只有 `wpa_core::Agent` + wasm 组件。`[engine].backend` 保留只为
//! 兼容既有 config.toml，读到的任何值都走同一条路。
//!
//! ## 宿主唯一性（重要约束）
//!
//! 界面侧**不能**自己再 `load_components` 一次来拿组视图：那会造出第二个
//! `ComponentHost`，每个组件被实例化两遍，两边的 kv 各有一份内存副本，
//! 谁后写谁覆盖——表现是"界面改的待办过一会儿自己变回去了"。
//! 所以组视图与组件明细都从 `minimal_agent_report` 的 [`InstallReport`] 里拿，
//! 界面动作也一律走 `agent.tools()` 里那颗**同一个**宿主。

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use slint::{ModelRc, VecModel};

use wpa_engine::config::AppConfig;
use wpa_engine::minimal::LoadedComponent;
use wpa_engine::{
    ApprovalBridge, ApprovalChoice, ConfigPage, FieldKind, PendingApproval,
    SessionPersist,
};

use crate::{
    AppWindow, CapGroupRow, CfgCard, CfgItem, ChatMsg, DayRow, DomainCardRow, DomainExtRow,
    DomainGroupChip, DomainSkillChip, FileRow, KbStoreRow, ModelRow, RegEntryRow, RegGroupRow,
    SessionRow, SkillItem, SpaceRow, TaskRow, ToolRow, TraceRow,
};

/// 取消令牌：与内核 `Agent::with_cancel_token` 同一类型。
pub type CancelToken = Arc<AtomicBool>;

// ---------------------------------------------------------------------------
// 命令
// ---------------------------------------------------------------------------

/// UI → 引擎 命令。
///
/// 变体名与 `.slint` 里的回调一一对应：**界面上每一个可点元素都必须落到这里
/// 的某个分支**，否则就是死按钮。新加界面动作时先加变体、再在 `handle` 里写
/// 真实实现，不允许留空分支。
pub enum Cmd {
    Send(String),
    NewSession,
    SwitchSpace(String),
    CreateSpace { name: String, note: String },
    RemoveSpace(String),
    UseModel(String),
    TestModel(String),
    LoadMemory(String),
    AppendDaily(String),
    ToolTest(String),
    ReloadTree,
    ScanPlugins,
    OpenPluginsDir,
    OpenConfig,
    SetTheme(bool),
    SetFont(u32),
    SetScope(Vec<String>),
    SetField { key: String, value: String },
    DraftField { key: String, value: String },
    SaveConfig,
    SpacePick(String),
    OpenSpaceDir(String),
    InitSpaceDir(String),
    SpaceToggleGroup(String),
    ApprovalGrantSession(String),
    ApprovalGrantSpace(String),
    PickTool(String),
    RegOp { id: String, op: String },
    DomainPick(usize),
    DomainToggleGroup(String),
    DomainToggleSkill(String),
    OpenSkillsDir,
    DomainSaveGroups,
    DomainExtAdd { kind: String, path: String, usage: String },
    DomainExtRemove(usize),
    EditModel(String),
    NewModel,
    SaveModel {
        name: String,
        driver: String,
        base_url: String,
        model: String,
        api_key: String,
        ctx: String,
        tools_ok: bool,
        vision: bool,
        enabled: bool,
    },
    DeleteModel(String),
    SwitchDomain(String),
    CopyMessage(String),
    TaskAdd(String),
    TaskMove { id: String, col: i32 },
    TaskDelete(String),
    SkillImport { path: String },
    SkillRemove { name: String },
    SkillPick(String),
    SkillOp { name: String, op: String },
    OpenGenSpec,
    SpaceSave {
        name: String,
        cwd: String,
        whitelist: String,
        permission: String,
        sandbox: String,
        high_risk: String,
    },
    SessionList(String),
    SessionView(String),
    SessionOpen(String),
    SessionDelete(String),
    SessionExport(String),
    SessionRecall(String),
    DomainCreate { id: String, name: String },
    DomainRemove(String),
    DomainSummarySave { id: String, summary: String },
    DomainAiGenerate { id: String, summary: String },
    DomainSaveAll { id: String, persona: String, workflow: String, constraints: String },
    DomainKbAddRow,
    DomainKbRemoveRow(usize),
    DomainKbSave(String),
    SetFieldPath { key: String, path: String },
    ResetGroupBreakers(String),
    // ---- 通用页面渲染器 ----
    /// 切到某一页（页 id 来自 `wpa_ui_model::ids` 或组件声明）。空串 = 无渲染页。
    ShowPage(String),
    /// 点了渲染出来的按钮：动作名 + 行实体 key（页级动作为空）。
    PageAction { action: String, key: String },
    /// 表单字段被改（只记草稿，不落盘）。
    PageField { key: String, value: String },
    /// 表单提交：动作名（字段值从草稿里取，见 `Engine::page_drafts`）。
    PageSubmit(String),
    Refresh,
    Shutdown,
}

/// 审批槽：当前挂起卡片的 `(id, 桥)`。
///
/// 桥按 **id** 回执，并区分 Once / Session / Deny 三档；塞进一个 bool
/// 会丢掉"本会话都放行"这一档。
pub type MinApproval = Arc<Mutex<Option<(u64, Arc<ApprovalBridge>)>>>;

/// 供 UI 线程持有的句柄。
pub struct UiHandle {
    pub tx: Sender<Cmd>,
    /// 新内核审批槽
    pub min_approval: MinApproval,
    /// 取消令牌：UI 直接置位即可中断正在跑的 turn，不经过命令队列。
    pub cancel: CancelToken,
    /// 引擎线程句柄：窗口关闭后 join，确保配置与索引落盘再退出。
    join: Option<std::thread::JoinHandle<()>>,
}

impl UiHandle {
    pub fn send(&self, cmd: Cmd) {
        let _ = self.tx.send(cmd);
    }

    /// 关闭流程：发 Shutdown 并等待引擎线程收尾。
    ///
    /// 不能只发消息就返回 —— `run()` 返回后进程立即退出，会把还在写配置的
    /// 引擎线程一起杀掉（配置文件被截断）。
    pub fn join(mut self) {
        let _ = self.tx.send(Cmd::Shutdown);
        if let Some(h) = self.join.take() {
            let _ = h.join();
        }
    }

    /// 可移动的裁决器：给 UI 事件回调捕获用（`UiHandle` 本身不可 clone）。
    ///
    /// 参数是 `.slint` 的 `approve(choice)` 原值：`0` 拒绝、`2` 本会话都允许、
    /// 其余（1/3）只放行这一次。三档必须都送到桥上——只传 bool 会让
    /// "本会话都允许"退化成"只放行一次"，用户点完发现下一句又被拦。
    pub fn approver(&self) -> impl Fn(i32) + 'static {
        let min = self.min_approval.clone();
        move |choice: i32| {
            let Some((id, bridge)) = min.lock().ok().and_then(|mut s| s.take()) else {
                return;
            };
            let pick = match choice {
                0 => ApprovalChoice::Deny,
                2 => ApprovalChoice::Session,
                _ => ApprovalChoice::Once,
            };
            bridge.resolve(id, pick);
        }
    }
}

/// 启动引擎线程，返回命令句柄。
pub fn spawn(cfg_path: PathBuf, window: slint::Weak<AppWindow>) -> UiHandle {
    let (tx, rx) = mpsc::channel();
    let min_approval: MinApproval = Arc::new(Mutex::new(None));
    let cancel: CancelToken = Arc::new(AtomicBool::new(false));

    let min_thread = min_approval.clone();
    let cancel_engine = cancel.clone();
    let join = std::thread::Builder::new()
        .name("wpa-engine".into())
        .spawn(move || {
            if let Err(e) = run(cfg_path, window, rx, min_thread, cancel_engine) {
                tracing::error!("引擎线程退出：{e}");
            }
        })
        .expect("启动引擎线程失败");
    UiHandle {
        tx,
        min_approval,
        cancel,
        join: Some(join),
    }
}

// ---------------------------------------------------------------------------
// UI 更新辅助
// ---------------------------------------------------------------------------

pub(crate) fn ui_set(window: &slint::Weak<AppWindow>, f: impl FnOnce(&AppWindow) + Send + 'static) {
    let w = window.clone();
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(app) = w.upgrade() {
            f(&app);
        }
    });
}

pub(crate) fn toast(window: &slint::Weak<AppWindow>, text: impl Into<String>) {
    let text: String = text.into();
    ui_set(window, move |app| {
        app.set_toast_text(text.into());
        app.set_toast_open(true);
    });
}

pub(crate) fn set_busy(window: &slint::Weak<AppWindow>, busy: bool) {
    ui_set(window, move |app| app.set_busy(busy));
}

/// 在系统文件管理器里打开一个目录（工作区根 / 组件目录共用）。
fn open_in_explorer(dir: &Path, window: &slint::Weak<AppWindow>) {
    if !dir.exists() {
        let _ = std::fs::create_dir_all(dir);
    }
    #[cfg(windows)]
    let spawned = std::process::Command::new("explorer").arg(dir).spawn();
    #[cfg(not(windows))]
    let spawned = std::process::Command::new("xdg-open").arg(dir).spawn();
    if let Err(e) = spawned {
        toast(window, format!("打开目录失败：{e}"));
    }
}

pub(crate) fn push_trace(
    window: &slint::Weak<AppWindow>,
    buf: &Arc<Mutex<Vec<TraceRow>>>,
    icon: &str,
    title: impl Into<String>,
    full: impl Into<String>,
    status: &str,
) {
    let data = {
        let mut v = match buf.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        v.push(TraceRow {
            icon: icon.into(),
            title: title.into().into(),
            full: full.into().into(),
            status: status.into(),
        });
        if v.len() > 240 {
            v.remove(0);
        }
        v.clone()
    };
    ui_set(window, move |app| {
        app.set_traces(ModelRc::new(VecModel::from(data)));
    });
}

/// 把最终答复落到流式气泡上：有流式下标就替换，没有就追加一条。
pub(crate) fn finish_stream_msg(
    window: &slint::Weak<AppWindow>,
    ui: &UiData,
    role: &str,
    text: String,
) {
    let idx = ui.stream_idx.lock().map(|mut g| g.take()).unwrap_or(None);
    let Some(i) = idx else {
        push_msg(window, &ui.messages, role, text);
        return;
    };
    let data = {
        let mut v = match ui.messages.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        if i < v.len() {
            v[i].role = role.into();
            v[i].text = text.into();
        } else {
            v.push(ChatMsg {
                role: role.into(),
                text: text.into(),
            });
        }
        v.clone()
    };
    ui_set(window, move |app| {
        app.set_messages(ModelRc::new(VecModel::from(data)));
    });
}

pub(crate) fn push_msg(
    window: &slint::Weak<AppWindow>,
    buf: &Arc<Mutex<Vec<ChatMsg>>>,
    role: &str,
    text: impl Into<String>,
) {
    let data = {
        let mut v = match buf.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        v.push(ChatMsg {
            role: role.into(),
            text: text.into().into(),
        });
        v.clone()
    };
    ui_set(window, move |app| {
        app.set_messages(ModelRc::new(VecModel::from(data)));
    });
}

pub(crate) struct UiData {
    pub(crate) messages: Arc<Mutex<Vec<ChatMsg>>>,
    pub(crate) traces: Arc<Mutex<Vec<TraceRow>>>,
    /// 流式生成中的消息下标（None = 当前没有正在追加的回复）。
    ///
    /// 内核目前是整段返回（非流式），这里留的是"最终答复该替换哪一条"的位置：
    /// 有下标就替换气泡，没有就追加。接上流式时只需要往这个位置持续写入。
    pub(crate) stream_idx: Arc<Mutex<Option<usize>>>,
}

impl UiData {
    pub(crate) fn new() -> Self {
        Self {
            messages: Arc::new(Mutex::new(Vec::new())),
            traces: Arc::new(Mutex::new(Vec::new())),
            stream_idx: Arc::new(Mutex::new(None)),
        }
    }
}

// ---------------------------------------------------------------------------
// 引擎
// ---------------------------------------------------------------------------

struct Engine {
    rt: tokio::runtime::Runtime,
    cfg: AppConfig,
    cfg_path: PathBuf,
    window: slint::Weak<AppWindow>,
    agent: Option<wpa_core::Agent>,
    /// 已装载组件明细（工具 → 组件反查、能力页条目、扫描摘要）。
    loaded: Vec<LoadedComponent>,
    /// 组件声明的界面页（装配期快照）。回合结束后由 `host.all_views()` 刷新。
    views: Vec<wasm_host::ComponentView>,
    /// 组件宿主：页面是"活"的（组件内部状态会变），不能只在装配时取一次。
    host: Option<Arc<wasm_host::ComponentHost>>,
    /// 当前由渲染器接管的页 id（空 = 不接管，手写页继续画）。
    page_id: String,
    /// 渲染器表单草稿：字段 key → 用户当前输入。
    ///
    /// **只进内存**：改字段不等于落盘，提交时才把草稿交给动作处理器。
    /// 之前每个手写页各自持有一份编辑态，六页六份，切页就丢；现在只有这一份。
    page_drafts: std::collections::HashMap<String, String>,
    ws: Option<workspace_core::WorkspaceRegistry>,
    persist: Option<SessionPersist>,
    bridge: Arc<ApprovalBridge>,
    /// 领域页的组绑定编辑态：勾选只改这里，保存才落盘。
    domain_edit: Option<(String, Vec<String>)>,
    /// 空间页的工具组勾选编辑态
    space_group_edit: Vec<String>,
    ui: UiData,
    cur_session: String,
    tokens_in: u64,
    tokens_out: u64,
    cancel: CancelToken,
}

fn run(
    cfg_path: PathBuf,
    window: slint::Weak<AppWindow>,
    rx: Receiver<Cmd>,
    min_approval: MinApproval,
    cancel: CancelToken,
) -> anyhow::Result<()> {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?;
    let cfg = match AppConfig::load(&cfg_path) {
        Ok(c) => c,
        Err(e) => {
            toast(&window, e);
            return Ok(());
        }
    };

    // 首屏主题（配置里的外观域）
    {
        let dark = cfg.app.theme == "dark";
        let font = cfg.app.font_size as i32;
        ui_set(&window, move |app| {
            app.set_is_dark(dark);
            app.set_font_size(font);
        });
    }

    let (bridge, mut req_rx) = ApprovalBridge::new(Duration::from_secs(
        cfg.run.approval_timeout_secs.unwrap_or(300),
    ));

    let mut engine = Engine {
        domain_edit: None,
        space_group_edit: Vec::new(),
        tokens_in: 0,
        tokens_out: 0,
        rt,
        cfg,
        cfg_path,
        window: window.clone(),
        agent: None,
        loaded: Vec::new(),
        views: Vec::new(),
        host: None,
        page_id: String::new(),
        page_drafts: std::collections::HashMap::new(),
        ws: None,
        persist: None,
        bridge: bridge.clone(),
        ui: UiData::new(),
        cur_session: "default".to_string(),
        cancel,
    };

    // 审批请求泵：内核工具阻塞等 UI 裁决，超时由桥 fail-closed。
    //
    // 必须独立线程：引擎线程此刻正卡在 `block_on(turn)` 里，若在这里等
    // 点击，卡片永远弹不出来——自锁。
    {
        let w = window.clone();
        let slot = min_approval.clone();
        std::thread::Builder::new()
            .name("wpa-approval".into())
            .spawn(move || {
                while let Some(p) = req_rx.blocking_recv() {
                    let PendingApproval {
                        id,
                        tool,
                        args,
                        risk,
                        reason,
                    } = p;
                    if let Ok(mut s) = slot.lock() {
                        *s = Some((id, bridge.clone()));
                    }
                    let (t, a, r) = (tool.clone(), args.clone(), risk.clone());
                    let tip = match &reason {
                        Some(x) if !x.trim().is_empty() => format!("{t}（{x}）"),
                        _ => t,
                    };
                    ui_set(&w, move |app| {
                        app.set_approval_tool(tip.into());
                        app.set_approval_args(a.into());
                        app.set_approval_risk(r.into());
                        app.set_approval_open(true);
                    });
                }
            })
            .ok();
    }

    engine.boot();

    // 命令循环
    while let Ok(cmd) = rx.recv() {
        if matches!(cmd, Cmd::Shutdown) {
            break;
        }
        engine.handle(cmd);
    }

    // 收尾：把最后一轮落盘，再显式卸下宿主（wasm 实例的 Drop 要跑完，
    // 否则进程退出时组件里的 kv 缓冲来不及 flush）。
    let agent = engine.agent.take();
    if let (Some(p), Some(a)) = (engine.persist.as_mut(), agent.as_ref()) {
        if let Err(e) = p.save(a) {
            tracing::warn!("退出时会话落盘失败：{e}");
        }
    }
    drop(agent);
    Ok(())
}

impl Engine {
    /// 首次装配：空间 + Agent（含组件）+ 落盘 + 界面数据。
    fn boot(&mut self) {
        match workspace_core::WorkspaceRegistry::open(self.cfg.workspaces_root()) {
            Ok(r) => self.ws = Some(r),
            Err(e) => {
                toast(&self.window, format!("空间注册表打开失败：{e}"));
                self.ws = None;
            }
        }
        self.ensure_agent();
        self.apply_snapshot();
        self.refresh_stats_ui(0);
    }

    /// 当前工作区根：活跃空间配了 cwd 用它，否则用空间目录；
    /// 完全没空间时回落到 `<data>/workspace`。
    ///
    /// 回落必须给一个**真实目录**而不是 `None`：`None` 会让 read/write/bash
    /// 全部 fail-closed，用户第一次打开程序就看到"什么都不能干"，
    /// 而配置里没有任何一项提示这件事。
    fn workspace_root(&self) -> Option<PathBuf> {
        if let Some(ws) = &self.ws {
            let name = ws.active_name().unwrap_or_default();
            if !name.trim().is_empty() {
                return Some(ws.workspace_root_of(&name));
            }
        }
        let p = self.cfg.data_root().join("workspace");
        let _ = std::fs::create_dir_all(&p);
        Some(p)
    }

    /// 装配 Agent。已经装过就直接返回。
    fn ensure_agent(&mut self) {
        if self.agent.is_some() {
            return;
        }
        let root = self.workspace_root();
        let opts = wpa_engine::MinimalOpts {
            workspace_root: root.clone(),
            read_only: false,
            auto_approve: self.cfg.run.auto_approve,
            approval: Some(self.bridge.clone() as Arc<dyn wpa_core::Approval>),
            cancel_token: Some(self.cancel.clone()),
            ..Default::default()
        };
        match wpa_engine::minimal::minimal_agent_report(&self.cfg, opts) {
            Ok((mut agent, report)) => {
                for w in &report.warnings {
                    // 装配提示不弹浮层（一次可能十几条，会把界面糊住），
                    // 进日志 + 轨迹栏，需要时能翻到。
                    tracing::warn!("装配提示：{w}");
                    push_trace(&self.window, &self.ui.traces, "gear", "装配", w.clone(), "ok");
                }
                self.loaded = report.loaded;
                // 页面声明与宿主句柄一起留下：组件页的内容在回合后会变，
                // 只留装配期快照会让"点了按钮看不到变化"。
                self.views = report.views;
                self.host = report.host;

                // 领域注入：persona + 工作范式 + 红线 与 AGENTS.md 并列
                let sections = domain_sections(&self.cfg, root.as_deref());
                agent.set_prompt_sections(sections);

                // 会话恢复
                let meta = wpa_engine::SessionMeta {
                    workspace: self
                        .ws
                        .as_ref()
                        .map(|w| w.active_name().unwrap_or_default())
                        .unwrap_or_default(),
                    profile: self.cfg.llm.active.clone().unwrap_or_default(),
                    cwd: root
                        .as_ref()
                        .map(|p| p.display().to_string())
                        .unwrap_or_default(),
                };
                match SessionPersist::open(&self.cfg.data_root(), &self.cur_session, meta) {
                    Ok(p) => {
                        match p.restore(&mut agent) {
                            Ok(_) => {}
                            Err(e) => toast(&self.window, format!("会话恢复失败：{e}")),
                        }
                        self.persist = Some(p);
                    }
                    Err(e) => {
                        tracing::warn!("会话不会保存：{e}");
                        toast(&self.window, format!("会话不会保存：{e}"));
                        self.persist = None;
                    }
                }
                self.agent = Some(agent);
                self.restore_messages();
            }
            Err(e) => {
                toast(&self.window, format!("装配失败：{e}"));
                self.agent = None;
                self.loaded.clear();
            }
        }
    }

    /// 从落盘的会话恢复气泡（关掉重开还能看到历史）。
    fn restore_messages(&self) {
        let Some(agent) = &self.agent else { return };
        let msgs: Vec<ChatMsg> = agent
            .history()
            .iter()
            .filter_map(|m| match m.role {
                base_llm::ChatRole::User => Some(ChatMsg {
                    role: "user".into(),
                    text: m.content.clone().into(),
                }),
                base_llm::ChatRole::Assistant if !m.content.trim().is_empty() => Some(ChatMsg {
                    role: "assistant".into(),
                    text: m.content.clone().into(),
                }),
                _ => None,
            })
            .collect();
        {
            let mut v = self.ui.messages.lock().unwrap_or_else(|p| p.into_inner());
            *v = msgs.clone();
        }
        ui_set(&self.window, move |app| {
            app.set_messages(ModelRc::new(VecModel::from(msgs)));
        });
    }

    // -----------------------------------------------------------------------
    // 界面数据
    // -----------------------------------------------------------------------

    fn snapshot(&mut self) -> wpa_engine::Snapshot {
        let mut snap = wpa_engine::Snapshot {
            version: env!("CARGO_PKG_VERSION").to_string(),
            model: active_model_name(&self.cfg),
            space: self
                .ws
                .as_ref()
                .map(|w| w.active_name().unwrap_or_default())
                .unwrap_or_default(),
            data_root: self.cfg.data_root().display().to_string(),
            domain: self.cfg.domain.active.clone(),
            scope_rules: self.cfg.scope.authorized.clone(),
            ..Default::default()
        };

        // 工具面：直接问注册表。组件工具与内置工具在同一个表里，
        // 组归属靠 `loaded` 反查（组件清单里只有 id，没有"这个工具属于哪组"）。
        if let Some(agent) = &self.agent {
            snap.tools = agent
                .tools()
                .briefs()
                .into_iter()
                .map(|(name, brief, risk)| {
                    let group = self
                        .loaded
                        .iter()
                        .find(|c| c.tools.iter().any(|t| t == &name))
                        .map(|c| c.id.clone())
                        .unwrap_or_else(|| "core".to_string());
                    wpa_engine::ToolRow {
                        description: brief,
                        risk: risk.to_lowercase(),
                        name,
                        group,
                    }
                })
                .collect();
            snap.tools.sort_by(|a, b| a.name.cmp(&b.name));
            snap.tool_count = snap.tools.len();
        }

        // 组件 → 能力页（组概念已删除：一个 .wasm 就是一个能力单元）
        snap.cap_groups = self
            .loaded
            .iter()
            .map(|c| wpa_engine::CapGroupRow {
                id: c.id.clone(),
                label: c.name.clone(),
                source: format!("wasm 组件 v{}", c.version),
                tools: c.tools.len(),
                declared: true,
            })
            .collect();

        // 会话列表：优先复用已打开的句柄（少开一次库）
        snap.sessions = match &self.persist {
            Some(p) => p.list().iter().map(session_row_of).collect(),
            None => wpa_engine::session_persist::list_sessions(&self.cfg.data_root())
                .map(|v| v.iter().map(session_row_of).collect())
                .unwrap_or_default(),
        };

        // 空间
        if let Some(ws) = &self.ws {
            let active = ws.active_name().unwrap_or_default();
            let global_sandbox = self.cfg.sandbox.restricted_token;
            for w in ws.list() {
                let root = ws.workspace_root_of(&w.name);
                let (files, total) = wpa_engine::list_workspace_files(&root, 100);
                snap.spaces.push(wpa_engine::SpaceRow {
                    active: w.name == active,
                    name: w.name.clone(),
                    cwd: w.cwd.clone(),
                    root: root.display().to_string(),
                    files,
                    file_total: total,
                    trees: w.trees.clone(),
                    whitelist: w.plugins.clone(),
                    permission: w.permission_label().to_string(),
                    sandbox: w.sandbox_label(global_sandbox).to_string(),
                    high_risk: w.high_risk_label().to_string(),
                    plugins: w.plugins.len(),
                    skills: w.skills.len(),
                    note: w.note.clone(),
                });
            }
        }

        // 领域
        let rows = wpa_engine::domain::list(&self.cfg.domains_root(), &self.cfg.domain.active);
        snap.domains = rows
            .into_iter()
            .map(|r| wpa_engine::DomainCardRow {
                active: r.active,
                id: r.id,
                name: r.name,
                kind: r.kind,
                summary: r.summary,
                components: r.component_ids,
                skills: r.skills,
                knowledge_entries: r.knowledge_entries,
                persona: r.persona,
                workflow_text: r.workflow_text,
                constraints_text: r.constraints_text,
                has_workflow: r.has_workflow,
                kb: r.kb,
                external: r.external,
                error: r.error.unwrap_or_default(),
                tools: 0,
            })
            .collect();

        // 模型档案
        let active_profile = self.cfg.llm.active.clone().unwrap_or_default();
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
                active: p.name == active_profile,
                enabled: p.enabled,
                fallback: self.cfg.llm.fallback.iter().any(|f| f == &p.name),
            })
            .collect();

        // 任务板：读 todo 组件的 kv（落盘文件，不必实例化组件）
        let kv = read_kv(&self.cfg, "core.todo");
        if let Some(raw) = kv.get("todos") {
            snap.todos = parse_todos(raw);
        }

        // 记忆：`<data>/memory/` 下的 markdown
        snap.memories = read_memories(&self.cfg.data_root());

        // 技能：`<data>/skills/` 下的目录式技能包
        snap.skills = scan_skills(&self.cfg.data_root());

        // 组件页是"活"的：每次重取声明（组件内部状态在回合中会变）。
        // 取失败（组件崩了）时保留上一次的 views：让页面继续显示最后已知状态，
        // 比整页消失更容易看出"是这个组件坏了"。
        if let Some(h) = &self.host {
            let fresh = h.all_views();
            if !fresh.is_empty() {
                self.views = fresh;
            }
        }
        snap.attach_pages(&self.cfg, &self.views);

        snap
    }

    /// 把快照灌进界面。一次全量替换：Slint 的 model 增量更新要逐条 diff，
    /// 十来个列表逐个 diff 的代码量远大于"重算一遍再整体下发"。
    fn apply_snapshot(&mut self) {
        let snap = self.snapshot();
        let cfg = self.cfg.clone();
        // 组件 chip：空间页与领域页各一份（组概念已删除，chip 直接对应组件）
        let all_groups: Vec<(String, String, bool)> = self
            .loaded
            .iter()
            .map(|c| (c.id.clone(), c.name.clone(), true))
            .collect();

        let domain_sel: Option<(String, Vec<String>)> = match &self.domain_edit {
            Some((id, groups)) => Some((id.clone(), groups.clone())),
            None => snap
                .domains
                .iter()
                .find(|d| d.active)
                .map(|d| (d.id.clone(), d.components.clone())),
        };
        let space_edit = self.space_group_edit.clone();
        let domain_skills = domain_sel
            .as_ref()
            .and_then(|(id, _)| snap.domains.iter().find(|d| &d.id == id))
            .map(|d| d.skills.clone())
            .unwrap_or_default();
        let dirty = self.domain_edit.is_some();
        let page_id = self.page_id.clone();
        let w = self.window.clone();

        ui_set(&w, move |app| {
            // 状态条
            app.set_status_line(snap.status_line().into());
            app.set_model_name(snap.model.clone().into());
            app.set_space_name(if snap.space.is_empty() {
                "全局".into()
            } else {
                snap.space.clone().into()
            });
            app.set_domain_name(if snap.domain.is_empty() {
                "无领域".into()
            } else {
                snap.domain.clone().into()
            });
            app.set_version(snap.version.clone().into());
            app.set_data_root(snap.data_root.clone().into());
            app.set_tool_count(snap.tool_count as i32);
            app.set_plugins_root(cfg.components_root().display().to_string().into());
            app.set_skills_root(cfg.data_root().join("skills").display().to_string().into());
            app.set_scope_text(snap.scope_rules.join("\n").into());

            // 工具面
            let tools: Vec<ToolRow> = snap
                .tools
                .iter()
                .map(|t| ToolRow {
                    name: t.name.clone().into(),
                    group: t.group.clone().into(),
                    risk: t.risk.clone().into(),
                    desc: t.description.clone().into(),
                })
                .collect();
            app.set_tools(ModelRc::new(VecModel::from(tools)));

            // 能力页：基座组（= 组件组）
            let caps: Vec<CapGroupRow> = snap
                .cap_groups
                .iter()
                .map(|g| CapGroupRow {
                    id: g.id.clone().into(),
                    label: g.label.clone().into(),
                    source: g.source.clone().into(),
                    tools: g.tools as i32,
                    declared: g.declared,
                })
                .collect();
            app.set_cap_groups(ModelRc::new(VecModel::from(caps)));

            // 能力页：注册表视图（组件即条目，组即组）
            let reg_groups: Vec<RegGroupRow> = snap
                .cap_groups
                .iter()
                .map(|g| RegGroupRow {
                    id: g.id.clone().into(),
                    label: g.label.clone().into(),
                    source: "wasm 组件".into(),
                    description: "同一组的组件共同提供这一类能力".into(),
                    enabled: g.declared,
                    total: g.tools as i32,
                    active: if g.declared { g.tools as i32 } else { 0 },
                    broken: 0,
                    discovered: 0,
                })
                .collect();
            let reg_entries: Vec<RegEntryRow> = snap
                .tools
                .iter()
                .map(|t| RegEntryRow {
                    id: t.name.clone().into(),
                    group: t.group.clone().into(),
                    name: t.name.clone().into(),
                    source: "wasm 组件".into(),
                    risk: t.risk.clone().into(),
                    status: "ok".into(),
                    enabled: true,
                    installed: true,
                    installable: false,
                    group_enabled: snap
                        .cap_groups
                        .iter()
                        .find(|g| g.id == t.group)
                        .map(|g| g.declared)
                        .unwrap_or(true),
                    note: t.description.clone().into(),
                })
                .collect();
            app.set_reg_summary(
                format!(
                    "{} 个组件 · {} 个组 · {} 个工具",
                    snap.tools.len(),
                    snap.cap_groups.len(),
                    snap.tool_count
                )
                .into(),
            );
            app.set_reg_groups(ModelRc::new(VecModel::from(reg_groups)));
            app.set_reg_entries(ModelRc::new(VecModel::from(reg_entries)));

            // 组 chip（空间页 / 领域页）
            let mk_chips = |picked: &[String]| -> ModelRc<DomainGroupChip> {
                let rows: Vec<DomainGroupChip> = all_groups
                    .iter()
                    .map(|(id, label, enabled)| DomainGroupChip {
                        id: id.clone().into(),
                        label: label.clone().into(),
                        declared: picked.iter().any(|p| p == id),
                        enabled: *enabled,
                    })
                    .collect();
                ModelRc::new(VecModel::from(rows))
            };
            app.set_space_group_chips(mk_chips(&space_edit));
            app.set_domain_chips(ModelRc::new(VecModel::from(
                all_groups
                    .iter()
                    .map(|(id, label, enabled)| DomainGroupChip {
                        id: id.clone().into(),
                        label: label.clone().into(),
                        declared: domain_sel
                            .as_ref()
                            .map(|(_, gs)| gs.iter().any(|x| x == id))
                            .unwrap_or(false),
                        enabled: *enabled,
                    })
                    .collect::<Vec<_>>(),
            )));
            app.set_domain_dirty(dirty);

            // 任务板
            let tasks: Vec<TaskRow> = snap
                .todos
                .iter()
                .map(|t| TaskRow {
                    id: t.id.to_string().into(),
                    title: t.text.clone().into(),
                    status: if t.done { "已完成".into() } else { "待办".into() },
                    col: if t.done { 3 } else { 1 },
                })
                .collect();
            app.set_c0(tasks.iter().filter(|t| t.col == 0).count() as i32);            app.set_c1(tasks.iter().filter(|t| t.col == 1).count() as i32);
            app.set_c2(tasks.iter().filter(|t| t.col == 2).count() as i32);
            app.set_c3(tasks.iter().filter(|t| t.col == 3).count() as i32);
            app.set_col0(ModelRc::new(VecModel::from(
                tasks.iter().filter(|t| t.col == 0).cloned().collect::<Vec<_>>(),
            )));
            app.set_col1(ModelRc::new(VecModel::from(
                tasks.iter().filter(|t| t.col == 1).cloned().collect::<Vec<_>>(),
            )));
            app.set_col2(ModelRc::new(VecModel::from(
                tasks.iter().filter(|t| t.col == 2).cloned().collect::<Vec<_>>(),
            )));
            app.set_col3(ModelRc::new(VecModel::from(
                tasks.iter().filter(|t| t.col == 3).cloned().collect::<Vec<_>>(),
            )));
            app.set_tasks(ModelRc::new(VecModel::from(tasks)));

            // 记忆页
            let days: Vec<DayRow> = snap
                .memories
                .iter()
                .filter(|m| m.kind == "daily")
                .map(|m| DayRow {
                    date: m.date.clone().into(),
                    chars: m.text.chars().count() as i32,
                })
                .collect();
            app.set_memory_days(ModelRc::new(VecModel::from(days)));
            let curated = snap
                .memories
                .iter()
                .filter(|m| m.kind == "curated")
                .map(|m| format!("- {}", m.text))
                .collect::<Vec<_>>()
                .join("\n");
            app.set_curated_text(curated.into());

            // 会话列表
            let rows: Vec<SessionRow> = snap
                .sessions
                .iter()
                .map(|s| SessionRow {
                    id: s.id.clone().into(),
                    preview: s.title.clone().into(),
                    turns: s.turns as i32,
                    updated: format_time(s.updated_ms).into(),
                    space: if s.workspace.is_empty() {
                        "全局".into()
                    } else {
                        s.workspace.clone().into()
                    },
                })
                .collect();
            app.set_sessions(ModelRc::new(VecModel::from(rows)));

            // 空间
            let spaces: Vec<SpaceRow> = snap
                .spaces
                .iter()
                .map(|s| SpaceRow {
                    name: s.name.clone().into(),
                    active: s.active,
                    plugins: s.plugins as i32,
                    note: s.note.clone().into(),
                    cwd: s.cwd.clone().into(),
                    root: s.root.clone().into(),
                    files: ModelRc::new(VecModel::from(
                        s.files
                            .iter()
                            .map(|f| FileRow {
                                name: f.name.clone().into(),
                                is_dir: f.is_dir,
                                size: f.size.clone().into(),
                            })
                            .collect::<Vec<_>>(),
                    )),
                    file_total: s.file_total as i32,
                    whitelist: s.whitelist.join("\n").into(),
                    permission: s.permission.clone().into(),
                    sandbox: s.sandbox.clone().into(),
                    high_risk: s.high_risk.clone().into(),
                })
                .collect();
            app.set_spaces(ModelRc::new(VecModel::from(spaces)));
            app.set_space_options(ModelRc::new(VecModel::from(
                snap.spaces
                    .iter()
                    .map(|s| s.name.clone().into())
                    .collect::<Vec<_>>(),
            )));

            // 领域
            let domains: Vec<DomainCardRow> = snap
                .domains
                .iter()
                .map(|d| DomainCardRow {
                    id: d.id.clone().into(),
                    name: d.name.clone().into(),
                    kind: d.kind.clone().into(),
                    summary: d.summary.clone().into(),
                    persona: d.persona.clone().into(),
                    workflow_text: d.workflow_text.clone().into(),
                    constraints_text: d.constraints_text.clone().into(),
                    components: ModelRc::new(VecModel::from(
                        d.components.iter().map(|g| g.clone().into()).collect::<Vec<_>>(),
                    )),
                    tools: self_tool_count(&snap, &d.components) as i32,
                    knowledge_entries: d.knowledge_entries as i32,
                    kb: ModelRc::new(VecModel::from(
                        d.kb.iter()
                            .map(|k| KbStoreRow {
                                kind: k.kind.clone().into(),
                                label: k.label.clone().into(),
                                location: k.location.clone().into(),
                                purpose: k.purpose.clone().into(),
                                format: k.format.clone().into(),
                                entries: k.entries as i32,
                                error: k.error.clone().into(),
                            })
                            .collect::<Vec<_>>(),
                    )),
                    external: ModelRc::new(VecModel::from(
                        d.external
                            .iter()
                            .map(|x| DomainExtRow {
                                index: x.index as i32,
                                kind: x.kind.clone().into(),
                                name: x.name.clone().into(),
                                path: x.path.clone().into(),
                                usage: x.usage.clone().into(),
                                exists: x.exists,
                                tools: ModelRc::new(VecModel::from(
                                    x.tools.iter().map(|t| t.clone().into()).collect::<Vec<_>>(),
                                )),
                                error: x.error.clone().into(),
                            })
                            .collect::<Vec<_>>(),
                    )),
                    has_workflow: d.has_workflow,
                    active: d.active,
                    error: d.error.clone().into(),
                })
                .collect();
            app.set_domains(ModelRc::new(VecModel::from(domains)));
            app.set_domain_options(ModelRc::new(VecModel::from(
                snap.domains
                    .iter()
                    .filter(|d| d.error.is_empty())
                    .map(|d| d.name.clone().into())
                    .collect::<Vec<_>>(),
            )));

            // 技能
            let skills: Vec<SkillItem> = snap
                .skills
                .iter()
                .map(|s| SkillItem {
                    id: s.id.clone().into(),
                    name: s.name.clone().into(),
                    trigger: s.trigger.clone().into(),
                    version: s.version.clone().into(),
                    chars: s.chars as i32,
                    state: skill_state(s).into(),
                    installed: s.installed,
                    enabled: s.enabled,
                    broken: s.broken,
                    dir: s.dir.clone().into(),
                })
                .collect();
            app.set_skill_names(ModelRc::new(VecModel::from(
                snap.skills
                    .iter()
                    .map(|s| s.name.clone().into())
                    .collect::<Vec<_>>(),
            )));
            app.set_skills(ModelRc::new(VecModel::from(skills)));
            app.set_domain_skill_chips(ModelRc::new(VecModel::from(
                snap.skills
                    .iter()
                    .map(|s| DomainSkillChip {
                        name: s.name.clone().into(),
                        state: skill_state(s).into(),
                        picked: domain_skills.iter().any(|d| d == &s.name),
                    })
                    .collect::<Vec<_>>(),
            )));

            // 模型
            let models: Vec<ModelRow> = snap
                .models
                .iter()
                .map(|m| ModelRow {
                    name: m.name.clone().into(),
                    model: m.model.clone().into(),
                    ctx: m.context_window as i32,
                    tools_ok: m.tools_ok,
                    active: m.active,
                })
                .collect();
            app.set_models(ModelRc::new(VecModel::from(models)));
            app.set_model_options(ModelRc::new(VecModel::from(
                snap.models
                    .iter()
                    .map(|m| m.name.clone().into())
                    .collect::<Vec<_>>(),
            )));

            // 配置卡片（按二级页分组后各自下发，界面不做过滤）
            let mk = |page: ConfigPage| -> ModelRc<CfgCard> {
                let cards = wpa_engine::cards()
                    .into_iter()
                    .filter(|c| c.page == page)
                    .map(|c| CfgCard {
                        id: c.id.into(),
                        title: c.title.into(),
                        desc: c.desc.into(),
                        page: c.page.id().into(),
                        items: ModelRc::new(VecModel::from(
                            c.fields
                                .iter()
                                .map(|f| CfgItem {
                                    key: f.key.into(),
                                    label: f.label.into(),
                                    help: f.help.into(),
                                    kind: field_kind_str(&f.kind).into(),
                                    value: cfg.get_field(f.key).unwrap_or_default().into(),
                                    options: ModelRc::new(VecModel::from(
                                        field_options(&f.kind, &cfg)
                                            .into_iter()
                                            .map(|o| o.into())
                                            .collect::<Vec<_>>(),
                                    )),
                                    restart: !f.section.is_hot(),
                                    path_is_dir: matches!(&f.kind, FieldKind::Path { dir: true }),
                                })
                                .collect::<Vec<_>>(),
                        )),
                    })
                    .collect::<Vec<_>>();
                ModelRc::new(VecModel::from(cards))
            };
            app.set_cfg_cards_model(mk(ConfigPage::Model));
            app.set_cfg_cards_capability(mk(ConfigPage::Capability));
            app.set_cfg_cards_security(mk(ConfigPage::Security));
            app.set_cfg_cards_data(mk(ConfigPage::Data));
            app.set_cfg_cards_domain(mk(ConfigPage::Domain));

            // 空间编辑面板初值：跟随当前选中的空间（没有就清空）
            let cur = snap.spaces.iter().find(|s| s.active);
            match cur {
                Some(s) => {
                    app.set_edit_space(s.name.clone().into());
                    app.set_edit_cwd(s.cwd.clone().into());
                    app.set_edit_whitelist(s.whitelist.join("\n").into());
                    app.set_edit_permission(s.permission.clone().into());
                    app.set_edit_sandbox(s.sandbox.clone().into());
                    app.set_edit_high_risk(s.high_risk.clone().into());
                }
                None => {
                    app.set_edit_space("".into());
                    app.set_edit_cwd("".into());
                    app.set_edit_whitelist("".into());
                    app.set_edit_permission("global".into());
                    app.set_edit_sandbox("off".into());
                    app.set_edit_high_risk("domain".into());
                }
            }

            // 领域概要编辑框跟随选中/激活领域
            let sel = domain_sel.as_ref().map(|(id, _)| id.clone());
            let dom = snap
                .domains
                .iter()
                .find(|d| Some(&d.id) == sel.as_ref())
                .or_else(|| snap.domains.iter().find(|d| d.active));
            if let Some(d) = dom {
                app.set_dom_summary(d.summary.clone().into());
                app.set_dom_summary_len(d.summary.chars().count() as i32);
                app.set_domain_name(d.name.clone().into());
            }

            // 通用渲染器：只下发**当前页**。
            //
            // 不下发整个页面清单，是因为 Slint 没有"按 id 从模型里取一项"的写法：
            // 传整个清单就得在 .slint 里 `for` 出 12 个 PageView 再靠 visible 选一个，
            // 12 页的控件树全部实例化只为显示 1 页。选页放在 Rust 侧是一次 find。
            app.set_render_page(crate::render::page_by_id(&snap.pages, &page_id));
        });
    }

    /// 上下文占用 / 用量（每回合结束刷一次）。
    fn refresh_stats_ui(&self, elapsed_ms: u64) {
        let ctx_window = self
            .cfg
            .llm
            .profiles
            .iter()
            .find(|p| Some(&p.name) == self.cfg.llm.active.as_ref())
            .and_then(|p| p.context_window)
            .unwrap_or(32_000) as i32;
        let used = self.agent.as_ref().map(|a| a.context_tokens()).unwrap_or(0) as i32;
        let pct = if ctx_window > 0 {
            (used * 100 / ctx_window).clamp(0, 100)
        } else {
            0
        };
        let (tin, tout) = (self.tokens_in as i32, self.tokens_out as i32);
        let _ = elapsed_ms;
        ui_set(&self.window, move |app| {
            app.set_ctx_window(ctx_window);
            app.set_ctx_used(used);
            app.set_ctx_pct(pct as f32 / 100.0);
            app.set_ctx_ratio(pct as f32 / 100.0);
            app.set_tokens_in(tin);
            app.set_tokens_out(tout);
        });
    }

    /// 重新装配（配置变更 / 组件启停 / 换模型之后都要走一次）。
    fn rebuild(&mut self) {
        self.agent = None;
        self.persist = None;
        self.loaded.clear();
        self.ensure_agent();
        self.apply_snapshot();
        self.refresh_stats_ui(0);
    }

    // -----------------------------------------------------------------------
    // 命令分发
    // -----------------------------------------------------------------------

    /// 渲染器按钮 → 既有命令的**唯一**路由点。
    ///
    /// 这里不实现任何业务：每种动作都转成一个已有的 `Cmd` 变体，好处是
    /// "点按钮"和"点旧界面的按钮"走同一条代码路径，不会出现两套行为。
    /// 动作名已经在装配层过白名单，这里再查一次是为了**接线漏了要看得见**
    /// （toast + 轨迹），而不是静默无反应。
    fn page_action(&mut self, action: &str, key: &str) {
        match action {
            "session.new" => self.handle(Cmd::NewSession),
            "session.open" => self.handle(Cmd::SessionOpen(key.to_string())),
            "session.delete" => self.handle(Cmd::SessionDelete(key.to_string())),
            "session.export" => self.handle(Cmd::SessionExport(key.to_string())),
            other => {
                push_trace(
                    &self.window,
                    &self.ui.traces,
                    "gear",
                    "动作",
                    format!("{other} 尚未接线"),
                    "warn",
                );
                toast(&self.window, format!("动作 {other} 尚未接线"));
            }
        }
    }

    fn handle(&mut self, cmd: Cmd) {
        match cmd {
            Cmd::Send(text) => self.send_turn(text),
            Cmd::NewSession => {
                self.cur_session = format!("s{}", now_ms());
                self.agent = None;
                self.persist = None;
                {
                    let mut v = self.ui.messages.lock().unwrap_or_else(|p| p.into_inner());
                    v.clear();
                }
                if let Ok(mut v) = self.ui.traces.lock() {
                    v.clear();
                }
                ui_set(&self.window, |app| {
                    app.set_messages(ModelRc::new(VecModel::from(Vec::new())));
                    app.set_traces(ModelRc::new(VecModel::from(Vec::new())));
                });
                self.ensure_agent();
                self.apply_snapshot();
                self.refresh_stats_ui(0);
            }
            Cmd::Refresh => {
                self.apply_snapshot();
                self.refresh_stats_ui(0);
                toast(&self.window, "已刷新");
            }
            // ---- 通用页面渲染器 ----
            Cmd::ShowPage(id) => {
                self.page_id = id;
                self.apply_snapshot();
            }
            Cmd::PageAction { action, key } => self.page_action(&action, &key),
            Cmd::PageField { key, value } => {
                // 草稿只在内存里：改字段不落盘，切页/刷新都还在，退出即丢。
                self.page_drafts.insert(key, value);
            }
            Cmd::PageSubmit(action) => self.page_action(&action, ""),
            Cmd::SetTheme(dark) => {
                self.cfg.app.theme = if dark { "dark".into() } else { "light".into() };
                ui_set(&self.window, move |app| app.set_is_dark(dark));
                self.save_config_quiet();
            }
            Cmd::SetFont(size) => {
                self.cfg.app.font_size = size;
                ui_set(&self.window, move |app| app.set_font_size(size as i32));
                self.save_config_quiet();
            }
            Cmd::OpenConfig => {
                let p = self.cfg_path.display().to_string();
                toast(&self.window, format!("配置文件：{p}"));
                if let Some(dir) = self.cfg_path.parent() {
                    open_in_explorer(dir, &self.window);
                }
            }
            Cmd::SetField { key, value } | Cmd::DraftField { key, value } => {
                self.set_field(&key, &value)
            }
            Cmd::SetFieldPath { key, path } => self.set_field(&key, &path),
            Cmd::SaveConfig => {
                let errs = self.cfg.validate();
                if !errs.is_empty() {
                    toast(
                        &self.window,
                        format!("配置有 {} 处问题：{}", errs.len(), errs.join("；")),
                    );
                    return;
                }
                match self.cfg.save(&self.cfg_path) {
                    Ok(()) => {
                        toast(&self.window, "配置已保存");
                        self.rebuild();
                    }
                    Err(e) => toast(&self.window, format!("保存失败：{e}")),
                }
            }
            Cmd::SetScope(rules) => {
                let rules: Vec<String> = rules
                    .into_iter()
                    .map(|r| r.trim().to_string())
                    .filter(|r| !r.is_empty())
                    .collect();
                self.cfg.scope.authorized = rules;
                self.save_config_quiet();
                // 授权范围是装配期参数：必须重建才生效，否则界面写着"已保存"
                // 而实际拦不拦还是旧清单。
                self.rebuild();
                toast(&self.window, "授权范围已保存并生效");
            }
            Cmd::SessionList(_) => self.apply_snapshot(),
            Cmd::SessionOpen(id) | Cmd::SessionRecall(id) => {
                self.cur_session = id;
                self.agent = None;
                self.persist = None;
                self.ensure_agent();
                self.apply_snapshot();
                toast(&self.window, "已切换到该会话");
            }
            Cmd::SessionView(id) => self.preview_session(&id),
            Cmd::SessionDelete(id) => self.delete_session(&id),
            Cmd::SessionExport(id) => self.export_session(&id),
            Cmd::TaskAdd(title) => self.tool_call("todo.write", serde_json::json!({"action":"add","text":title})),
            Cmd::TaskMove { id, col } => {
                let action = if col >= 3 { "done" } else { "undone" };
                let id: u32 = id.trim().parse().unwrap_or(0);
                self.tool_call(
                    "todo.write",
                    serde_json::json!({"action": action, "id": id}),
                );
            }
            Cmd::TaskDelete(id) => {
                let id: u32 = id.trim().parse().unwrap_or(0);
                self.tool_call("todo.write", serde_json::json!({"action":"remove","id": id}));
            }
            Cmd::LoadMemory(date) => {
                let path = self
                    .cfg
                    .data_root()
                    .join("memory")
                    .join("daily")
                    .join(format!("{date}.md"));
                let text = std::fs::read_to_string(&path)
                    .unwrap_or_else(|_| format!("（{} 没有记录）", date));
                ui_set(&self.window, move |app| {
                    app.set_daily_text(text.into());
                    app.set_daily_date(date.into());
                });
            }
            Cmd::AppendDaily(text) => self.tool_call(
                "memory.add",
                serde_json::json!({"text": text, "kind": "daily"}),
            ),
            Cmd::SwitchSpace(name) => self.switch_space(&name),
            Cmd::CreateSpace { name, note } => self.create_space(&name, &note),
            Cmd::RemoveSpace(name) => self.remove_space(&name),
            Cmd::SpacePick(name) => {
                self.space_group_edit = self
                    .ws
                    .as_ref()
                    .and_then(|w| w.get(&name))
                    .map(|w| w.plugins.clone())
                    .unwrap_or_default();
                self.apply_snapshot();
            }
            Cmd::SpaceToggleGroup(id) => {
                if let Some(i) = self.space_group_edit.iter().position(|g| g == &id) {
                    self.space_group_edit.remove(i);
                } else {
                    self.space_group_edit.push(id);
                }
                self.apply_snapshot();
            }
            Cmd::SpaceSave {
                name,
                cwd,
                whitelist,
                permission,
                sandbox,
                high_risk,
            } => self.save_space(&name, &cwd, &whitelist, &permission, &sandbox, &high_risk),
            Cmd::OpenSpaceDir(name) => {
                if let Some(ws) = &self.ws {
                    let root = ws.workspace_root_of(&name);
                    open_in_explorer(&root, &self.window);
                }
            }
            Cmd::InitSpaceDir(name) => match self.ws.as_ref().map(|w| w.init_layout(&name)) {
                Some(Ok(created)) if created.is_empty() => {
                    toast(&self.window, "工作区骨架已齐备，无需新建")
                }
                Some(Ok(created)) => {
                    toast(&self.window, format!("已新建 {} 项", created.len()));
                    self.apply_snapshot();
                }
                Some(Err(e)) => toast(&self.window, format!("初始化失败：{e}")),
                None => toast(&self.window, "空间注册表不可用"),
            },
            Cmd::PickTool(name) => self.describe_tool(&name),
            Cmd::ToolTest(name) => self.test_tool(&name),
            Cmd::RegOp { id, op: _ } => {
                // 组启停已删除：一个 .wasm 就是一个组件，停用靠改名为 `x.wasm.disabled`。
                // 界面上不再提供"关组"按钮，这里保留分支只为不破坏旧界面回调。
                toast(
                    &self.window,
                    format!("组件 {id} 的启停请改文件名：{id}.wasm.disabled / .wasm"),
                );
            }
            Cmd::ResetGroupBreakers(id) => {
                toast(
                    &self.window,
                    format!("组件组 {id} 的熔断状态不跨进程保留，重启即复位"),
                );
            }
            Cmd::SwitchDomain(id) => {
                self.cfg.domain.active = id.clone();
                self.save_config_quiet();
                self.domain_edit = None;
                self.rebuild();
                toast(&self.window, format!("已切换到领域：{id}"));
            }
            Cmd::DomainPick(i) => {
                let rows =
                    wpa_engine::domain::list(&self.cfg.domains_root(), &self.cfg.domain.active);
                if let Some(r) = rows.get(i) {
                    self.domain_edit = Some((r.id.clone(), r.component_ids.clone()));
                }
                self.apply_snapshot();
            }
            Cmd::DomainToggleGroup(g) => {
                if let Some((_, groups)) = &mut self.domain_edit {
                    if let Some(i) = groups.iter().position(|x| x == &g) {
                        groups.remove(i);
                    } else {
                        groups.push(g);
                    }
                }
                self.apply_snapshot();
            }
            Cmd::DomainSaveGroups => {
                if let Some((id, groups)) = self.domain_edit.clone() {
                    let path = self.cfg.domains_root().join(&id).join("domain.toml");
                    match wpa_engine::domain::set_components(&path, &groups) {
                        Ok(()) => {
                            self.domain_edit = None;
                            self.rebuild();
                            toast(&self.window, "领域已保存");
                        }
                        Err(e) => toast(&self.window, format!("保存失败：{e}")),
                    }
                } else {
                    toast(&self.window, "先选中一个领域再保存");
                }
            }
            Cmd::DomainToggleSkill(name) => self.toggle_domain_skill(&name),
            Cmd::DomainCreate { id, name } => {
                match wpa_engine::domain::create_domain(&self.cfg.domains_root(), &id, &name) {
                    Ok(()) => {
                        self.apply_snapshot();
                        toast(&self.window, format!("已创建领域：{name}"));
                    }
                    Err(e) => toast(&self.window, format!("创建失败：{e}")),
                }
            }
            Cmd::DomainRemove(id) => {
                match wpa_engine::domain::remove_domain(&self.cfg.domains_root(), &id) {
                    Ok(()) => {
                        self.apply_snapshot();
                        toast(&self.window, format!("已删除领域：{id}"));
                    }
                    Err(e) => toast(&self.window, format!("删除失败：{e}")),
                }
            }
            Cmd::DomainSummarySave { id, summary } => {
                match wpa_engine::domain::set_summary(&self.cfg.domains_root(), &id, &summary) {
                    Ok(()) => {
                        self.apply_snapshot();
                        toast(&self.window, "领域概要已保存");
                    }
                    Err(e) => toast(&self.window, format!("保存失败：{e}")),
                }
            }
            Cmd::DomainSaveAll {
                id,
                persona,
                workflow,
                constraints,
            } => {
                let path = self.cfg.domains_root().join(&id).join("domain.toml");
                let items = [
                    ("persona", persona.as_str()),
                    ("workflow", workflow.as_str()),
                    ("constraints", constraints.as_str()),
                ];
                match wpa_engine::domain::set_text_fields(&path, &items) {
                    Ok(()) => {
                        self.rebuild();
                        toast(&self.window, "领域说明书已保存");
                    }
                    Err(e) => toast(&self.window, format!("保存失败：{e}")),
                }
            }
            Cmd::DomainAiGenerate { id, summary } => self.ai_generate_domain(&id, &summary),
            Cmd::DomainKbAddRow | Cmd::DomainKbRemoveRow(_) => {
                toast(
                    &self.window,
                    "知识库声明在 domain.toml 的 [[kb]] 里编辑；保存后重新装配即生效",
                );
            }
            Cmd::DomainKbSave(_) => {
                toast(&self.window, "知识库声明请在 domain.toml 里编辑（组件读取 fs_roots）");
            }
            Cmd::DomainExtAdd { .. } | Cmd::DomainExtRemove(_) => {
                toast(
                    &self.window,
                    "外部工具已停止支持；需要新能力请写成 wasm 组件",
                );
            }
            Cmd::OpenGenSpec => {
                let path = match wpa_engine::domain::ensure_gen_spec(&self.cfg.data_root()) {
                    Ok(p) => p,
                    Err(e) => {
                        toast(&self.window, format!("生成规格书失败：{e}"));
                        return;
                    }
                };
                if let Some(dir) = path.parent() {
                    open_in_explorer(dir, &self.window);
                }
                toast(&self.window, format!("领域生成规格书：{}", path.display()));
            }
            Cmd::OpenSkillsDir => {
                let dir = self.cfg.data_root().join("skills");
                open_in_explorer(&dir, &self.window);
            }
            Cmd::OpenPluginsDir => {
                let dir = self.cfg.components_root();
                open_in_explorer(&dir, &self.window);
            }
            Cmd::SkillPick(name) => self.describe_skill(&name),
            Cmd::SkillOp { name, op } => self.skill_op(&name, &op),
            Cmd::SkillRemove { name } => self.skill_op(&name, "uninstall"),
            Cmd::SkillImport { path } => self.skill_import(&path),
            Cmd::UseModel(name) => {
                self.cfg.llm.active = Some(name.clone());
                if let Some(p) = self.cfg.llm.profiles.iter().find(|p| p.name == name) {
                    self.cfg.llm.model = p.model.clone();
                }
                self.save_config_quiet();
                self.rebuild();
                toast(&self.window, format!("已切换模型档案：{name}"));
            }
            Cmd::TestModel(name) => {
                let p = self.cfg.llm.profiles.iter().find(|p| p.name == name);
                match p {
                    Some(p) if !p.base_url.trim().is_empty() => toast(
                        &self.window,
                        format!("档案 {name} 指向 {}（连通性在下一轮对话里验证）", p.base_url),
                    ),
                    _ => toast(&self.window, format!("档案 {name} 未配置 base_url")),
                }
            }
            Cmd::EditModel(name) => {
                if let Some(p) = self.cfg.llm.profiles.iter().find(|p| p.name == name) {
                    let (n, d, u, m, k, c, t, v, e) = (
                        p.name.clone(),
                        p.driver.clone(),
                        p.base_url.clone(),
                        p.model.clone(),
                        p.api_key.clone().unwrap_or_default(),
                        p.context_window.unwrap_or(32_000).to_string(),
                        p.supports_tools.unwrap_or(true),
                        p.supports_vision.unwrap_or(false),
                        p.enabled,
                    );
                    ui_set(&self.window, move |app| {
                        app.set_md_name(n.into());
                        app.set_md_driver(d.into());
                        app.set_md_url(u.into());
                        app.set_md_model(m.into());
                        app.set_md_key(k.into());
                        app.set_md_ctx(c.into());
                        app.set_md_tools(t);
                        app.set_md_vision(v);
                        app.set_md_enabled(e);
                        app.set_md_new(false);
                        app.set_md_open(true);
                    });
                }
            }
            Cmd::NewModel => {
                ui_set(&self.window, |app| {
                    app.set_md_name("".into());
                    app.set_md_driver("openai".into());
                    app.set_md_url("".into());
                    app.set_md_model("".into());
                    app.set_md_key("".into());
                    app.set_md_ctx("32000".into());
                    app.set_md_tools(true);
                    app.set_md_vision(false);
                    app.set_md_enabled(true);
                    app.set_md_new(true);
                    app.set_md_open(true);
                });
            }
            Cmd::SaveModel {
                name,
                driver,
                base_url,
                model,
                api_key,
                ctx,
                tools_ok,
                vision,
                enabled,
            } => self.save_model(&name, &driver, &base_url, &model, &api_key, &ctx, tools_ok, vision, enabled),
            Cmd::DeleteModel(name) => {
                self.cfg.llm.profiles.retain(|p| p.name != name);
                if self.cfg.llm.active.as_deref() == Some(name.as_str()) {
                    self.cfg.llm.active = self.cfg.llm.profiles.first().map(|p| p.name.clone());
                }
                self.cfg.llm.fallback.retain(|f| f != &name);
                self.save_config_quiet();
                self.rebuild();
                toast(&self.window, format!("档案 {name} 已删除"));
            }
            Cmd::CopyMessage(text) => {
                // 走自写的 Win32 剪贴板：不引第三方依赖，也不需要额外 COM 初始化。
                match crate::clipboard::copy(&text) {
                    Ok(()) => toast(&self.window, "已复制"),
                    Err(e) => toast(&self.window, format!("复制失败：{e}")),
                }
            }
            Cmd::ApprovalGrantSession(_) => {
                // 真正的会话级放行已经在 `UiHandle::approver` 里用 Session 档回执，
                // 这里只负责把浮层关掉——不能再往白名单里塞一次，
                // 否则「本会话都允许」会变成「永久允许」。
                ui_set(&self.window, |app| app.set_approval_open(false));
            }
            Cmd::ApprovalGrantSpace(_) => {
                toast(&self.window, "「加入空间白名单」请在空间页的工具组里勾选");
            }
            Cmd::ReloadTree | Cmd::ScanPlugins => {
                self.rebuild();
                toast(&self.window, "已重新装载组件");
            }
            Cmd::Shutdown => {}
        }
    }

    // -----------------------------------------------------------------------
    // 会话
    // -----------------------------------------------------------------------

    /// 一轮对话。
    fn send_turn(&mut self, text: String) {
        self.cancel.store(false, Ordering::Relaxed);
        self.ensure_agent();
        if self.agent.is_none() {
            toast(&self.window, "会话未就绪（装配失败，请查看轨迹栏提示）");
            return;
        }

        let root = self.workspace_root();
        let sections = domain_sections(&self.cfg, root.as_deref());

        push_msg(&self.window, &self.ui.messages, "user", text.clone());
        set_busy(&self.window, true);

        let out = {
            let agent = self.agent.as_mut().expect("checked above");
            // 每回合重读领域 + AGENTS.md：改完下一轮生效，不用重启。
            agent.set_prompt_sections(sections);
            self.rt.block_on(agent.turn(&text))
        };
        set_busy(&self.window, false);

        match out {
            Ok(o) => {
                self.tokens_in += o.usage.prompt_tokens as u64;
                self.tokens_out += o.usage.completion_tokens as u64;
                finish_stream_msg(&self.window, &self.ui, "assistant", o.text.clone());
                if let (Some(p), Some(a)) = (self.persist.as_mut(), self.agent.as_ref()) {
                    if let Err(e) = p.save(a) {
                        toast(&self.window, format!("会话保存失败：{e}"));
                    }
                }
                self.refresh_stats_ui(0);
                self.apply_snapshot();
            }
            Err(e) => {
                push_msg(
                    &self.window,
                    &self.ui.messages,
                    "system",
                    format!("执行失败：{e}"),
                );
            }
        }
    }

    /// 会话预览：只读拉取，不动当前对话。
    fn preview_session(&mut self, id: &str) {
        let rec = wpa_engine::session_persist::list_sessions(&self.cfg.data_root())
            .unwrap_or_default()
            .into_iter()
            .find(|r| r.id == id);
        let Some(rec) = rec else {
            toast(&self.window, format!("找不到会话 {id}"));
            return;
        };
        let rows: Vec<ChatMsg> = rec
            .messages
            .iter()
            .map(|m| ChatMsg {
                role: match m.role {
                    0 => "user".into(),
                    1 => "assistant".into(),
                    _ => "system".into(),
                },
                text: m.text.clone().into(),
            })
            .collect();
        let title = if rec.title.trim().is_empty() {
            "(无标题)".to_string()
        } else {
            rec.title.clone()
        };
        let meta = format!(
            "{} · {} 轮 · {}",
            format_time(rec.updated_ms),
            rec.turns,
            if rec.workspace.is_empty() {
                "全局"
            } else {
                rec.workspace.as_str()
            }
        );
        let sid = rec.id.clone();
        ui_set(&self.window, move |app| {
            app.set_session_view(ModelRc::new(VecModel::from(rows)));
            app.set_session_view_title(title.into());
            app.set_session_view_meta(meta.into());
            app.set_session_view_id(sid.into());
        });
    }

    fn delete_session(&mut self, id: &str) {
        let meta = wpa_engine::SessionMeta::default();
        match SessionPersist::open(&self.cfg.data_root(), id, meta) {
            Ok(p) => match p.delete() {
                Ok(_) => {
                    if id == self.cur_session {
                        self.cur_session = format!("s{}", now_ms());
                        self.agent = None;
                        self.persist = None;
                        self.ensure_agent();
                    }
                    self.apply_snapshot();
                    toast(&self.window, "会话已删除");
                }
                Err(e) => toast(&self.window, format!("删除失败：{e}")),
            },
            Err(e) => toast(&self.window, format!("打开会话库失败：{e}")),
        }
    }

    /// 导出为 Markdown（`<data>/exports/<会话id>.md`）。
    fn export_session(&mut self, id: &str) {
        let rec = wpa_engine::session_persist::list_sessions(&self.cfg.data_root())
            .unwrap_or_default()
            .into_iter()
            .find(|r| r.id == id);
        let Some(rec) = rec else {
            toast(&self.window, format!("找不到会话 {id}"));
            return;
        };
        let dir = self.cfg.data_root().join("exports");
        if let Err(e) = std::fs::create_dir_all(&dir) {
            toast(&self.window, format!("创建导出目录失败：{e}"));
            return;
        }
        let mut md = format!(
            "# {}\n\n- 会话：`{}`\n- 更新时间：{}\n- 轮次：{}\n- 空间：{}\n\n---\n\n",
            if rec.title.trim().is_empty() { "未命名会话" } else { rec.title.as_str() },
            rec.id,
            format_time(rec.updated_ms),
            rec.turns,
            if rec.workspace.is_empty() { "全局" } else { rec.workspace.as_str() },
        );
        for m in &rec.messages {
            let who = match m.role {
                0 => "我",
                1 => "智能体",
                _ => "系统",
            };
            md.push_str(&format!("## {who}\n\n{}\n\n", m.text.trim()));
        }
        let path = dir.join(format!("{id}.md"));
        match std::fs::write(&path, md) {
            Ok(()) => {
                open_in_explorer(&dir, &self.window);
                toast(&self.window, format!("已导出：{}", path.display()));
            }
            Err(e) => toast(&self.window, format!("导出失败：{e}")),
        }
    }

    // -----------------------------------------------------------------------
    // 空间
    // -----------------------------------------------------------------------

    fn switch_space(&mut self, name: &str) {
        let Some(ws) = &self.ws else {
            toast(&self.window, "空间注册表不可用");
            return;
        };
        match ws.switch(name) {
            Ok(_) => {
                self.space_group_edit.clear();
                self.rebuild();
                toast(&self.window, format!("已切换到空间：{name}"));
            }
            Err(e) => toast(&self.window, format!("切换失败：{e}")),
        }
    }

    fn create_space(&mut self, name: &str, note: &str) {
        let Some(ws) = &self.ws else {
            toast(&self.window, "空间注册表不可用");
            return;
        };
        let w = workspace_core::Workspace {
            name: name.trim().to_string(),
            note: note.to_string(),
            ..Default::default()
        };
        match ws.create(w) {
            Ok(_) => {
                self.apply_snapshot();
                toast(&self.window, format!("已创建空间：{name}"));
            }
            Err(e) => toast(&self.window, format!("创建失败：{e}")),
        }
    }

    fn remove_space(&mut self, name: &str) {
        let Some(ws) = &self.ws else {
            toast(&self.window, "空间注册表不可用");
            return;
        };
        match ws.remove(name) {
            Ok(true) => {
                self.rebuild();
                toast(&self.window, format!("已删除空间：{name}"));
            }
            Ok(false) => toast(&self.window, format!("空间不存在：{name}")),
            Err(e) => toast(&self.window, format!("删除失败：{e}")),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn save_space(
        &mut self,
        name: &str,
        cwd: &str,
        whitelist: &str,
        permission: &str,
        sandbox: &str,
        high_risk: &str,
    ) {
        let Some(ws) = &self.ws else {
            toast(&self.window, "空间注册表不可用");
            return;
        };
        let Some(mut w) = ws.get(name) else {
            toast(&self.window, format!("空间不存在：{name}"));
            return;
        };
        // 空白名单 = 不设限制（不是"一个工具都不许"），与 `effective_tools` 语义一致
        w.plugins = whitelist
            .lines()
            .map(|l| l.trim().to_string())
            .filter(|l| !l.is_empty())
            .collect();
        w.cwd = cwd.trim().to_string();
        w.unrestricted = permission == "unrestricted";
        w.sandbox_enabled = match sandbox {
            "on" => Some(true),
            "off" => Some(false),
            _ => None,
        };
        w.allow_high_risk = match high_risk {
            "on" => Some(true),
            "off" => Some(false),
            _ => None,
        };
        match ws.update(w) {
            Ok(()) => {
                self.space_group_edit.clear();
                self.rebuild();
                toast(&self.window, "空间已保存");
            }
            Err(e) => toast(&self.window, format!("保存失败：{e}")),
        }
    }

    // -----------------------------------------------------------------------
    // 领域 / 技能 / 模型
    // -----------------------------------------------------------------------

    fn toggle_domain_skill(&mut self, name: &str) {
        // 改哪个领域：优先编辑态选中的，否则当前激活的
        let id = match &self.domain_edit {
            Some((id, _)) => id.clone(),
            None => self.cfg.domain.active.clone(),
        };
        if id.trim().is_empty() {
            toast(&self.window, "没有选中领域");
            return;
        }
        let dir = self.cfg.domains_root().join(&id);
        let path = dir.join("domain.toml");
        let mut skills = wpa_engine::domain::load(&dir)
            .map(|p| p.manifest.skills)
            .unwrap_or_default();
        if let Some(i) = skills.iter().position(|s| s == name) {
            skills.remove(i);
        } else {
            skills.push(name.to_string());
        }
        match wpa_engine::domain::set_skills(&path, &skills) {
            Ok(()) => {
                self.rebuild();
                toast(&self.window, format!("领域 {id} 的技能引用已更新"));
            }
            Err(e) => toast(&self.window, format!("保存失败：{e}")),
        }
    }

    /// AI 生成领域说明书（一次模型调用，不走 Agent 主循环）。
    fn ai_generate_domain(&mut self, id: &str, summary: &str) {
        let dir = self.cfg.domains_root().join(id);
        let Ok(pack) = wpa_engine::domain::load(&dir) else {
            toast(&self.window, format!("领域 {id} 装载失败"));
            return;
        };
        if summary.trim().is_empty() {
            toast(&self.window, "先写一句这个领域是干什么的，再让模型展开");
            return;
        }
        let spec = wpa_engine::domain::ensure_gen_spec(&self.cfg.data_root())
            .and_then(|p| std::fs::read_to_string(&p).map_err(|e| e.to_string()))
            .unwrap_or_default();
        let (sys, user) = wpa_engine::domain::gen_prompt(&pack, summary, &spec);
        let chain = self.cfg.llm.resolve_chain(self.cfg.llm.active.as_deref());
        let (provider, _w) = wpa_engine::llm::FallbackProvider::build(&chain);
        let Some(provider) = provider else {
            toast(&self.window, "没有可用模型：先到「模型」页配一个档案");
            return;
        };
        let msgs = vec![
            base_llm::ChatMessage {
                role: base_llm::ChatRole::System,
                content: sys,
                tool_calls: None,
                tool_call_id: None,
            },
            base_llm::ChatMessage {
                role: base_llm::ChatRole::User,
                content: user,
                tool_calls: None,
                tool_call_id: None,
            },
        ];
        ui_set(&self.window, |app| app.set_ai_busy(true));
        let out = self.rt.block_on(provider.complete(&msgs, &[]));
        ui_set(&self.window, |app| app.set_ai_busy(false));
        match out {
            Ok(c) => {
                let text = c.content.unwrap_or_default();
                match wpa_engine::domain::extract_json_object(&text) {
                    Ok(v) => match wpa_engine::domain::apply_generated(&dir, &v) {
                        Ok(rep) => {
                            self.rebuild();
                            toast(&self.window, rep.describe());
                        }
                        Err(e) => toast(&self.window, format!("写入领域失败：{e}")),
                    },
                    Err(e) => toast(&self.window, format!("模型返回的不是可用的 JSON：{e}")),
                }
            }
            Err(e) => toast(&self.window, format!("模型调用失败：{e}")),
        }
    }

    /// 能力页/工具页选中一条：把详情填进右栏。
    fn describe_tool(&mut self, name: &str) {
        let Some(agent) = &self.agent else {
            toast(&self.window, "会话未就绪");
            return;
        };
        let Some(tool) = agent.tools().get(name) else {
            toast(&self.window, format!("工具 {name} 不存在"));
            return;
        };
        let (brief, risk, group) = {
            let brief = tool.brief();
            let risk = format!("{:?}", tool.risk()).to_lowercase();
            let group = self
                .loaded
                .iter()
                .find(|c| c.tools.iter().any(|t| t == name))
                .map(|c| c.id.clone())
                .unwrap_or_else(|| "core".to_string());
            (brief, risk, group)
        };
        let (n, g, r, b) = (name.to_string(), group, risk, brief);
        ui_set(&self.window, move |app| {
            app.set_ab_id(n.clone().into());
            app.set_ab_name(n.into());
            app.set_ab_group(g.into());
            app.set_ab_source("wasm 组件 / 内核内置".into());
            app.set_ab_risk(r.into());
            app.set_ab_status("ok".into());
            app.set_ab_note(b.into());
            app.set_ab_installed(true);
            app.set_ab_installable(false);
            app.set_ab_enabled(true);
        });
    }

    /// 工具冒烟：只调无副作用的能力（`*list` / `*status` 一类）。
    fn test_tool(&mut self, name: &str) {
        if !name.contains("list") && !name.contains("status") {
            toast(
                &self.window,
                format!("{name} 有副作用，不在这里直连调用；请在对话里用自然语言触发"),
            );
            return;
        }
        self.tool_call(name, serde_json::json!({}));
    }

    fn describe_skill(&mut self, name: &str) {
        let skills = scan_skills(&self.cfg.data_root());
        let Some(s) = skills.into_iter().find(|s| s.name == name) else {
            toast(&self.window, format!("找不到技能 {name}"));
            return;
        };
        let (n, v, st, tr, d, ch, inst, en, br) = (
            s.name.clone(),
            s.version.clone(),
            skill_state(&s).to_string(),
            s.trigger.clone(),
            s.dir.clone(),
            s.chars as i32,
            s.installed,
            s.enabled,
            s.broken,
        );
        ui_set(&self.window, move |app| {
            app.set_sk_cur(n.clone().into());
            app.set_sk_has(true);
            app.set_sk_name(n.into());
            app.set_sk_version(v.into());
            app.set_sk_state(st.into());
            app.set_sk_trigger(tr.into());
            app.set_sk_dir(d.into());
            app.set_sk_chars(ch);
            app.set_sk_installed(inst);
            app.set_sk_enabled(en);
            app.set_sk_broken(br);
        });
    }

    /// 技能启停/卸载：目录式技能用 `.disabled` 后缀表达停用。
    fn skill_op(&mut self, name: &str, op: &str) {
        let root = self.cfg.data_root().join("skills");
        let on = root.join(name);
        let off = root.join(format!("{name}.disabled"));
        let res: Result<String, String> = match op {
            "disable" => {
                if on.is_dir() {
                    std::fs::rename(&on, &off)
                        .map(|_| format!("技能 {name} 已停用"))
                        .map_err(|e| format!("停用失败：{e}"))
                } else {
                    Err(format!("技能 {name} 已经是停用状态"))
                }
            }
            "enable" => {
                if off.is_dir() {
                    std::fs::rename(&off, &on)
                        .map(|_| format!("技能 {name} 已启用"))
                        .map_err(|e| format!("启用失败：{e}"))
                } else {
                    Err(format!("技能 {name} 已经是启用状态"))
                }
            }
            "uninstall" | "remove" => {
                let target = if on.is_dir() { on } else { off };
                std::fs::remove_dir_all(&target)
                    .map(|_| format!("技能 {name} 已删除"))
                    .map_err(|e| format!("删除失败：{e}"))
            }
            "install" => Err("请用「导入技能包」选择 zip，或直接把技能目录放进技能根目录".into()),
            other => Err(format!("未知操作：{other}")),
        };
        match res {
            Ok(msg) => {
                self.apply_snapshot();
                toast(&self.window, msg);
            }
            Err(e) => toast(&self.window, e),
        }
    }

    /// 导入技能包（zip）：解到 `<data>/skills/<名字>/`。
    fn skill_import(&mut self, path: &str) {
        let root = self.cfg.data_root().join("skills");
        if let Err(e) = std::fs::create_dir_all(&root) {
            toast(&self.window, format!("创建技能目录失败：{e}"));
            return;
        }
        let file = match std::fs::File::open(path) {
            Ok(f) => f,
            Err(e) => {
                toast(&self.window, format!("打开 zip 失败：{e}"));
                return;
            }
        };
        let mut zip = match zip::ZipArchive::new(file) {
            Ok(z) => z,
            Err(e) => {
                toast(&self.window, format!("不是可用的 zip：{e}"));
                return;
            }
        };
        // 技能名：优先用 SKILL.md 的父目录名，退化为 zip 文件名
        let mut name = Path::new(path)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("skill")
            .to_string();
        for i in 0..zip.len() {
            let Ok(f) = zip.by_index(i) else { continue };
            let n = f.name().replace('\\', "/");
            if n.ends_with("SKILL.md") {
                if let Some(parent) = Path::new(&n).parent() {
                    if let Some(last) = parent.file_name().and_then(|s| s.to_str()) {
                        if !last.is_empty() {
                            name = last.to_string();
                        }
                    }
                }
                break;
            }
        }
        let dest = root.join(&name);
        let mut count = 0usize;
        let mut err: Option<String> = None;
        for i in 0..zip.len() {
            let mut f = match zip.by_index(i) {
                Ok(f) => f,
                Err(e) => {
                    err = Some(format!("读取第 {i} 项失败：{e}"));
                    break;
                }
            };
            // enclosed_name 会拒绝 `../` 之类的路径：解压必须防目录穿越
            let Some(rel) = f.enclosed_name() else {
                continue;
            };
            // 去掉 zip 自带的顶层目录，让 SKILL.md 落在技能目录根上
            let stripped: PathBuf = {
                let mut it = rel.components();
                let first = it.next();
                let rest: PathBuf = match first {
                    Some(std::path::Component::Normal(seg)) if seg == name.as_str() => it.collect(),
                    _ => rel.clone(),
                };
                if rest.as_os_str().is_empty() {
                    rel.clone()
                } else {
                    rest
                }
            };
            let target = dest.join(&stripped);
            if f.is_dir() {
                let _ = std::fs::create_dir_all(&target);
                continue;
            }
            if let Some(parent) = target.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            match std::fs::File::create(&target).and_then(|mut out| std::io::copy(&mut f, &mut out)) {
                Ok(_) => count += 1,
                Err(e) => {
                    err = Some(format!("写入 {} 失败：{e}", target.display()));
                    break;
                }
            }
        }
        match err {
            Some(e) => toast(
                &self.window,
                format!("导入中断（已写 {count} 个文件）：{e}"),
            ),
            None => {
                self.apply_snapshot();
                toast(
                    &self.window,
                    format!("技能 {name} 已导入（{count} 个文件）→ {}", dest.display()),
                );
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn save_model(
        &mut self,
        name: &str,
        driver: &str,
        base_url: &str,
        model: &str,
        api_key: &str,
        ctx: &str,
        tools_ok: bool,
        vision: bool,
        enabled: bool,
    ) {
        let name = name.trim();
        if name.is_empty() || model.trim().is_empty() {
            toast(&self.window, "档案名与模型名不能为空");
            return;
        }
        let profile = base_llm::LlmProfile {
            name: name.to_string(),
            driver: if driver.trim().is_empty() {
                "openai".into()
            } else {
                driver.trim().to_string()
            },
            base_url: base_url.trim().to_string(),
            model: model.trim().to_string(),
            api_key: {
                let k = api_key.trim();
                if k.is_empty() {
                    None
                } else {
                    Some(k.to_string())
                }
            },
            // 表单只暴露 4 个开关；其余字段保留"未显式设置"的语义，
            // 由 provider 走各自缺省值，不在界面里假装能配。
            temperature: None,
            max_tokens: None,
            enabled,
            mode: "agent".into(),
            context_window: ctx.trim().parse().ok().or(Some(32_000)),
            supports_tools: Some(tools_ok),
            supports_vision: Some(vision),
            cost_per_1k_in: None,
            cost_per_1k_out: None,
            reasoning_effort: None,
        };
        match self.cfg.llm.profiles.iter().position(|p| p.name == name) {
            Some(i) => self.cfg.llm.profiles[i] = profile,
            None => self.cfg.llm.profiles.push(profile),
        }
        if self.cfg.llm.active.is_none() {
            self.cfg.llm.active = Some(name.to_string());
            self.cfg.llm.model = model.trim().to_string();
        }
        self.save_config_quiet();
        self.rebuild();
        ui_set(&self.window, |app| app.set_md_open(false));
        toast(&self.window, format!("档案 {name} 已保存"));
    }

    // -----------------------------------------------------------------------
    // 工具调用（界面动作 → 组件）
    // -----------------------------------------------------------------------

    /// 从界面发起一次工具调用。
    ///
    /// 走 `agent.tools()` 里的那颗工具（其内部持有**唯一**的组件宿主），
    /// 不新建宿主——见文件头的「宿主唯一性」。
    fn tool_call(&mut self, tool: &str, args: serde_json::Value) {
        let root = self.workspace_root();
        let out = {
            let Some(agent) = self.agent.as_ref() else {
                toast(&self.window, "会话未就绪（装配失败）");
                return;
            };
            let Some(t) = agent.tools().get(tool) else {
                toast(&self.window, format!("工具 {tool} 未装载"));
                return;
            };
            let ctx = wpa_api::ToolCtx {
                session_id: self.cur_session.clone(),
                turn: agent.turn_no(),
                workspace_root: root,
                scope: self.cfg.scope.authorized.clone(),
                denylist: self.cfg.scope.denylist.clone(),
                read_only: false,
            };
            self.rt.block_on(t.call(&ctx, args))
        };
        if out.ok {
            toast(&self.window, out.content);
        } else {
            toast(&self.window, format!("{tool} 失败：{}", out.content));
        }
        self.apply_snapshot();
    }

    // -----------------------------------------------------------------------
    // 配置
    // -----------------------------------------------------------------------

    fn set_field(&mut self, key: &str, value: &str) {
        match self.cfg.set_field(key, value) {
            Ok(()) => {
                // 配置项改动后立即刷新卡片，避免"输入了但界面不认"
                self.apply_snapshot();
            }
            Err(e) => toast(&self.window, e),
        }
    }

    fn save_config_quiet(&self) {
        if let Err(e) = self.cfg.save(&self.cfg_path) {
            toast(&self.window, format!("配置写盘失败：{e}"));
        }
    }
}

// ---------------------------------------------------------------------------
// 纯函数辅助
// ---------------------------------------------------------------------------

/// 领域说明书三段 + AGENTS.md 拼成的提示词段。
fn domain_sections(cfg: &AppConfig, root: Option<&Path>) -> Vec<String> {
    let dir = cfg.active_domain_dir();
    let mut sections: Vec<String> = Vec::new();
    if let Ok(pack) = wpa_engine::domain::load(&dir) {
        if let Some(p) = pack.persona() {
            sections.push(format!("【角色】\n{p}"));
        }
        if let Some(w) = pack.workflow_section() {
            sections.push(format!("【工作范式】\n{w}"));
        }
        if let Some(c) = pack.constraints_section() {
            sections.push(format!("【业务红线】\n{c}"));
        }
    }
    let (mut all, _warns) = wpa_engine::agents_md_sections(root);
    all.extend(sections);
    all
}

/// 当前生效模型名（档案名优先，没档案就用 `[llm].model`）。
fn active_model_name(cfg: &AppConfig) -> String {
    cfg.llm
        .active_profile()
        .map(|p| p.model.clone())
        .unwrap_or_else(|| cfg.llm.model.clone())
}

/// 领域声明的组能装配出多少工具（与装配期展开口径一致：组内工具数）。
fn self_tool_count(snap: &wpa_engine::Snapshot, groups: &[String]) -> usize {
    wpa_engine::snapshot::tool_surface(&snap.tools, groups)
}

/// `base-store` 的会话记录 → 界面行。
fn session_row_of(rec: &base_store::SessionRecord) -> wpa_engine::SessionRow {
    wpa_engine::SessionRow {
        id: rec.id.clone(),
        title: if rec.title.trim().is_empty() {
            "(无标题)".to_string()
        } else {
            rec.title.clone()
        },
        updated_ms: rec.updated_ms,
        turns: rec.turns,
        workspace: rec.workspace.clone(),
        profile: rec.profile.clone(),
    }
}

/// 技能状态一句话（界面不做状态推导）。
fn skill_state(s: &wpa_engine::SkillRow) -> String {
    if s.broken {
        "损坏".into()
    } else if !s.enabled {
        "已停用".into()
    } else {
        "已启用".into()
    }
}

/// `FieldKind` → 界面控件类型字符串（`.slint` 的 `CfgItem.kind`）。
fn field_kind_str(k: &FieldKind) -> &'static str {
    match k {
        FieldKind::Bool => "bool",
        FieldKind::Int { .. } => "int",
        FieldKind::Slider { .. } => "slider",
        FieldKind::Float { .. } => "float",
        FieldKind::Text => "text",
        FieldKind::Secret => "secret",
        FieldKind::Path { .. } => "path",
        FieldKind::Enum { .. } => "enum",
        FieldKind::Pick { .. } => "pick",
        FieldKind::Action { .. } => "action",
        FieldKind::List => "list",
    }
}

/// 下拉候选项：枚举取静态表，动态来源按配置实时解析。
fn field_options(k: &FieldKind, cfg: &AppConfig) -> Vec<String> {
    match k {
        FieldKind::Enum { options } => options.iter().map(|s| (*s).to_string()).collect(),
        FieldKind::Pick { from } | FieldKind::Action { from } => from.options(cfg),
        _ => Vec::new(),
    }
}

/// 读组件 kv 的落盘文件（`<kv_dir>/<id>.json`）。
///
/// 直接读文件而不是问宿主：看板要的是"它记录了什么"，组件没装载/正在跑
/// 长任务时也应该读得出来。
fn read_kv(cfg: &AppConfig, id: &str) -> std::collections::BTreeMap<String, String> {
    let path = cfg.components_kv_dir().join(format!("{id}.json"));
    let Ok(raw) = std::fs::read(&path) else {
        return Default::default();
    };
    serde_json::from_slice(&raw).unwrap_or_default()
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// 毫秒时间戳 → 本地时间字符串（会话列表用）。
fn format_time(ms: u64) -> String {
    if ms == 0 {
        return "-".to_string();
    }
    let secs = (ms / 1000) as i64;
    let days = secs.div_euclid(86400);
    let rem = secs.rem_euclid(86400);
    let (year, month, day) = civil_from_days(days);
    format!(
        "{year:04}-{month:02}-{day:02} {:02}:{:02}",
        rem / 3600,
        (rem % 3600) / 60
    )
}

/// _days since 1970-01-01 → (year, month, day)，Howard Hinnant 的算法（无依赖）。
fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (y + if m <= 2 { 1 } else { 0 }, m, d)
}

/// `todos` kv（行式：`0|id|标题`）→ 任务行。
fn parse_todos(raw: &str) -> Vec<wpa_engine::TodoRow> {
    let mut out = Vec::new();
    for line in raw.lines() {
        let mut it = line.splitn(3, '|');
        let done = it.next().unwrap_or("").trim() == "1";
        let id = it
            .next()
            .and_then(|s| s.trim().parse::<u32>().ok())
            .unwrap_or(0);
        let text = it.next().unwrap_or("").to_string();
        if id == 0 || text.trim().is_empty() {
            continue;
        }
        out.push(wpa_engine::TodoRow { id, text, done });
    }
    out.sort_by_key(|t| t.id);
    out
}

/// `<data>/memory/` → 记忆行（`curated.md` 是长期，`daily/<date>.md` 是当日）。
fn read_memories(data_root: &Path) -> Vec<wpa_engine::MemoryRow> {
    let dir = data_root.join("memory");
    let mut out = Vec::new();
    let mut push_doc = |path: &Path, kind: &str, date: &str| {
        let Ok(text) = std::fs::read_to_string(path) else {
            return;
        };
        for line in text.lines() {
            let l = line.trim();
            if let Some(rest) = l.strip_prefix("- ") {
                if !rest.trim().is_empty() {
                    out.push(wpa_engine::MemoryRow {
                        kind: kind.to_string(),
                        date: date.to_string(),
                        text: rest.trim().to_string(),
                    });
                }
            }
        }
    };
    push_doc(&dir.join("curated.md"), "curated", "");
    if let Ok(rd) = std::fs::read_dir(dir.join("daily")) {
        let mut dates: Vec<(String, PathBuf)> = rd
            .flatten()
            .filter_map(|e| {
                let p = e.path();
                let stem = p.file_stem()?.to_str()?.to_string();
                Some((stem, p))
            })
            .collect();
        dates.sort();
        for (date, p) in dates {
            push_doc(&p, "daily", &date);
        }
    }
    out
}

/// 扫 `<data>/skills/`：目录式（`<name>/SKILL.md`）与单文件式（`<name>.md`）都认。
///
/// 停用表达为目录/文件名的 `.disabled` 后缀——不给技能加清单文件，
/// 因此也没有"enabled 字段"可写，只能靠文件系统表达。
fn scan_skills(data_root: &Path) -> Vec<wpa_engine::SkillRow> {
    let root = data_root.join("skills");
    let Ok(rd) = std::fs::read_dir(&root) else {
        return Vec::new();
    };
    let mut out: Vec<wpa_engine::SkillRow> = Vec::new();
    for e in rd.flatten() {
        let path = e.path();
        let raw = e.file_name().to_string_lossy().into_owned();
        let (base, enabled) = match raw.strip_suffix(".disabled") {
            Some(b) => (b.to_string(), false),
            None => (raw.clone(), true),
        };
        if path.is_dir() {
            let md = path.join("SKILL.md");
            match std::fs::read_to_string(&md) {
                Ok(text) => out.push(skill_row(&base, &path, &text, enabled)),
                Err(_) => out.push(wpa_engine::SkillRow {
                    id: format!("skills.{base}"),
                    name: base.clone(),
                    dir: path.display().to_string(),
                    installed: true,
                    enabled,
                    group_enabled: true,
                    broken: true,
                    status: "broken".into(),
                    note: "缺少 SKILL.md".into(),
                    version: "-".into(),
                    ..Default::default()
                }),
            }
            continue;
        }
        let lower = base.to_lowercase();
        if let Some(stem) = lower.strip_suffix(".md") {
            if let Ok(text) = std::fs::read_to_string(&path) {
                out.push(skill_row(stem, &path, &text, enabled));
            }
        }
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

fn skill_row(name: &str, path: &Path, text: &str, enabled: bool) -> wpa_engine::SkillRow {
    let (mut title, mut trigger, body) = split_skill(text);
    if title.trim().is_empty() {
        title = name.to_string();
    }
    let chars = body.chars().count();
    if trigger.trim().is_empty() {
        trigger = body
            .lines()
            .map(str::trim)
            .find(|l| !l.is_empty())
            .unwrap_or("")
            .chars()
            .take(80)
            .collect();
    }
    let broken = body.trim().is_empty();
    wpa_engine::SkillRow {
        id: format!("skills.{name}"),
        name: name.to_string(),
        trigger,
        version: "1.0".into(),
        dir: path.display().to_string(),
        chars,
        has_assets: has_assets(path),
        installed: true,
        enabled,
        group_enabled: true,
        broken,
        status: if broken {
            "broken".into()
        } else if enabled {
            "ok".into()
        } else {
            "disabled".into()
        },
        note: format!("{title} · {chars} 字"),
        ..Default::default()
    }
}

/// 拆 `---` front matter：返回 (name, trigger, 正文)。
///
/// 复用 `domain::split_front_matter`：技能与领域说明书写的是同一种头，
/// 各写一份解析只会在"引号要不要去掉"这类细节上分叉。
fn split_skill(text: &str) -> (String, String, String) {
    let (meta, body) = wpa_engine::domain::split_front_matter(text);
    let pick = |key: &str| -> String {
        meta.iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(key))
            .map(|(_, v)| v.clone())
            .unwrap_or_default()
    };
    (pick("name"), pick("trigger"), body)
}

/// 目录里有 SKILL.md 之外的文件（说明带资源）。
fn has_assets(path: &Path) -> bool {
    if path.is_file() {
        return false;
    }
    let Ok(rd) = std::fs::read_dir(path) else {
        return false;
    };
    rd.flatten().any(|e| {
        let n = e.file_name().to_string_lossy().to_ascii_lowercase();
        n != "skill.md"
    })
}
