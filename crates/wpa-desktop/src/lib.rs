//! windpencilagent 桌面端（Slint）：UI 线程只做渲染，引擎在独立线程（见 `engine_thread`）。

pub mod clipboard;
pub mod engine_thread;
pub mod native_dialog;
/// `PageSpec` → Slint 渲染结构体（唯一转换点）。
pub mod render;

use std::path::PathBuf;

use slint::{ComponentHandle, Model};

use engine_thread::Cmd;

slint::include_modules!();

/// 启动桌面应用（阻塞至窗口关闭）。
///
/// 在**专用大栈线程**里跑，而不是直接用 main 线程：Slint 构建组件树是递归的，
/// 十个页面 + 50 个 kit 组件 + 弹层让递归深度不小，Windows 默认 1MB 主线程栈
/// 在 debug 构建下会直接 `has overflowed its stack`（release 帧更小才侥幸不炸）。
/// 给 32MB 栈后 debug/release 都能稳定启动，也给后续加页面留了余量。
pub fn run(config_path: PathBuf) -> anyhow::Result<()> {
    let worker = std::thread::Builder::new()
        .name("wpa-desktop".into())
        .stack_size(32 * 1024 * 1024)
        .spawn(move || run_inner(config_path))?;
    match worker.join() {
        Ok(res) => res,
        Err(_) => Err(anyhow::anyhow!("UI 线程异常退出")),
    }
}

/// 按配置恢复窗口尺寸。
///
/// 只在启动时设一次：`set_size` 是命令式的，不会把布局绑死（不像 `.slint` 里的
/// `width:` 绑定），所以之后最大化/拖拽都能正常跟随。
fn restore_window(app: &AppWindow, cfg: &wpa_engine::AppConfig) {
    let (w, h) = (cfg.app.window_w, cfg.app.window_h);
    // 过小的值多半是配置写坏/首次默认被清空，直接用 .slint 的 preferred-* 兜底
    if w >= 400.0 && h >= 300.0 {
        app.window().set_size(slint::LogicalSize::new(w, h));
    }
}

/// 退出时把实际窗口尺寸写回配置（`remember_window` 关闭则不动）。
///
/// 注意：最大化状态下退出，存下来的是最大化后的尺寸，下次启动是"同样大的普通窗口"
/// 而不是"最大化状态"。Slint 没有跨平台的窗口状态查询，这里不假装能记住。
fn save_window(app: &AppWindow, config_path: &std::path::Path) {
    let Ok(mut cfg) = wpa_engine::AppConfig::load(config_path) else {
        return;
    };
    if !cfg.app.remember_window {
        return;
    }
    let win = app.window();
    let size = win.size();
    let scale = if win.scale_factor() > 0.0 { win.scale_factor() } else { 1.0 };
    let (w, h) = (size.width as f32 / scale, size.height as f32 / scale);
    if w < 400.0 || h < 300.0 {
        return; // 窗口被隐藏/销毁后读到 0，别把有效值覆盖成垃圾
    }
    cfg.app.window_w = w.round();
    cfg.app.window_h = h.round();
    if let Err(e) = cfg.commit(config_path, &[wpa_engine::ConfigSection::App]) {
        tracing::warn!(error = %e, "窗口尺寸写回失败");
    }
}

fn run_inner(config_path: PathBuf) -> anyhow::Result<()> {
    let app = AppWindow::new()?;
    if let Ok(cfg) = wpa_engine::AppConfig::load(&config_path) {
        restore_window(&app, &cfg);
    }
    let handle = engine_thread::spawn(config_path.clone(), app.as_weak());

    // 发送消息
    {
        let h = handle.tx.clone();
        app.on_send(move |text| {
            let _ = h.send(Cmd::Send(text.to_string()));
        });
    }
    // 停止生成：直接置位共享取消令牌，不经过命令队列
    // （引擎线程正被 block_on(turn) 占住，Cmd::Stop 入队也要等 turn 结束才被处理）。
    {
        let c = handle.cancel.clone();
        app.on_stop_requested(move || {
            c.store(true, std::sync::atomic::Ordering::Relaxed);
        });
    }
    // 新会话
    {
        let h = handle.tx.clone();
        app.on_new_session(move || {
            let _ = h.send(Cmd::NewSession);
        });
    }
    // 审批裁决（同时关闭浮层）
    {
        // 裁决器捕获审批槽：choice 原值透传给桥，三档（拒绝 / 只放行一次 /
        // 本会话都允许）都在槽里落到 `ApprovalChoice`。
        // 之前只传 `choice != 0`，'本会话都允许'就被压成了'放行一次'。
        let approve = handle.approver();
        let cmd = handle.tx.clone();
        let weak = app.as_weak();
        // choice: 0=拒绝 1=本次放行 2=本轮会话生效 3=加入空间授权白名单
        app.on_approve(move |choice| {
            approve(choice);
            if choice == 3 {
                let args = weak
                    .upgrade()
                    .map(|a| a.get_approval_args().to_string())
                    .unwrap_or_default();
                let _ = cmd.send(Cmd::ApprovalGrantSpace(args));
            }
            if let Some(app) = weak.upgrade() {
                app.set_approval_open(false);
            }
        });
    }
    // 空间
    {
        let h = handle.tx.clone();
        app.on_space_switch(move |name| {
            let _ = h.send(Cmd::SwitchSpace(name.to_string()));
        });
    }
    {
        let h = handle.tx.clone();
        app.on_space_create(move |name, note| {
            let _ = h.send(Cmd::CreateSpace {
                name: name.to_string(),
                note: note.to_string(),
            });
        });
    }
    {
        let h = handle.tx.clone();
        app.on_space_remove(move |name| {
            let _ = h.send(Cmd::RemoveSpace(name.to_string()));
        });
    }
    // 模型
    {
        let h = handle.tx.clone();
        app.on_model_use(move |name| {
            let _ = h.send(Cmd::UseModel(name.to_string()));
        });
    }
    {
        let h = handle.tx.clone();
        app.on_model_test(move |name| {
            let _ = h.send(Cmd::TestModel(name.to_string()));
        });
    }
    // 记忆
    {
        let h = handle.tx.clone();
        app.on_memory_load(move |date| {
            let _ = h.send(Cmd::LoadMemory(date.to_string()));
        });
    }
    {
        let h = handle.tx.clone();
        app.on_memory_append(move |text| {
            let _ = h.send(Cmd::AppendDaily(text.to_string()));
        });
    }
    // 外观（先本地生效，再落盘）
    {
        let h = handle.tx.clone();
        let weak = app.as_weak();
        app.on_theme_change(move |dark| {
            if let Some(app) = weak.upgrade() {
                app.set_is_dark(dark);
            }
            let _ = h.send(Cmd::SetTheme(dark));
        });
    }
    {
        let h = handle.tx.clone();
        let weak = app.as_weak();
        app.on_font_change(move |size| {
            if let Some(app) = weak.upgrade() {
                app.set_font_size(size);
            }
            let _ = h.send(Cmd::SetFont(size.max(10) as u32));
        });
    }
    // 打开配置文件 / 工具冒烟 / 刷新
    {
        let h = handle.tx.clone();
        app.on_scope_save(move |text| {
            let rules: Vec<String> = text.lines().map(|l| l.to_string()).collect();
            let _ = h.send(Cmd::SetScope(rules));
        });
    }
    // 内置能力配置卡片：按钮/开关即时落盘（无效值会被引擎拒绝并在提示条说明原因）
    {
        let h = handle.tx.clone();
        app.on_cfg_edit(move |key, value| {
            let _ = h.send(Cmd::SetField {
                key: key.to_string(),
                value: value.to_string(),
            });
        });
    }
    // 文本/列表逐字草稿：只进内存，点「保存配置」统一落盘
    {
        let h = handle.tx.clone();
        app.on_cfg_draft(move |key, value| {
            let _ = h.send(Cmd::DraftField {
                key: key.to_string(),
                value: value.to_string(),
            });
        });
    }
    {
        let h = handle.tx.clone();
        app.on_cfg_save(move || {
            let _ = h.send(Cmd::SaveConfig);
        });
    }
    {
        let h = handle.tx.clone();
        app.on_open_config(move || {
            let _ = h.send(Cmd::OpenConfig);
        });
    }
    {
        let h = handle.tx.clone();
        app.on_tool_test(move |name| {
            let _ = h.send(Cmd::ToolTest(name.to_string()));
        });
    }
    {
        let h = handle.tx.clone();
        app.on_refresh(move || {
            let _ = h.send(Cmd::Refresh);
        });
    }
    // 能力页选中条目：交回引擎查详情
    {
        let h = handle.tx.clone();
        app.on_ability_pick(move |n| {
            let _ = h.send(Cmd::PickTool(n.to_string()));
        });
    }
    // 模型档案编辑（P0-6）
    {
        let h = handle.tx.clone();
        app.on_model_new(move || {
            let _ = h.send(Cmd::NewModel);
        });
    }
    {
        let h = handle.tx.clone();
        app.on_model_edit(move |n| {
            let _ = h.send(Cmd::EditModel(n.to_string()));
        });
    }
    {
        let h = handle.tx.clone();
        app.on_model_delete(move |n| {
            let _ = h.send(Cmd::DeleteModel(n.to_string()));
        });
    }
    {
        let h = handle.tx.clone();
        let weak = app.as_weak();
        app.on_model_save(move || {
            let Some(app) = weak.upgrade() else { return };
            let _ = h.send(Cmd::SaveModel {
                name: app.get_md_name().to_string(),
                driver: app.get_md_driver().to_string(),
                base_url: app.get_md_url().to_string(),
                model: app.get_md_model().to_string(),
                api_key: app.get_md_key().to_string(),
                ctx: app.get_md_ctx().to_string(),
                tools_ok: app.get_md_tools(),
                vision: app.get_md_vision(),
                enabled: app.get_md_enabled(),
            });
        });
    }
    // 领域页组绑定
    {
        let h = handle.tx.clone();
        app.on_domain_pick(move |i| {
            let _ = h.send(Cmd::DomainPick(i as usize));
        });
    }
    {
        let h = handle.tx.clone();
        app.on_domain_toggle_group(move |g| {
            let _ = h.send(Cmd::DomainToggleGroup(g.to_string()));
        });
    }
    // 领域页：技能引用（点 chip 即写 domain.toml）
    {
        let h = handle.tx.clone();
        app.on_domain_toggle_skill(move |n| {
            let _ = h.send(Cmd::DomainToggleSkill(n.to_string()));
        });
    }
    // 能力页：技能包导入 / 删除 / 打开目录
    {
        let h = handle.tx.clone();
        app.on_skill_import(move || {
            let picked = crate::native_dialog::pick_file(
                "选择技能包（zip，内含 SKILL.md）",
                Some("技能包\0*.zip\0所有文件\0*.*\0\0"),
            );
            if let Some(path) = picked {
                let _ = h.send(Cmd::SkillImport { path });
            }
        });
    }
    {
        let h = handle.tx.clone();
        app.on_skill_remove(move |name| {
            let _ = h.send(Cmd::SkillRemove { name: name.to_string() });
        });
    }
    {
        let h = handle.tx.clone();
        app.on_skill_open_dir(move || {
            let _ = h.send(Cmd::OpenSkillsDir);
        });
    }
    // 技能页：选中 + 安装/卸载/启停
    {
        let h = handle.tx.clone();
        app.on_skill_pick(move |name| {
            let _ = h.send(Cmd::SkillPick(name.to_string()));
        });
    }
    {
        let h = handle.tx.clone();
        app.on_skill_op(move |name, op| {
            let _ = h.send(Cmd::SkillOp {
                name: name.to_string(),
                op: op.to_string(),
            });
        });
    }
    {
        let h = handle.tx.clone();
        app.on_open_gen_spec(move || {
            let _ = h.send(Cmd::OpenGenSpec);
        });
    }
    {
        let h = handle.tx.clone();
        app.on_domain_save_groups(move || {
            let _ = h.send(Cmd::DomainSaveGroups);
        });
    }
    // 能力页注册表操作（启用/禁用/安装/卸载 → 写 registry.toml + 重新装配）
    {
        let h = handle.tx.clone();
        app.on_reg_op(move |id, what| {
            let _ = h.send(Cmd::RegOp {
                id: id.to_string(),
                op: what.to_string(),
            });
        });
        // 组管理页「复位熔断」：复位该组所有插件并重载工具面
        let h2 = handle.tx.clone();
        app.on_group_reset(move |id| {
            let _ = h2.send(Cmd::ResetGroupBreakers(id.to_string()));
        });
    }
    // 切换领域（写配置 + 重新装配）
    {
        let h = handle.tx.clone();
        app.on_domain_switch(move |id| {
            let _ = h.send(Cmd::SwitchDomain(id.to_string()));
        });
    }
    // 重新装配（装了新包 / 手工改了清单后重读）
    {
        let h = handle.tx.clone();
        app.on_tree_reload(move || {
            let _ = h.send(Cmd::ReloadTree);
        });
    }
    // 组管理：主动扫描发现（自举 → 扫描 → 对账 → 落盘 → 重新装配）
    {
        let h = handle.tx.clone();
        app.on_scan_plugins(move || {
            let _ = h.send(Cmd::ScanPlugins);
        });
    }
    // 组管理：在资源管理器里打开插件目录
    {
        let h = handle.tx.clone();
        app.on_open_plugins_dir(move || {
            let _ = h.send(Cmd::OpenPluginsDir);
        });
    }

    // ---- 本轮 20 条改动新增回调 ----
    // 对话页：选择器 + 复制
    {
        let h = handle.tx.clone();
        app.on_space_select(move |name| { let _ = h.send(Cmd::SwitchSpace(name.to_string())); });
    }
    {
        let h = handle.tx.clone();
        let weak = app.as_weak();
        app.on_domain_select(move |name| {
            // 下拉给的是领域显示名，按名字从界面持有的 domains 里查 id 再切
            let id = weak.upgrade()
                .and_then(|a| {
                    let model = a.get_domains();
                    (0..model.row_count())
                        .filter_map(|i| model.row_data(i))
                        .find(|d| d.name == name)
                        .map(|d| d.id.to_string())
                })
                .unwrap_or_else(|| name.to_string());
            let _ = h.send(Cmd::SwitchDomain(id));
        });
    }
    {
        let h = handle.tx.clone();
        app.on_model_select(move |name| { let _ = h.send(Cmd::UseModel(name.to_string())); });
    }
    {
        let h = handle.tx.clone();
        app.on_copy_message(move |text| { let _ = h.send(Cmd::CopyMessage(text.to_string())); });
    }
    // 任务看板
    {
        let h = handle.tx.clone();
        app.on_task_add(move |t| { let _ = h.send(Cmd::TaskAdd(t.to_string())); });
    }
    {
        let h = handle.tx.clone();
        app.on_task_move(move |id, col| { let _ = h.send(Cmd::TaskMove { id: id.to_string(), col }); });
    }
    {
        let h = handle.tx.clone();
        app.on_task_delete(move |id| { let _ = h.send(Cmd::TaskDelete(id.to_string())); });
    }
    // 空间编辑 + 目录浏览
    {
        let h = handle.tx.clone();
        let weak = app.as_weak();
        app.on_space_save(move |name| {
            let Some(a) = weak.upgrade() else { return };
            let _ = h.send(Cmd::SpaceSave {
                name: name.to_string(),
                cwd: a.get_edit_cwd().to_string(),
                whitelist: a.get_edit_whitelist().to_string(),
                permission: a.get_edit_permission().to_string(),
                sandbox: a.get_edit_sandbox().to_string(),
                high_risk: a.get_edit_high_risk().to_string(),
            });
        });
    }
    {
        let weak = app.as_weak();
        app.on_pick_dir(move |key| {
            let Some(p) = native_dialog::pick_dir("选择目录") else { return };
            if let Some(a) = weak.upgrade() {
                if key == "space-cwd" {
                    a.set_edit_cwd(p.into());
                }
            }
        });
    }
    // 空间工具组勾选（按组授权）
    {
        let h = handle.tx.clone();
        app.on_space_pick(move |name| { let _ = h.send(Cmd::SpacePick(name.to_string())); });
    }
    {
        let h = handle.tx.clone();
        app.on_space_group_toggle(move |id| { let _ = h.send(Cmd::SpaceToggleGroup(id.to_string())); });
    }
    // 工作区：打开目录 / 初始化骨架
    {
        let h = handle.tx.clone();
        app.on_open_workspace_dir(move |name| { let _ = h.send(Cmd::OpenSpaceDir(name.to_string())); });
    }
    {
        let h = handle.tx.clone();
        app.on_init_workspace_dir(move |name| { let _ = h.send(Cmd::InitSpaceDir(name.to_string())); });
    }
    // 会话管理
    {
        let h = handle.tx.clone();
        app.on_session_list(move |filter| { let _ = h.send(Cmd::SessionList(filter.to_string())); });
    }
    {
        let h = handle.tx.clone();
        app.on_session_open(move |id| { let _ = h.send(Cmd::SessionOpen(id.to_string())); });
    }
    // 会话预览：只读拉取消息，不动当前对话
    {
        let h = handle.tx.clone();
        app.on_preview_session(move |id| { let _ = h.send(Cmd::SessionView(id.to_string())); });
    }
    {
        let h = handle.tx.clone();
        app.on_session_delete(move |id| { let _ = h.send(Cmd::SessionDelete(id.to_string())); });
    }
    {
        let h = handle.tx.clone();
        app.on_session_export(move |id| { let _ = h.send(Cmd::SessionExport(id.to_string())); });
    }
    {
        let h = handle.tx.clone();
        app.on_session_recall(move |id| { let _ = h.send(Cmd::SessionRecall(id.to_string())); });
    }
    // 领域 CRUD + 文件编辑
    {
        let h = handle.tx.clone();
        app.on_domain_create(move |id, name| { let _ = h.send(Cmd::DomainCreate { id: id.to_string(), name: name.to_string() }); });
    }
    {
        let h = handle.tx.clone();
        app.on_domain_remove(move |id| { let _ = h.send(Cmd::DomainRemove(id.to_string())); });
    }
    // 领域说明书三段一起保存
    {
        let h = handle.tx.clone();
        app.on_dom_save_all(move |id, persona, workflow, constraints| {
            let _ = h.send(Cmd::DomainSaveAll {
                id: id.to_string(),
                persona: persona.to_string(),
                workflow: workflow.to_string(),
                constraints: constraints.to_string(),
            });
        });
    }
    // 知识库整表编辑：加一行 / 删一行 / 保存全部。
    // Slint 侧有这三个 callback 并已转发到主窗口，但这里必须再接一次 on_* 绑定，
    // 否则按钮点了只是调一个空回调——消息永远发不到引擎线程。
    {
        let h = handle.tx.clone();
        app.on_kb_add_row(move || { let _ = h.send(Cmd::DomainKbAddRow); });
    }
    {
        let h = handle.tx.clone();
        app.on_kb_remove_row(move |i| { let _ = h.send(Cmd::DomainKbRemoveRow(i as usize)); });
    }
    {
        let h = handle.tx.clone();
        app.on_kb_save(move |id| { let _ = h.send(Cmd::DomainKbSave(id.to_string())); });
    }
    // 领域私有外部工具：加 exe / 加声明式目录 / 移除
    //
    // 「加」要弹文件/目录选择器。选择器必须在 UI 线程弹（模态对话框属于窗口系统），
    // 而落盘在引擎线程。所以这里选完路径再发命令，使用说明从 UI 属性里取。
    {
        let h = handle.tx.clone();
        let weak = app.as_weak();
        app.on_ext_add_exe(move || {
            let Some(app) = weak.upgrade() else { return };
            let picked = crate::native_dialog::pick_file(
                "选择要登记的外部程序",
                Some("可执行文件\0*.exe\0所有文件\0*.*\0\0"),
            );
            let Some(path) = picked else { return };
            let usage = app.get_ext_usage().to_string();
            let _ = h.send(Cmd::DomainExtAdd {
                kind: "exe".to_string(),
                path,
                usage,
            });
        });
    }
    {
        let h = handle.tx.clone();
        let weak = app.as_weak();
        app.on_ext_add_dir(move || {
            let Some(app) = weak.upgrade() else { return };
            // 目录里要有 PnC.toml 才算声明式插件；选错由引擎报错并 toast
            let picked = crate::native_dialog::pick_dir("选择声明式插件目录（含 PnC.toml）");
            let Some(path) = picked else { return };
            let usage = app.get_ext_usage().to_string();
            let _ = h.send(Cmd::DomainExtAdd {
                kind: "declarative".to_string(),
                path,
                usage,
            });
        });
    }
    {
        let h = handle.tx.clone();
        app.on_ext_remove(move |i| {
            let _ = h.send(Cmd::DomainExtRemove(i as usize));
        });
    }
    // 领域概要保存：读 UI 里的当前文本（TextEdit 绑定在 root.dom-summary 上）
    {
        let h = handle.tx.clone();
        let weak = app.as_weak();
        app.on_save_summary(move |id, summary| {
            let text = weak
                .upgrade()
                .map(|a| a.get_dom_summary().to_string())
                .unwrap_or_else(|| summary.to_string());
            let _ = h.send(Cmd::DomainSummarySave { id: id.to_string(), summary: text });
        });
    }
    // 概要字数：Slint 的 string 没有 length，编辑/切领域时由 UI 线程算好下发
    {
        let weak = app.as_weak();
        app.on_summary_edited(move || {
            if let Some(a) = weak.upgrade() {
                let n = a.get_dom_summary().chars().count() as i32;
                a.set_dom_summary_len(n);
            }
        });
    }
    // AI 生成领域配置（用编辑框当前文本；空了才回落到已保存的概要）
    {
        let h = handle.tx.clone();
        let weak = app.as_weak();
        app.on_ai_generate(move |id| {
            let summary = weak
                .upgrade()
                .map(|a| a.get_dom_summary().to_string())
                .unwrap_or_default();
            let _ = h.send(Cmd::DomainAiGenerate { id: id.to_string(), summary });
        });
    }
    // 配置路径浏览（#13.1/#16）：UI 线程同步弹原生对话框，选到的路径走 SetField
    {
        let h = handle.tx.clone();
        app.on_pick_path(move |key, is_dir| {
            let title = format!("选择{}", if is_dir { "目录" } else { "文件" });
            let picked = if is_dir {
                native_dialog::pick_dir(&title)
            } else {
                // python/pip 选可执行文件；配置路径字段选目录
                native_dialog::pick_file(&title, Some("可执行文件\0*.exe\0所有文件\0*.*\0\0"))
            };
            if let Some(path) = picked {
                let _ = h.send(Cmd::SetFieldPath { key: key.to_string(), path });
            }
        });
    }
    // 通用渲染器：切页 / 点按钮 / 改字段 / 提交。
    //
    // 四个回调都不做业务判断：动作名原样转发，引擎线程按白名单路由。
    // 前端若自己去判断"这个按钮该删什么"，白名单就形同虚设。
    {
        let h = handle.tx.clone();
        app.on_page_show(move |id| {
            let _ = h.send(Cmd::ShowPage(id.to_string()));
        });
    }
    {
        let h = handle.tx.clone();
        app.on_page_action(move |action, key| {
            let _ = h.send(Cmd::PageAction {
                action: action.to_string(),
                key: key.to_string(),
            });
        });
    }
    {
        let h = handle.tx.clone();
        app.on_page_field(move |key, value| {
            let _ = h.send(Cmd::PageField {
                key: key.to_string(),
                value: value.to_string(),
            });
        });
    }
    {
        let h = handle.tx.clone();
        app.on_page_submit(move |action| {
            let _ = h.send(Cmd::PageSubmit(action.to_string()));
        });
    }
    // 关窗即退出：通知引擎线程收尾后 join，保证配置落盘
    {
        let h = handle.tx.clone();
        app.window().on_close_requested(move || {
            let _ = h.send(Cmd::Shutdown);
            slint::CloseRequestResponse::HideWindow
        });
    }

    app.run()?;
    // 先存窗口尺寸再 join：join 会触发引擎落盘配置，两边都写同一个文件，
    // 顺序错了会把刚存进去的尺寸又覆盖回旧值。
    save_window(&app, &config_path);
    handle.join();
    Ok(())
}
