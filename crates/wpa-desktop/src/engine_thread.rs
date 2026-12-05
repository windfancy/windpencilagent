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
use wpa_engine::{ApprovalBridge, ApprovalChoice, PendingApproval, SessionPersist};

use crate::{
    AppWindow, CapGroupRow, ChatMsg, RegEntryRow, RegGroupRow, SessionRow, SkillItem, ToolRow,
    TraceRow,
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
    ToolTest(String),
    ReloadTree,
    ScanPlugins,
    OpenPluginsDir,
    OpenConfig,
    SetTheme(bool),
    SetFont(u32),
    SetScope(Vec<String>),
    SaveConfig,
    SpacePick(String),
    OpenSpaceDir(String),
    InitSpaceDir(String),
    ApprovalGrantSession(String),
    ApprovalGrantSpace(String),
    PickTool(String),
    RegOp { id: String, op: String },
    OpenSkillsDir,
    DeleteModel(String),
    SwitchDomain(String),
    CopyMessage(String),
    SkillImport { path: String },
    SkillRemove { name: String },
    SkillPick(String),
    SkillOp { name: String, op: String },
    SessionList(String),
    SessionView(String),
    SessionOpen(String),
    SessionDelete(String),
    SessionExport(String),
    SessionRecall(String),
    DomainCreate { id: String, name: String },
    DomainRemove(String),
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
    /// 路径字段选了新路径：只进草稿，与手动输入同一条路。
    PagePick { key: String, path: String },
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
    /// 编辑型页面（领域/空间/模型）的选中项：页面内容按它现拼，表单据它预填。
    sel: wpa_engine::PageSel,
    ws: Option<workspace_core::WorkspaceRegistry>,
    persist: Option<SessionPersist>,
    bridge: Arc<ApprovalBridge>,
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
        sel: wpa_engine::PageSel::default(),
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

                // 领域注入：persona + 工作范式 + 红线 与 AGENTS.md 并列。
                // 只装载一次：同一份 pack 还要用来装配 `[[external]]` 外部工具，
                // 再 load 一遍虽然不贵，但"prompt 里的领域"和"工具面的领域"
                // 万一是两份不同的文件（用户正在编辑），就会各说各话。
                let pack = load_domain_pack(&self.cfg);
                let sections = domain_sections(pack.as_ref(), root.as_deref());
                agent.set_prompt_sections(sections);
                if let Some(pack) = &pack {
                    // 领域私有本机程序 → 内核的 `use`。不走 bash：命令行拼接
                    // 会把参数里的 `&`、`|`、引号变成 shell 语法。
                    let rep = wpa_engine::install_external_use(&mut agent, &pack.dir, &pack.external);
                    for w in &rep.warnings {
                        tracing::warn!("外部工具：{w}");
                        push_trace(&self.window, &self.ui.traces, "gear", "外部工具", w.clone(), "warn");
                    }
                    if !rep.targets.is_empty() {
                        push_trace(
                            &self.window,
                            &self.ui.traces,
                            "tool",
                            "工具",
                            format!(
                                "`use` 可调用 {} 个外部工具：{}",
                                rep.targets.len(),
                                rep.targets.join("、")
                            ),
                            "ok",
                        );
                    }
                }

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
            .map(wpa_engine::DomainCardRow::from_row)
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

        // 任务板与记忆不再由宿主直读：它们的页由组件声明，数据在组件自己手里。
        // 宿主只负责把 `all_views()` 的声明渲染出来（见下面的 attach_pages）。

        // 技能：`<data>/skills/` 下的目录式技能包
        snap.skills = wpa_engine::skills::scan(&self.cfg.data_root());

        // 组件页是"活"的：每次重取声明（组件内部状态在回合中会变）。
        // 取失败（组件崩了）时保留上一次的 views：让页面继续显示最后已知状态，
        // 比整页消失更容易看出"是这个组件坏了"。
        if let Some(h) = &self.host {
            let fresh = h.all_views();
            if !fresh.is_empty() {
                self.views = fresh;
            }
        }
        // 选中态随快照走：页面内容按"选中了哪一条"现拼，前端只拿到成品。
        snap.sel = self.sel.clone();
        snap.attach_pages(&self.cfg, &self.views);
        // 未提交的输入盖回页面：换选中项、点「…」选路径都会重下页面，
        // 不盖回去的话用户刚敲的字会被"现值"冲掉。
        overlay_drafts(&mut snap.pages, &self.page_drafts);
        snap
    }

    /// 把快照灌进界面。一次全量替换：Slint 的 model 增量更新要逐条 diff，
    /// 十来个列表逐个 diff 的代码量远大于"重算一遍再整体下发"。
    fn apply_snapshot(&mut self) {
        let snap = self.snapshot();
        let cfg = self.cfg.clone();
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

            app.set_space_options(ModelRc::new(VecModel::from(
                snap.spaces
                    .iter()
                    .map(|s| s.name.clone().into())
                    .collect::<Vec<_>>(),
            )));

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
                    state: wpa_engine::skills::state_label(s).into(),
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
            app.set_model_options(ModelRc::new(VecModel::from(
                snap.models
                    .iter()
                    .map(|m| m.name.clone().into())
                    .collect::<Vec<_>>(),
            )));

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

    /// 草稿键：`<页 id>::<字段 key>`。
    ///
    /// 不带页前缀的话，任务板和记忆页的输入框都叫 `text`，切页就串了。
    fn draft_key(&self, key: &str) -> String {
        format!("{}::{}", self.page_id, key)
    }

    /// 动作 → 引擎路由 → 效果落地。
    ///
    /// **这里不实现任何业务**：语义全在 `wpa_engine::actions`，桌面端与终端端
    /// 共用同一份。这里只做"UI 层才能做的事"——弹提示、开对话框、调一次工具、
    /// 重下页面。动作名先过装配层白名单，`route` 再查一次：接线漏了要看得见
    /// （toast + 轨迹），而不是静默无反应。
    fn page_action(&mut self, action: &str, key: &str) {
        let page = self.page_id.clone();
        let cfg_path = self.cfg_path.clone();
        // 草稿要借出去再收回：`ActionCtx` 同时借用 `cfg` 与 `drafts`，都是 self 的字段。
        let mut drafts: std::collections::BTreeMap<String, String> =
            self.page_drafts.drain().collect();
        let mut sel = self.sel.clone();
        let out = {
            let mut ctx = wpa_engine::ActionCtx {
                cfg: &mut self.cfg,
                cfg_path: &cfg_path,
                ws: self.ws.as_ref(),
                page: &page,
                drafts: &mut drafts,
                sel: &mut sel,
            };
            wpa_engine::route(action, key, &mut ctx)
        };
        self.page_drafts = drafts.into_iter().collect();
        self.sel = sel;

        match out {
            Ok(effects) => self.apply_effects(effects),
            Err(wpa_engine::ActionError::Unknown(a)) => {
                push_trace(
                    &self.window,
                    &self.ui.traces,
                    "gear",
                    "动作",
                    format!("{a} 尚未接线"),
                    "warn",
                );
                toast(&self.window, format!("动作 {a} 尚未接线"));
            }
        }
    }

    /// 把引擎给出的效果逐条落地。顺序即语义：先提示，再动作，最后刷新。
    fn apply_effects(&mut self, effects: Vec<wpa_engine::Effect>) {
        use wpa_engine::{Effect, Reload, SessionCmd};
        for e in effects {
            match e {
                Effect::Say(msg) => toast(&self.window, msg),
                Effect::Tool { name, args } => self.tool_call(&name, args),
                Effect::Open(dir) => open_in_explorer(&dir, &self.window),
                Effect::PickFile {
                    action,
                    title,
                    filter,
                } => {
                    if let Some(path) = crate::native_dialog::pick_file(&title, filter.as_deref()) {
                        // 选完以路径为 key 再走同一条动作：两段式，前端不解析路径。
                        self.page_action(&action, &path);
                    }
                }
                Effect::PickDir { action, title } => {
                    if let Some(path) = crate::native_dialog::pick_dir(&title) {
                        self.page_action(&action, &path);
                    }
                }
                Effect::Reload(Reload::None) => {}
                Effect::Reload(Reload::Snapshot) => self.apply_snapshot(),
                Effect::Reload(Reload::Rebuild) => self.rebuild(),
                Effect::Session(cmd) => match cmd {
                    SessionCmd::New => self.handle(Cmd::NewSession),
                    SessionCmd::Open(id) => self.handle(Cmd::SessionOpen(id)),
                    SessionCmd::Delete(id) => self.handle(Cmd::SessionDelete(id)),
                    SessionCmd::Export(id) => self.handle(Cmd::SessionExport(id)),
                    SessionCmd::Preview(id) => self.handle(Cmd::SessionView(id)),
                },
                Effect::TestModel(name) => self.handle(Cmd::TestModel(name)),
                Effect::ResetBreaker(id) => match self.host.as_ref() {
                    Some(h) => {
                        let had = h.reset_breaker(&id);
                        toast(
                            &self.window,
                            if had {
                                format!("组件 {id} 的熔断已复位")
                            } else {
                                format!("组件 {id} 当前没有熔断记录")
                            },
                        );
                    }
                    None => toast(&self.window, "组件宿主未装载"),
                },
            }
        }
    }

    fn handle(&mut self, cmd: Cmd) {
        match cmd {
            Cmd::Send(text) => self.send_turn(text),
            Cmd::NewSession => {
                self.cur_session = format!("s{}", wpa_engine::actions::now_ms());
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
                let k = self.draft_key(&key);
                self.page_drafts.insert(k, value);
            }
            Cmd::PageSubmit(action) => self.page_action(&action, ""),
            Cmd::PagePick { key, path } => {
                let k = self.draft_key(&key);
                self.page_drafts.insert(k, path);
                self.apply_snapshot();
            }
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
            Cmd::SwitchSpace(name) => self.switch_space(&name),
            Cmd::CreateSpace { name, note } => self.create_space(&name, &note),
            Cmd::RemoveSpace(name) => self.remove_space(&name),
            // 选目录只影响表单草稿；这里重下一遍页面让新路径显示出来。
            Cmd::SpacePick(_) => self.apply_snapshot(),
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
            // 旧能力页的 `(id, op)` 协议：组概念已删除，能对上组件语义的三种操作
            // 直接落到组件管理上，其余（组/换组）明确说明为什么不再支持。
            // 能力页本身在下一轮改成组件管理页，这条兼容路径届时一并删除。
            Cmd::RegOp { id, op } => match op.as_str() {
                "enable" => self.page_action("components.enable", &id),
                "disable" => self.page_action("components.disable", &id),
                "uninstall" => self.page_action("components.uninstall", &id),
                "install" => toast(&self.window, "安装请用组件页的「安装」按钮选择 .wasm"),
                other => toast(
                    &self.window,
                    format!("「{other}」是旧注册表时代的组操作，已取消：一个 .wasm 就是一个组件"),
                ),
            },
            Cmd::ResetGroupBreakers(id) => match self.host.as_ref() {
                Some(h) => {
                    let had = h.reset_breaker(&id);
                    toast(
                        &self.window,
                        if had {
                            format!("组件 {id} 的熔断已复位")
                        } else {
                            format!("组件 {id} 当前没有熔断记录")
                        },
                    );
                }
                None => toast(&self.window, "组件宿主未装载"),
            },
            Cmd::SwitchDomain(id) => {
                // 界面下拉给的是显示名，表格行给的是 id：两种都收，统一归一成 id。
                let root = self.cfg.domains_root();
                let rows = wpa_engine::domain::list(&root, &self.cfg.domain.active);
                let id = rows
                    .iter()
                    .find(|r| r.id == id)
                    .or_else(|| rows.iter().find(|r| r.name == id))
                    .map(|r| r.id.clone())
                    .unwrap_or(id);
                self.cfg.domain.active = id.clone();
                self.save_config_quiet();
                self.rebuild();
                toast(&self.window, format!("已切换到领域：{id}"));
            }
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
            Cmd::OpenSkillsDir => {
                let dir = self.cfg.data_root().join("skills");
                open_in_explorer(&dir, &self.window);
            }
            Cmd::OpenPluginsDir => {
                let dir = self.cfg.components_root();
                open_in_explorer(&dir, &self.window);
            }
            Cmd::SkillPick(name) => self.describe_skill(&name),
            // 旧技能页的四个按钮：语义都在引擎，这里只把 (name, op) 翻译成动作名。
            Cmd::SkillOp { name, op } => match op.as_str() {
                "enable" | "disable" => self.page_action("skill.toggle", &name),
                "uninstall" | "remove" => self.page_action("skill.remove", &name),
                "install" => toast(&self.window, "用「导入技能包」选择 zip / md / 目录"),
                other => toast(&self.window, format!("未知技能操作：{other}")),
            },
            Cmd::SkillRemove { name } => self.page_action("skill.remove", &name),
            Cmd::SkillImport { path } => self.page_action("skill.import", &path),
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
        // 每回合重读领域：prompt 段与外部工具都按当前 `domain.toml` 重建，
        // 改完下一轮生效，不用重启。
        let pack = load_domain_pack(&self.cfg);
        let sections = domain_sections(pack.as_ref(), root.as_deref());

        push_msg(&self.window, &self.ui.messages, "user", text.clone());
        set_busy(&self.window, true);

        let out = {
            let agent = self.agent.as_mut().expect("checked above");
            agent.set_prompt_sections(sections);
            if let Some(pack) = &pack {
                let rep = wpa_engine::install_external_use(agent, &pack.dir, &pack.external);
                for w in &rep.warnings {
                    tracing::warn!("外部工具：{w}");
                }
            }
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
                        self.cur_session = format!("s{}", wpa_engine::actions::now_ms());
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

    // -----------------------------------------------------------------------
    // 领域 / 技能 / 模型
    // -----------------------------------------------------------------------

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
        let skills = wpa_engine::skills::scan(&self.cfg.data_root());
        let Some(s) = skills.into_iter().find(|s| s.name == name) else {
            toast(&self.window, format!("找不到技能 {name}"));
            return;
        };
        let (n, v, st, tr, d, ch, inst, en, br) = (
            s.name.clone(),
            s.version.clone(),
            wpa_engine::skills::state_label(&s),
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

    fn save_config_quiet(&self) {
        if let Err(e) = self.cfg.save(&self.cfg_path) {
            toast(&self.window, format!("配置写盘失败：{e}"));
        }
    }
}

// ---------------------------------------------------------------------------
// 纯函数辅助
// ---------------------------------------------------------------------------

/// 毫秒时间戳 → `YYYY-MM-DD HH:MM`（按 UTC 显示，够看"最近谁改过"）。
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


/// 领域说明书三段 + AGENTS.md 拼成的提示词段。
/// 当前领域的完整包。`None` = 没有可读的 `domain.toml`（纯内置工具形态合法）。
///
/// 单独抽一个函数而不是在调用点 `load().ok()`：`ensure_agent` 里既要用它生成
/// prompt 段，又要用它装外部工具，两处必须拿到同一份。
fn load_domain_pack(cfg: &AppConfig) -> Option<wpa_engine::domain::DomainPack> {
    match wpa_engine::domain::load(&cfg.active_domain_dir()) {
        Ok(p) => Some(p),
        Err(e) => {
            tracing::warn!("领域装载失败：{e}");
            None
        }
    }
}

fn domain_sections(
    pack: Option<&wpa_engine::domain::DomainPack>,
    root: Option<&Path>,
) -> Vec<String> {
    let mut sections: Vec<String> = Vec::new();
    if let Some(pack) = pack {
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

/// 把未提交的草稿盖回页面声明。
///
/// 页面内容是 Rust 侧现拼的，重下（换选中项、选完路径）就会回到"已保存的值"。
/// 草稿是唯一的用户输入真相，所以重下时必须盖一遍。
fn overlay_drafts(
    pages: &mut [wpa_ui_model::PageSpec],
    drafts: &std::collections::HashMap<String, String>,
) {
    for p in pages.iter_mut() {
        for b in p.blocks.iter_mut() {
            if let wpa_ui_model::Block::Form { fields, .. } = b {
                for f in fields.iter_mut() {
                    if let Some(v) = drafts.get(&format!("{}::{}", p.id, f.key)) {
                        f.value = v.clone();
                    }
                }
            }
        }
    }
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
