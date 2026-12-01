//! 新内核桌面线程：`[engine].backend = "minimal"` 时跑的就是这里。
//!
//! ## 为什么是独立文件，而不是在 `engine_thread` 里写 if/else
//!
//! 旧内核的 `Engine` 把会话、基座、插件树、工作区注册表拧在一个 `Base` 上，
//! 67 处引用。新内核没有 `Base` 这个概念（组件替代插件树、Agent 替代 ChatSession）。
//! 硬塞进同一个结构，等于给两条链路做一个"什么都有、什么都半空"的联合体 ——
//! 每条链路都要防御另一条的 None。
//!
//! 所以边界划在**线程**这一层：谁起线程就选谁，`UiHandle`/`Cmd`/Slint 属性全部共用。
//! 好处是旧链路一行不改（它是产品当前唯一可运行链路），坏处是事件→界面的映射
//! 各写一份。这份重复是**有意保留的债**：`legacy` 下线时整个文件删除，不牵连别人。
//!
//! ## 与旧链路的能力差（本轮明确不做）
//!
//! 工作区页 / 树 / 插件 / 注册表页都依赖 `tree-core` / `plugin-host`，新内核没有
//! 对应实现。收到这些命令一律回一句"当前后端不支持"，**不静默丢弃** ——
//! 点了没反应比报错更难查。

use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::mpsc::Receiver;
use std::sync::Arc;
use std::time::Duration;

use slint::{ModelRc, VecModel};

use agent_core::CancelToken;
use wpa_core::events::AgentEvent;
use wpa_core::Agent;
use wpa_engine::config::{AppConfig, ConfigSection};
use wpa_engine::{
    ApprovalBridge, MinimalOpts, SessionMeta, SessionPersist,
};

use crate::engine_thread::{
    clip, finish_stream_msg, push_msg, push_trace, set_busy, toast, ui_set, Cmd, MinApproval,
    UiData,
};
use crate::AppWindow;

/// 会话 id：与旧链路（`base-store` 的会话 id）区分开。
///
/// 两边都写 `data/sessions`（D5：只换读写方不换文件），但**命名要能分辨**——
/// 混用同一个 id 会让"打开旧会话"读到另一条链路的快照格式，报错得莫名其妙。
const SESSION_ID: &str = "minimal-desktop";

struct Mini {
    rt: tokio::runtime::Runtime,
    cfg: AppConfig,
    cfg_path: PathBuf,
    window: slint::Weak<AppWindow>,
    ui: UiData,
    agent: Option<Agent>,
    persist: Option<SessionPersist>,
    /// 审批槽：UI 点「放行/拒绝」时按 id 回执。
    min_approval: MinApproval,
    cancel: CancelToken,
    tokens_in: u64,
    tokens_out: u64,
}

/// 线程入口。签名与 `engine_thread::run_engine` 对齐，便于在 `spawn` 里二选一。
pub fn run(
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

    // 配置读不出来就别装作能跑：直接提示并退出线程（UI 仍可用，能进配置页修）。
    let cfg = match AppConfig::load(&cfg_path) {
        Ok(c) => c,
        Err(e) => {
            toast(&window, format!("配置读取失败：{e}"));
            return Ok(());
        }
    };
    let errs = cfg.validate();
    if !errs.is_empty() {
        // 只提示不阻断：用户可能是"边改边用"，配置错不该让程序直接罢工。
        toast(&window, format!("配置有 {} 处问题：{}", errs.len(), errs[0]));
    }

    // 首屏外观
    {
        let dark = cfg.app.theme == "dark";
        let font = cfg.app.font_size as i32;
        let model = cfg.llm.model.clone();
        let backend = format!("minimal · {}", mode_label(&cfg));
        ui_set(&window, move |app| {
            app.set_is_dark(dark);
            app.set_font_size(font);
            app.set_model_name(model.into());
            // 状态栏直接写后端：用户在两条链路之间比对时，第一件想确认的就是"我在看哪条"。
            app.set_status_line(backend.into());
        });
    }

    let mut mini = Mini {
        rt,
        cfg,
        cfg_path,
        window: window.clone(),
        ui: UiData::new(),
        agent: None,
        persist: None,
        min_approval,
        cancel,
        tokens_in: 0,
        tokens_out: 0,
    };

    mini.ensure_agent();
    mini.refresh_stats(0);

    while let Ok(cmd) = rx.recv() {
        if matches!(cmd, Cmd::Shutdown) {
            break;
        }
        mini.handle(cmd);
    }

    // 退出前把最后一轮落盘：sled 是后台批量刷盘，不 flush 会丢最后一批。
    mini.save_session();
    Ok(())
}

fn mode_label(cfg: &AppConfig) -> String {
    let m = cfg.llm.model.trim();
    if m.is_empty() {
        "未配置模型".into()
    } else {
        m.to_string()
    }
}

impl Mini {
    /// 装配 Agent（幂等）。每次重建都新开一次审批桥，避免旧桥的会话白名单串到新会话。
    fn ensure_agent(&mut self) {
        if self.agent.is_some() {
            return;
        }

        let timeout = self.cfg.run.approval_timeout_secs.unwrap_or(300);
        let (bridge, req_rx) = ApprovalBridge::new(Duration::from_secs(timeout));
        self.spawn_approval_pump(bridge.clone(), req_rx);

        let root = self.workspace_root();
        let opts = MinimalOpts {
            workspace_root: Some(root.clone()),
            read_only: false,
            auto_approve: self.cfg.run.auto_approve,
            approval: Some(bridge),
            tool_filter: None,
            root_resolver: None,
        };

        let (agent, warnings) = match wpa_engine::minimal_agent(&self.cfg, opts) {
            Ok(v) => v,
            Err(e) => {
                toast(&self.window, format!("装配失败：{e}"));
                ui_set(&self.window, |app| app.set_degraded(true));
                return;
            }
        };
        // 组件装载告警等要露出来：静默的告警最后都变成"为什么这个工具没有"。
        for w in warnings.iter().take(3) {
            push_trace(&self.window, &self.ui.traces, "!", clip(w, 120), w.clone(), "detail");
        }

        let agent = agent
            .with_cancel_token(self.cancel.clone())
            .with_events(self.event_sink());
        let mut agent = agent;

        // 工作区根要落进历史，否则恢复后文件工具的根是空的（全部 fail-closed）。
        let meta = SessionMeta {
            workspace: self
                .cfg
                .data_root()
                .join("workspace")
                .display()
                .to_string(),
            profile: self.cfg.llm.model.clone(),
            cwd: root.display().to_string(),
        };
        match SessionPersist::open(&self.cfg.data_root(), SESSION_ID, meta) {
            Ok(p) => {
                // 恢复失败不算致命：新会话照常能聊，但不能静默——
                // 用户会以为"上次的对话丢了"，其实是格式不兼容。
                match p.restore(&mut agent) {
                    Ok(true) => push_trace(
                        &self.window,
                        &self.ui.traces,
                        "↺",
                        format!("已恢复 {} 条历史", agent.history().len()),
                        String::new(),
                        "detail",
                    ),
                    Ok(false) => {}
                    Err(e) => toast(&self.window, format!("会话恢复失败（按新会话开始）：{e}")),
                }
                self.persist = Some(p);
            }
            Err(e) => {
                toast(&self.window, format!("会话不会保存：{e}"));
                self.persist = None;
            }
        }

        self.agent = Some(agent);
        ui_set(&self.window, |app| app.set_degraded(false));
    }

    /// 审批请求泵：独立线程收卡片。
    ///
    /// 为什么不能用主循环收：`turn` 是 `block_on`，整轮占着引擎线程；
    /// 审批请求恰恰发生在 turn **内部**，主循环那时根本没在跑。
    fn spawn_approval_pump(
        &self,
        bridge: Arc<ApprovalBridge>,
        mut req_rx: tokio::sync::mpsc::UnboundedReceiver<wpa_engine::PendingApproval>,
    ) {
        let win = self.window.clone();
        let slot = self.min_approval.clone();
        let b = bridge.clone();
        std::thread::Builder::new()
            .name("wpa-approval".into())
            .spawn(move || {
                // `blocking_recv` 是给"非 async 线程"用的接收：这里正好是 std 线程。
                while let Some(p) = req_rx.blocking_recv() {
                    if let Ok(mut s) = slot.lock() {
                        *s = Some((p.id, b.clone()));
                    }
                    let tool = p.tool.clone();
                    let risk = p.risk.clone();
                    let args = clip(&p.args, 600);
                    ui_set(&win, move |app| {
                        app.set_approval_tool(tool.into());
                        app.set_approval_risk(risk.into());
                        app.set_approval_args(args.into());
                        app.set_approval_open(true);
                    });
                }
            })
            .ok();
    }

    /// 工作区根：优先活动空间，其次空间目录，最后退到 `<data>/workspace`。
    ///
    /// 不能直接用 `current_dir()`：桌面端双击启动的 cwd 是 exe 所在目录，
    /// 文件工具会把整个程序目录当成工作区——那是最危险的一种"看起来能用"。
    fn workspace_root(&self) -> PathBuf {
        if let Ok(reg) = workspace_core::WorkspaceRegistry::open(self.cfg.workspaces_root()) {
            if let Some(w) = reg.active() {
                let cwd = w.cwd.trim();
                if !cwd.is_empty() {
                    return PathBuf::from(cwd);
                }
                return reg.workspace_dir(&w.name);
            }
        }
        let fallback = self.cfg.data_root().join("workspace");
        let _ = std::fs::create_dir_all(&fallback);
        fallback
    }

    /// `AgentEvent` → 界面。与旧链路的 `ChatEvent` 分支一一对应，字段名不同而已。
    fn event_sink(&self) -> wpa_core::events::EventSink {
        let window = self.window.clone();
        let traces = self.ui.traces.clone();
        let messages = self.ui.messages.clone();
        let stream_idx = self.ui.stream_idx.clone();
        let stream_last = self.ui.stream_last.clone();

        Arc::new(move |ev: &AgentEvent| {
            match ev {
                AgentEvent::AssistantDelta { delta, .. } => {
                    // 节流：Slint 每次 set_messages 都是全量替换，逐 token 刷会明显卡。
                    {
                        let mut last = match stream_last.lock() {
                            Ok(g) => g,
                            Err(p) => p.into_inner(),
                        };
                        if last.elapsed() < Duration::from_millis(50) {
                            return;
                        }
                        *last = std::time::Instant::now();
                    }
                    let data = {
                        let mut v = match messages.lock() {
                            Ok(g) => g,
                            Err(p) => p.into_inner(),
                        };
                        let idx = match *stream_idx.lock().unwrap_or_else(|p| p.into_inner()) {
                            Some(i) if i < v.len() => i,
                            _ => {
                                v.push(crate::ChatMsg { role: "assistant".into(), text: "".into() });
                                let i = v.len() - 1;
                                if let Ok(mut g) = stream_idx.lock() {
                                    *g = Some(i);
                                }
                                i
                            }
                        };
                        v[idx].text = format!("{}{}", v[idx].text, delta).into();
                        v.clone()
                    };
                    let w = window.clone();
                    ui_set(&w, move |app| {
                        app.set_messages(ModelRc::new(VecModel::from(data)));
                    });
                }
                AgentEvent::Reasoning { text, .. } => {
                    push_trace(&window, &traces, "◆", clip(text, 120), text.clone(), "think");
                }
                AgentEvent::ToolStart { tool, args, risk, .. } => {
                    let title = format!("{tool} {} · {risk}", clip(args, 90));
                    push_trace(&window, &traces, "→", title, format!("{tool} {args}"), "run");
                }
                AgentEvent::ToolEnd { tool, ok, preview, duration_ms, .. } => {
                    let full = format!("{tool} {duration_ms}ms · {preview}");
                    push_trace(
                        &window,
                        &traces,
                        if *ok { "✓" } else { "✗" },
                        clip(&full, 80),
                        full,
                        if *ok { "ok" } else { "err" },
                    );
                }
                AgentEvent::Notice(s) => {
                    push_trace(&window, &traces, "…", clip(s, 120), s.clone(), "detail");
                }
                AgentEvent::Compacted { dropped, kept_messages, .. } => {
                    let s = format!("上下文压缩：累计折叠 {dropped} 组，保留 {kept_messages} 条");
                    push_trace(&window, &traces, "↯", clip(&s, 80), s, "detail");
                }
                // TurnStart / TurnEnd / AssistantText 由 `send` 统一收尾：
                // 最终文本要用它替换流式气泡，放在事件里做会和 `finish_stream_msg` 抢同一格。
                AgentEvent::TurnStart { .. }
                | AgentEvent::TurnEnd { .. }
                | AgentEvent::AssistantText { .. } => {}
            }
        })
    }

    fn handle(&mut self, cmd: Cmd) {
        match cmd {
            Cmd::Send(text) => self.send(text),
            Cmd::NewSession => {
                self.ensure_agent();
                // 清空历史 + 覆盖落盘。**不能只清内存**：下次启动 `restore` 会把
                // 刚清掉的历史原样读回来，用户会觉得"新会话按钮没生效"。
                if let Some(agent) = self.agent.as_mut() {
                    agent.restore_history(Vec::new(), 0);
                }
                self.save_session();
                self.tokens_in = 0;
                self.tokens_out = 0;
                if let Ok(mut v) = self.ui.messages.lock() {
                    v.clear();
                }
                if let Ok(mut v) = self.ui.traces.lock() {
                    v.clear();
                }
                ui_set(&self.window, |app| {
                    app.set_messages(ModelRc::new(VecModel::from(Vec::new())));
                    app.set_traces(ModelRc::new(VecModel::from(Vec::new())));
                });
                self.refresh_stats(0);
            }
            Cmd::SetTheme(dark) => {
                self.cfg.app.theme = if dark { "dark".into() } else { "light".into() };
                match self.cfg.commit(&self.cfg_path, &[ConfigSection::Theme]) {
                    Ok(cs) => {
                        ui_set(&self.window, move |app| app.set_is_dark(dark));
                        toast(&self.window, cs.describe());
                    }
                    Err(e) => toast(&self.window, format!("保存失败：{e}")),
                }
            }
            Cmd::SetFont(size) => {
                self.cfg.app.font_size = size;
                match self.cfg.commit(&self.cfg_path, &[ConfigSection::App]) {
                    Ok(cs) => toast(&self.window, cs.describe()),
                    Err(e) => toast(&self.window, format!("保存失败：{e}")),
                }
            }
            Cmd::Refresh => {
                self.refresh_stats(0);
                toast(&self.window, "已刷新");
            }
            Cmd::OpenConfig => {
                if !self.cfg_path.exists() {
                    let _ = std::fs::write(&self.cfg_path, wpa_engine::config::SAMPLE_CONFIG);
                }
                let p = self.cfg_path.display().to_string();
                toast(&self.window, format!("配置文件：{p}"));
            }
            // 配置必须能改：这是"能不能把 backend 改回 legacy"的唯一界面入口。
            // 三条命令（逐键草稿 / 单字段提交 / 统一保存）与旧链路同一套语义。
            Cmd::SetField { key, value } => self.set_field(&key, &value),
            // 文件/目录选择器选完走这条（路径比手输可靠，属于"能选择不手书"）。
            Cmd::SetFieldPath { key, path } => self.set_field(&key, &path),
            Cmd::DraftField { key, value } => {
                // 非法中间值（刚到 "-"）留在 UI 文本里，等保存时报错；这里不 toast。
                let _ = self.cfg.set_field(&key, &value);
                ui_set(&self.window, |app| {
                    app.set_cfg_note("● 有未保存的修改，点「保存配置」生效".into());
                });
            }
            Cmd::SaveConfig => {
                let errs = self.cfg.validate();
                if !errs.is_empty() {
                    toast(&self.window, format!("未保存：{}", errs.join("；")));
                    return;
                }
                match self.cfg.commit(&self.cfg_path, &ConfigSection::ALL) {
                    Ok(cs) => {
                        let note = cs.describe();
                        // 热域（模型/上下文/循环/授权）改动要重建 agent 才吃到新值；
                        // 冷域（含 engine.backend）提示重启——cs.describe() 已经写清了。
                        self.rebuild_agent();
                        ui_set(&self.window, move |app| app.set_cfg_note(note.clone().into()));
                        toast(&self.window, cs.describe());
                    }
                    Err(e) => toast(&self.window, format!("保存失败：{e}")),
                }
            }
            Cmd::SetScope(rules) => {
                let rules: Vec<String> = rules
                    .into_iter()
                    .map(|l| l.trim().to_string())
                    .filter(|l| !l.is_empty())
                    .collect();
                let notes = wpa_engine::scope_notes(&rules, &self.cfg.scope.denylist);
                self.cfg.scope.authorized = rules.clone();
                match self.cfg.commit(&self.cfg_path, &[ConfigSection::Scope]) {
                    Ok(_) => {
                        self.rebuild_agent();
                        let base = format!("授权范围已保存（{} 条），新会话生效", rules.len());
                        toast(
                            &self.window,
                            if notes.is_empty() {
                                base
                            } else {
                                format!("{base}，但有问题：{}", notes.join("；"))
                            },
                        );
                    }
                    Err(e) => toast(&self.window, format!("保存失败：{e}")),
                }
            }
            // 本会话放行：新内核的桥把它记在 `resolve(id, Session)` 里，
            // 而 UI 按钮只传 bool —— 所以这里明说，而不是假装成功。
            Cmd::ApprovalGrantSession(tool) => {
                toast(
                    &self.window,
                    format!("{tool}：新后端请在审批卡片上点「放行」；「本会话都允许」尚未接线"),
                );
            }
            // 其余命令都绑在旧链路的基座上（工作区 / 树 / 插件 / 注册表 / 扫描）。
            // 一律明说，不静默丢弃：点了没反应比报错更难查。
            other => {
                let name = cmd_name(&other);
                toast(
                    &self.window,
                    format!("「{name}」需要 legacy 后端：把 [engine].backend 改回 legacy 后重启"),
                );
            }
        }
    }

    /// 单字段提交：写入 → 只校验该字段 → 落盘 → 热更新该生效的部分。
    fn set_field(&mut self, key: &str, value: &str) {
        let old_theme = self.cfg.app.theme.clone();
        let old_font = self.cfg.app.font_size;
        let old_value = self.cfg.get_field(key).unwrap_or_default();
        if let Err(e) = self.cfg.set_field(key, value) {
            toast(&self.window, format!("{key} 写入失败：{e}"));
            return;
        }
        // 局部校验：只校验正在改的字段，否则"改字体"会被无关的坏条目挡住。
        let errs = self.cfg.validate_field(key);
        if !errs.is_empty() {
            let _ = self.cfg.set_field(key, &old_value);
            toast(&self.window, format!("未保存：{}", errs.join("；")));
            return;
        }
        let section = wpa_engine::field(key)
            .map(|f| f.section)
            .unwrap_or(ConfigSection::App);
        match self.cfg.commit(&self.cfg_path, &[section]) {
            Ok(cs) => {
                let theme_changed =
                    self.cfg.app.theme != old_theme || self.cfg.app.font_size != old_font;
                let dark = self.cfg.app.theme == "dark";
                let font = self.cfg.app.font_size as i32;
                if theme_changed {
                    ui_set(&self.window, move |app| {
                        app.set_is_dark(dark);
                        app.set_font_size(font);
                    });
                }
                // 热域改动重建 agent，让新值下一轮生效（模型/上下文/循环/授权都算）。
                if section.is_hot() && section != ConfigSection::Theme {
                    self.rebuild_agent();
                }
                toast(&self.window, cs.describe());
            }
            Err(e) => toast(&self.window, format!("保存失败：{e}")),
        }
    }

    /// 重建会话：先把历史落盘，丢掉 agent 与 sled 句柄，再按新配置装一个并恢复历史。
    ///
    /// 顺序不能反：先 drop 再 save 会把未落盘的最后一轮丢掉；
    /// 不 drop 旧 `SessionPersist` 就重开，同进程虽有路径缓存不会立刻报错，
    /// 但两个实例写同一个 key 是隐患。
    fn rebuild_agent(&mut self) {
        self.save_session();
        self.agent = None;
        self.persist = None;
        self.ensure_agent();
        self.refresh_stats(0);
    }

    fn send(&mut self, text: String) {
        let text = text.trim().to_string();
        if text.is_empty() {
            return;
        }
        self.cancel.store(false, Ordering::Relaxed);
        self.ensure_agent();
        // 先把根算出来再借 agent：`as_mut()` 的借用会一直持续到 turn 结束，
        // 期间再调 `&self` 方法就是"可变借用未释放又借不可变"。
        let root = self.workspace_root();
        let Some(agent) = self.agent.as_mut() else {
            toast(&self.window, "会话未就绪（装配失败，请看上方提示）");
            return;
        };

        if let Ok(mut g) = self.ui.stream_idx.lock() {
            *g = None;
        }
        push_msg(&self.window, &self.ui.messages, "user", text.clone());
        set_busy(&self.window, true);
        push_trace(
            &self.window,
            &self.ui.traces,
            "›",
            clip(&text, 100),
            text.clone(),
            "detail",
        );

        // 每回合重读 AGENTS.md：改完下一轮生效，不用重启。
        for w in wpa_engine::refresh_prompt_files(agent, Some(&root)) {
            push_trace(&self.window, &self.ui.traces, "!", clip(&w, 120), w, "err");
        }

        let started = std::time::Instant::now();
        let outcome = self.rt.block_on(agent.turn(&text));
        let elapsed = started.elapsed().as_millis() as u64;
        set_busy(&self.window, false);

        match outcome {
            Ok(out) => {
                let reply = if out.text.trim().is_empty() {
                    "（无输出）".to_string()
                } else {
                    out.text.clone()
                };
                finish_stream_msg(&self.window, &self.ui, "assistant", reply);
                self.tokens_in = self.tokens_in.saturating_add(out.usage.prompt_tokens as u64);
                self.tokens_out = self.tokens_out.saturating_add(out.usage.completion_tokens as u64);
                self.refresh_stats(elapsed);
                self.save_session();
            }
            Err(wpa_core::AgentError::Cancelled) => {
                // 用户主动停止不是失败：不写历史、不占轮次，气泡保持已生成的部分。
                finish_stream_msg(&self.window, &self.ui, "assistant", "（已停止生成）".into());
                toast(&self.window, "已停止生成");
            }
            Err(e) => {
                let msg = format!("本轮失败：{e}");
                finish_stream_msg(&self.window, &self.ui, "system", msg.clone());
                push_trace(&self.window, &self.ui.traces, "✗", clip(&msg, 120), msg, "err");
            }
        }
    }

    fn save_session(&mut self) {
        let (Some(p), Some(agent)) = (&mut self.persist, &self.agent) else {
            return;
        };
        if let Err(e) = p.save(agent) {
            toast(&self.window, format!("会话未保存：{e}"));
        }
    }

    /// 状态栏：上下文占用 + 累计用量 + 后端标识。
    fn refresh_stats(&self, elapsed_ms: u64) {
        let ctx = self
            .cfg
            .llm
            .active_profile()
            .and_then(|p| p.context_window)
            .unwrap_or(32_000)
            .max(1) as u64;
        let used = self.agent.as_ref().map(|a| a.context_tokens()).unwrap_or(0);
        let ratio = (used as f32 / ctx as f32).clamp(0.0, 1.0);
        let tin = self.tokens_in.min(i32::MAX as u64) as i32;
        let tout = self.tokens_out.min(i32::MAX as u64) as i32;
        let line = format!(
            "minimal · 上下文 {used} tok（估算）· 累计 ↑{tin} ↓{tout} · 最近一轮 {elapsed_ms} ms"
        );
        ui_set(&self.window, move |app| {
            app.set_ctx_ratio(ratio);
            app.set_ctx_used(used as i32);
            app.set_ctx_pct(ratio);
            app.set_tokens_in(tin);
            app.set_tokens_out(tout);
            app.set_status_line(line.into());
        });
    }
}

/// 命令名（给"不支持"提示用）。
///
/// 不实现 `Cmd: Debug` 的两处理由：`Cmd` 在旧链路里被大量构造，加 derive 要保证
/// 每个变体都能 Debug；这里只需要"给人看的名字"，逐个匹配反而更可控。
fn cmd_name(cmd: &Cmd) -> &'static str {
    match cmd {
        Cmd::SwitchSpace(_) => "切换空间",
        Cmd::CreateSpace { .. } => "新建空间",
        Cmd::RemoveSpace(_) => "删除空间",
        Cmd::UseModel(_) => "切换模型",
        Cmd::TestModel(_) => "测试模型",
        Cmd::LoadMemory(_) => "加载记忆",
        Cmd::AppendDaily(_) => "追加日志",
        Cmd::ToolTest(_) => "工具测试",
        Cmd::ReloadTree => "重新装配",
        Cmd::ScanPlugins => "扫描插件",
        Cmd::OpenPluginsDir => "打开插件目录",
        Cmd::OpenConfig => "打开配置",
        Cmd::SetScope(_) => "保存授权范围",
        Cmd::SetField { .. } => "保存配置项",
        Cmd::DraftField { .. } => "编辑配置项",
        Cmd::SaveConfig => "保存配置",
        Cmd::SpacePick(_) => "选择空间",
        Cmd::OpenSpaceDir(_) => "打开空间目录",
        Cmd::InitSpaceDir(_) => "初始化空间目录",
        Cmd::SpaceToggleGroup(_) => "切换空间工具组",
        Cmd::ApprovalGrantSession(_) => "审批加入会话",
        Cmd::ApprovalGrantSpace(_) => "审批加入空间",
        Cmd::PickTool(_) => "查看工具",
        Cmd::RegOp { .. } => "注册表操作",
        Cmd::DomainPick(_) => "选择领域",
        Cmd::DomainToggleGroup(_) => "切换领域工具组",
        Cmd::DomainToggleSkill(_) => "切换领域技能",
        Cmd::OpenSkillsDir => "打开技能目录",
        Cmd::ResetGroupBreakers(_) => "复位熔断",
        // 兜底：`Cmd` 是旧链路的命令全集，新增变体不该让这里编译不过。
        _ => "该操作",
    }
}
