//! 界面动作的**唯一**语义实现。
//!
//! ## 为什么在这里，而不是在各个前端
//!
//! 动作名是宿主资产（`pages::ACTIONS` 白名单），但"这个名字该干什么"原先只写在
//! `wpa-desktop::engine_thread::page_action` 里，终端端另写了一份、且只覆盖 5 个。
//! 结果是同一个按钮在两个前端里一个是真按钮、一个是"未实现"。
//!
//! 现在语义只在这里：前端拿到 [`Effect`] 后只做"UI 层能做的事"——
//! 弹提示、开对话框、执行一次工具调用、重下页面。前端不再判断"这个动作该删什么"，
//! 白名单也就不会形同虚设。
//!
//! ## 边界
//!
//! - 组件存储**不在这里读**：任务板/记忆的写操作一律转成工具调用（[`Effect::Tool`]），
//!   宿主不解析组件的数据格式；
//! - 落盘只写自己认识的文件：`config.toml` / `domain.toml` / 空间注册表 / 技能目录；
//! - 需要对话框或活体句柄（模型探测、熔断复位）的动作，转成对应 [`Effect`] 交前端。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use crate::components_admin;
use crate::config::AppConfig;
use crate::domain;
use crate::skills;
use crate::snapshot::PageSel;

/// 毫秒时间戳（回收站重名、临时目录命名共用）。
pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// 动作执行后前端要把数据刷到什么程度。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reload {
    /// 不用刷
    None,
    /// 重下页面快照（数据变了，装配没变）
    Snapshot,
    /// 重建装配（配置/组件/空间变了，工具面要重算）
    Rebuild,
}

/// 破坏性动作：执行前必须二次确认。
///
/// 判据是"点了就丢数据且不可逆"，不是"听起来危险"：
/// - 删除会话 / 领域目录 / 任务、删模型档案 —— 不可逆；
/// - 组件卸载与技能移除是**移入 `_removed`**（可逆），不算；
/// - 删知识库/扩展声明只是改 `domain.toml`（可重加），不算。
///
/// 放在引擎而不是前端：桌面端弹框、终端端提示"再按一次"，两边共用同一份判断。
pub fn is_destructive(action: &str) -> bool {
    matches!(
        action,
        "session.delete" | "domain.delete" | "space.delete" | "todo.remove" | "model.delete"
    )
}

/// 会话类动作：需要前端手里的活体 Agent，语义只做"转发"。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionCmd {
    New,
    Open(String),
    Delete(String),
    Export(String),
    Preview(String),
}

/// 一次动作产生的效果。前端按顺序处理即可。
#[derive(Debug, Clone, PartialEq)]
pub enum Effect {
    /// 提示一句话（桌面 toast / 终端状态行）
    Say(String),
    /// 调一次工具（组件写操作的唯一正路）
    Tool {
        name: String,
        args: serde_json::Value,
    },
    /// 用系统文件管理器打开目录
    Open(PathBuf),
    /// 弹文件选择器；选完以选中路径为 `key` 重新 dispatch `action`
    PickFile {
        action: String,
        title: String,
        filter: Option<String>,
    },
    /// 弹目录选择器；同上
    PickDir { action: String, title: String },
    /// 数据刷新程度
    Reload(Reload),
    /// 会话生命周期（前端执行）
    Session(SessionCmd),
    /// 真测一次模型档案的连通性（前端起线程，不阻塞 UI）
    TestModel(String),
    /// 复位某组件的熔断（前端持有宿主句柄）
    ResetBreaker(String),
}

/// 动作路由错误。**只有一种**：这个名字不属于宿主。
///
/// 业务性失败（参数没填、文件不存在）不是错误，而是 `Say`——用户看到的是
/// 一句人话，不是 `Err(...)` 的 Debug 输出。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ActionError {
    Unknown(String),
}

/// 动作执行所需的一切外部状态。
///
/// 全部是借用：前端自己的状态结构不变，只是把这几样借出来用一下。
pub struct ActionCtx<'a> {
    pub cfg: &'a mut AppConfig,
    pub cfg_path: &'a Path,
    /// 空间注册表；没打开时为 None（空间类动作会退化成一句提示）
    pub ws: Option<&'a workspace_core::WorkspaceRegistry>,
    /// 当前页 id（草稿按页隔离）
    pub page: &'a str,
    /// 未提交的表单草稿
    pub drafts: &'a mut BTreeMap<String, String>,
    /// 编辑型页面的选中项
    pub sel: &'a mut PageSel,
}

// ---------------------------------------------------------------------------
// 草稿辅助（与前端解耦：键就是 `<页 id>::<字段 key>`）
// ---------------------------------------------------------------------------

fn dk(page: &str, key: &str) -> String {
    format!("{page}::{key}")
}

fn take(ctx: &mut ActionCtx<'_>, key: &str) -> String {
    let k = dk(ctx.page, key);
    ctx.drafts.remove(&k).unwrap_or_default()
}

fn draft_or(ctx: &ActionCtx<'_>, key: &str, fallback: &str) -> String {
    ctx.drafts
        .get(&dk(ctx.page, key))
        .cloned()
        .unwrap_or_else(|| fallback.to_string())
}

fn has_prefix(ctx: &ActionCtx<'_>, prefix: &str) -> bool {
    let p = format!("{}::{prefix}", ctx.page);
    ctx.drafts.keys().any(|k| k.starts_with(&p))
}

/// 把 `prefix` 下被勾/取消的字段合到 `current` 上。
///
/// 为什么是"合"而不是"取全部勾选项"：没动过的字段不该因为前端没回传就当取消。
fn toggles(ctx: &ActionCtx<'_>, prefix: &str, current: &[String]) -> Vec<String> {
    let mut out: Vec<String> = current.to_vec();
    let p = format!("{}::{prefix}", ctx.page);
    for (k, v) in ctx.drafts.iter() {
        let Some(id) = k.strip_prefix(&p) else { continue };
        let on = v.trim() == "true";
        match (on, out.iter().position(|x| x == id)) {
            (true, None) => out.push(id.to_string()),
            (false, Some(i)) => {
                out.remove(i);
            }
            _ => {}
        }
    }
    out
}

fn clear_page(ctx: &mut ActionCtx<'_>) {
    let p = format!("{}::", ctx.page);
    ctx.drafts.retain(|k, _| !k.starts_with(&p));
}

fn clear_keys(ctx: &mut ActionCtx<'_>, keys: &[&str]) {
    for k in keys {
        let full = dk(ctx.page, k);
        ctx.drafts.remove(&full);
    }
}

fn say(msg: impl Into<String>) -> Vec<Effect> {
    vec![Effect::Say(msg.into())]
}

/// 写配置；失败变成一句提示（不吞掉，也不中断其它效果）。
fn save_cfg(ctx: &ActionCtx<'_>) -> Option<Effect> {
    ctx.cfg
        .save(ctx.cfg_path)
        .err()
        .map(|e| Effect::Say(format!("配置写盘失败：{e}")))
}

/// 当前选中领域的 `domain.toml`；没点过「编辑」时为 None。
fn selected_domain_toml(ctx: &ActionCtx<'_>) -> Option<PathBuf> {
    let id = ctx.sel.domain.clone().filter(|s| !s.is_empty())?;
    Some(ctx.cfg.domains_root().join(id).join("domain.toml"))
}

// ---------------------------------------------------------------------------
// 路由
// ---------------------------------------------------------------------------

/// 执行一个动作。
///
/// 返回 `Err(Unknown)` 仅表示"这个名字不属于宿主"；其余情况都返回效果列表，
/// 由前端逐条落地。
pub fn route(action: &str, key: &str, ctx: &mut ActionCtx<'_>) -> Result<Vec<Effect>, ActionError> {
    match action {
        // ---- 会话：只转发，语义在前端（活体 Agent 在那里）----
        "session.new" => Ok(vec![Effect::Session(SessionCmd::New)]),
        "session.open" => Ok(vec![Effect::Session(SessionCmd::Open(key.into()))]),
        "session.delete" => Ok(vec![Effect::Session(SessionCmd::Delete(key.into()))]),
        "session.export" => Ok(vec![Effect::Session(SessionCmd::Export(key.into()))]),
        "session.preview" => Ok(vec![Effect::Session(SessionCmd::Preview(key.into()))]),

        // ---- 任务板 / 记忆：写操作走组件自己的工具 ----
        "todo.add" => {
            let text = take(ctx, "text");
            if text.trim().is_empty() {
                Ok(say("先写点内容再提交"))
            } else {
                Ok(vec![Effect::Tool {
                    name: "todo.write".into(),
                    args: serde_json::json!({"action": "add", "text": text}),
                }])
            }
        }
        "todo.toggle" | "todo.remove" => {
            let id: u32 = key.trim().parse().unwrap_or(0);
            if id == 0 {
                return Ok(say("这一行没有任务 id，无法操作"));
            }
            let act = if action == "todo.toggle" { "toggle" } else { "remove" };
            Ok(vec![Effect::Tool {
                name: "todo.write".into(),
                args: serde_json::json!({"action": act, "id": id}),
            }])
        }
        "memory.append" => {
            let text = take(ctx, "text");
            if text.trim().is_empty() {
                Ok(say("先写点内容再提交"))
            } else {
                // 界面上这条路径的语义是"记一笔今天的事"，所以固定 daily。
                Ok(vec![Effect::Tool {
                    name: "memory.add".into(),
                    args: serde_json::json!({"text": text, "kind": "daily"}),
                }])
            }
        }
        "memory.load" => Ok(vec![Effect::Tool {
            name: "memory.list".into(),
            args: serde_json::json!({}),
        }]),

        // ---- 技能 ----
        "skill.import" => {
            if key.trim().is_empty() {
                // 两段式：先弹选择器，选完以路径为 key 再进来一次。
                return Ok(vec![Effect::PickFile {
                    action: "skill.import".into(),
                    title: "选择技能包".into(),
                    filter: Some("技能包\0*.zip;*.md\0所有文件\0*.*\0\0".into()),
                }]);
            }
            let root = skills::root(&ctx.cfg.data_root());
            match skills::import(&root, Path::new(key)) {
                Ok(msg) => Ok(vec![Effect::Say(msg), Effect::Reload(Reload::Snapshot)]),
                Err(e) => Ok(say(e)),
            }
        }
        "skill.toggle" => {
            let root = skills::root(&ctx.cfg.data_root());
            match skills::toggle(&root, key) {
                Ok(msg) => Ok(vec![Effect::Say(msg), Effect::Reload(Reload::Snapshot)]),
                Err(e) => Ok(say(e)),
            }
        }
        "skill.remove" => {
            let root = skills::root(&ctx.cfg.data_root());
            match skills::remove(&root, key) {
                Ok(msg) => Ok(vec![Effect::Say(msg), Effect::Reload(Reload::Snapshot)]),
                Err(e) => Ok(say(e)),
            }
        }

        // ---- 领域 ----
        "domain.edit" => {
            ctx.sel.domain = Some(key.to_string());
            Ok(vec![Effect::Reload(Reload::Snapshot)])
        }
        "domain.activate" => {
            // 界面下拉给的是显示名，表格行给的是 id：两种都收，统一归一成 id。
            let root = ctx.cfg.domains_root();
            let rows = domain::list(&root, &ctx.cfg.domain.active);
            let id = rows
                .iter()
                .find(|r| r.id == key)
                .or_else(|| rows.iter().find(|r| r.name == key))
                .map(|r| r.id.clone())
                .unwrap_or_else(|| key.to_string());
            ctx.cfg.domain.active = id.clone();
            let mut out = vec![Effect::Say(format!("已切换到领域：{id}"))];
            out.extend(save_cfg(ctx));
            out.push(Effect::Reload(Reload::Rebuild));
            Ok(out)
        }
        "domain.create" => {
            let id = take(ctx, "id");
            let name = take(ctx, "name");
            if id.trim().is_empty() {
                return Ok(say("先填领域 id"));
            }
            ctx.sel.domain = None;
            match domain::create_domain(&ctx.cfg.domains_root(), &id, &name) {
                Ok(()) => Ok(vec![
                    Effect::Say(format!("已创建领域：{name}")),
                    Effect::Reload(Reload::Snapshot),
                ]),
                Err(e) => Ok(say(format!("创建失败：{e}"))),
            }
        }
        "domain.delete" => match domain::remove_domain(&ctx.cfg.domains_root(), key) {
            Ok(()) => Ok(vec![
                Effect::Say(format!("已删除领域：{key}")),
                Effect::Reload(Reload::Snapshot),
            ]),
            Err(e) => Ok(say(format!("删除失败：{e}"))),
        },
        "domain.save" => Ok(save_domain(ctx)),
        "domain.toggle-component" => Ok(toggle_domain_list(ctx, key, true)),
        "domain.toggle-skill" => Ok(toggle_domain_list(ctx, key, false)),
        "domain.kb-add" => Ok(add_kb(ctx)),
        "domain.kb-remove" => Ok(remove_by_index(ctx, key, true)),
        "domain.ext-add" => Ok(add_ext(ctx)),
        "domain.ext-remove" => Ok(remove_by_index(ctx, key, false)),

        // ---- 空间 ----
        "space.edit" => {
            ctx.sel.space = Some(key.to_string());
            Ok(vec![Effect::Reload(Reload::Snapshot)])
        }
        "space.activate" => {
            let Some(ws) = ctx.ws else {
                return Ok(say("空间注册表不可用"));
            };
            match ws.switch(key) {
                Ok(_) => Ok(vec![
                    Effect::Say(format!("已切换到空间：{key}")),
                    Effect::Reload(Reload::Rebuild),
                ]),
                Err(e) => Ok(say(format!("切换失败：{e}"))),
            }
        }
        "space.create" => {
            let name = take(ctx, "name");
            let note = take(ctx, "note");
            if name.trim().is_empty() {
                return Ok(say("先填空间名"));
            }
            let Some(ws) = ctx.ws else {
                return Ok(say("空间注册表不可用"));
            };
            let w = workspace_core::Workspace {
                name: name.trim().to_string(),
                note,
                ..Default::default()
            };
            ctx.sel.space = None;
            match ws.create(w) {
                Ok(_) => Ok(vec![
                    Effect::Say(format!("已创建空间：{name}")),
                    Effect::Reload(Reload::Snapshot),
                ]),
                Err(e) => Ok(say(format!("创建失败：{e}"))),
            }
        }
        "space.delete" => {
            let Some(ws) = ctx.ws else {
                return Ok(say("空间注册表不可用"));
            };
            match ws.remove(key) {
                Ok(true) => Ok(vec![
                    Effect::Say(format!("已删除空间：{key}")),
                    Effect::Reload(Reload::Rebuild),
                ]),
                Ok(false) => Ok(say(format!("空间不存在：{key}"))),
                Err(e) => Ok(say(format!("删除失败：{e}"))),
            }
        }
        "space.save" => Ok(save_space(ctx)),
        "space.pick-dir" => Ok(vec![Effect::PickDir {
            action: "space.save".into(),
            title: "选择工作目录".into(),
        }]),
        "space.open-dir" => {
            let Some(ws) = ctx.ws else {
                return Ok(say("空间注册表不可用"));
            };
            Ok(vec![Effect::Open(ws.workspace_root_of(key))])
        }
        "space.init-dir" => {
            let Some(ws) = ctx.ws else {
                return Ok(say("空间注册表不可用"));
            };
            match ws.init_layout(key) {
                Ok(created) if created.is_empty() => Ok(say("工作区骨架已齐备，无需新建")),
                Ok(created) => Ok(vec![
                    Effect::Say(format!("已新建 {} 项", created.len())),
                    Effect::Reload(Reload::Snapshot),
                ]),
                Err(e) => Ok(say(format!("初始化失败：{e}"))),
            }
        }

        // ---- 模型档案 ----
        "model.new" => {
            ctx.sel.model = Some(String::new());
            Ok(vec![Effect::Reload(Reload::Snapshot)])
        }
        "model.edit" => {
            ctx.sel.model = Some(key.to_string());
            Ok(vec![Effect::Reload(Reload::Snapshot)])
        }
        "model.use" => {
            ctx.cfg.llm.active = Some(key.to_string());
            if let Some(p) = ctx.cfg.llm.profiles.iter().find(|p| p.name == key) {
                ctx.cfg.llm.model = p.model.clone();
            }
            let mut out = vec![Effect::Say(format!("已切换模型档案：{key}"))];
            out.extend(save_cfg(ctx));
            out.push(Effect::Reload(Reload::Rebuild));
            Ok(out)
        }
        "model.test" => Ok(vec![Effect::TestModel(key.to_string())]),
        "model.delete" => {
            ctx.cfg.llm.profiles.retain(|p| p.name != key);
            if ctx.cfg.llm.active.as_deref() == Some(key) {
                ctx.cfg.llm.active = ctx.cfg.llm.profiles.first().map(|p| p.name.clone());
            }
            ctx.cfg.llm.fallback.retain(|f| f != key);
            ctx.sel.model = None;
            let mut out = vec![Effect::Say(format!("档案 {key} 已删除"))];
            out.extend(save_cfg(ctx));
            out.push(Effect::Reload(Reload::Rebuild));
            Ok(out)
        }
        "model.save" => Ok(save_model(ctx)),

        // ---- 配置 ----
        "config.save" => Ok(save_config(ctx)),

        // ---- 组件运行时 ----
        "components.rescan" => {
            let (items, warnings) = components_admin::scan(ctx.cfg);
            let mut msg = format!("组件扫描：{}", components_admin::summary(&items));
            if !warnings.is_empty() {
                msg.push_str(&format!("（{} 条问题：{}）", warnings.len(), warnings.join("；")));
            }
            Ok(vec![Effect::Say(msg), Effect::Reload(Reload::Rebuild)])
        }
        "components.open-dir" => Ok(vec![Effect::Open(components_admin::dir(ctx.cfg))]),
        "components.disable" => Ok(component_op(ctx, key, ComponentOp::Disable)),
        "components.enable" => Ok(component_op(ctx, key, ComponentOp::Enable)),
        "components.uninstall" => Ok(component_op(ctx, key, ComponentOp::Uninstall)),
        "components.install" => {
            if key.trim().is_empty() {
                return Ok(vec![Effect::PickFile {
                    action: "components.install".into(),
                    title: "选择组件（.wasm）".into(),
                    filter: Some("WASM 组件\0*.wasm\0所有文件\0*.*\0\0".into()),
                }]);
            }
            match components_admin::install(ctx.cfg, Path::new(key)) {
                Ok(msg) => Ok(vec![Effect::Say(msg), Effect::Reload(Reload::Rebuild)]),
                Err(e) => Ok(say(e)),
            }
        }
        "components.reset-breaker" => Ok(vec![Effect::ResetBreaker(key.to_string())]),

        other => Err(ActionError::Unknown(other.to_string())),
    }
}

// ---------------------------------------------------------------------------
// 领域：整页保存 / 勾选切换 / KB 与扩展工具增删
// ---------------------------------------------------------------------------

/// 领域页提交：三段说明书 + 组件/技能勾选，一次写完并重建装配。
fn save_domain(ctx: &mut ActionCtx<'_>) -> Vec<Effect> {
    let Some(id) = ctx.sel.domain.clone().filter(|s| !s.is_empty()) else {
        return say("先点一行「编辑」选中领域");
    };
    let root = ctx.cfg.domains_root();
    let rows = domain::list(&root, &ctx.cfg.domain.active);
    let Some(row) = rows.iter().find(|r| r.id == id) else {
        return say(format!("领域不存在：{id}"));
    };
    let persona = draft_or(ctx, "persona", &row.persona);
    let workflow = draft_or(ctx, "workflow", &row.workflow_text);
    let constraints = draft_or(ctx, "constraints", &row.constraints_text);
    let comps = toggles(ctx, "component:", &row.component_ids);
    let skills = toggles(ctx, "skill:", &row.skills);
    // 只在真的动过时才写：老领域的 domain.toml 可能根本没有 components/skills 段，
    // 无条件写会以"没有 components 数组"失败，把没改过的用户挡在门外。
    let has_comp = has_prefix(ctx, "component:");
    let has_skill = has_prefix(ctx, "skill:");

    let path = root.join(&id).join("domain.toml");
    let mut errs: Vec<String> = Vec::new();
    if let Err(e) = domain::set_text_fields(
        &path,
        &[
            ("persona", persona.as_str()),
            ("workflow", workflow.as_str()),
            ("constraints", constraints.as_str()),
        ],
    ) {
        errs.push(e);
    }
    if has_comp {
        if let Err(e) = domain::set_components(&path, &comps) {
            errs.push(e);
        }
    }
    if has_skill {
        if let Err(e) = domain::set_skills(&path, &skills) {
            errs.push(e);
        }
    }
    if !errs.is_empty() {
        return say(format!("保存失败：{}", errs.join("；")));
    }
    clear_page(ctx);
    vec![Effect::Say("领域已保存".into()), Effect::Reload(Reload::Rebuild)]
}

/// 勾/取消领域对某个组件（或技能）的引用。
fn toggle_domain_list(ctx: &mut ActionCtx<'_>, key: &str, component: bool) -> Vec<Effect> {
    let Some(id) = ctx.sel.domain.clone().filter(|s| !s.is_empty()) else {
        return say("先点一行「编辑」选中领域");
    };
    let root = ctx.cfg.domains_root();
    let rows = domain::list(&root, &ctx.cfg.domain.active);
    let Some(row) = rows.iter().find(|r| r.id == id) else {
        return say(format!("领域不存在：{id}"));
    };
    let path = root.join(&id).join("domain.toml");
    let mut list = if component {
        row.component_ids.clone()
    } else {
        row.skills.clone()
    };
    match list.iter().position(|x| x == key) {
        Some(i) => {
            list.remove(i);
        }
        None => list.push(key.to_string()),
    }
    let res = if component {
        domain::set_components(&path, &list)
    } else {
        domain::set_skills(&path, &list)
    };
    match res {
        Ok(()) => vec![
            Effect::Say(format!("已更新领域引用：{key}")),
            Effect::Reload(Reload::Rebuild),
        ],
        Err(e) => say(format!("保存失败：{e}")),
    }
}

fn add_kb(ctx: &mut ActionCtx<'_>) -> Vec<Effect> {
    let Some(path) = selected_domain_toml(ctx) else {
        return say("先点一行「编辑」选中领域");
    };
    let location = draft_or(ctx, "kb.location", "");
    if location.trim().is_empty() {
        return say("先填「位置」：相对领域目录，或 domains/<id>/…");
    }
    let decl = domain::KbDecl {
        // 没动过下拉就用表单上的默认值（与页面显示一致）。
        kind: draft_or(ctx, "kb.kind", "file"),
        location,
        purpose: take(ctx, "kb.purpose"),
        format: take(ctx, "kb.format"),
    };
    match domain::add_kb(&path, decl) {
        Ok(()) => {
            clear_keys(ctx, &["kb.kind", "kb.location", "kb.purpose", "kb.format"]);
            vec![
                Effect::Say("已添加知识库声明".into()),
                Effect::Reload(Reload::Rebuild),
            ]
        }
        Err(e) => say(format!("添加失败：{e}")),
    }
}

fn add_ext(ctx: &mut ActionCtx<'_>) -> Vec<Effect> {
    let Some(path) = selected_domain_toml(ctx) else {
        return say("先点一行「编辑」选中领域");
    };
    let program = draft_or(ctx, "ext.path", "");
    if program.trim().is_empty() {
        return say("先填「程序路径」");
    }
    let decl = domain::ExternalDecl {
        kind: draft_or(ctx, "ext.kind", "exe"),
        path: program,
        name: take(ctx, "ext.name"),
        usage: take(ctx, "ext.usage"),
        namespace: take(ctx, "ext.namespace"),
        risk: draft_or(ctx, "ext.risk", "high"),
        ..Default::default()
    };
    match domain::add_external(&path, decl) {
        Ok(()) => {
            clear_keys(
                ctx,
                &[
                    "ext.kind",
                    "ext.path",
                    "ext.name",
                    "ext.usage",
                    "ext.namespace",
                    "ext.risk",
                ],
            );
            vec![Effect::Say("已添加扩展工具".into()), Effect::Reload(Reload::Rebuild)]
        }
        Err(e) => say(format!("添加失败：{e}")),
    }
}

/// 按下标移除 KB（`kb=true`）或扩展工具声明。
fn remove_by_index(ctx: &mut ActionCtx<'_>, key: &str, kb: bool) -> Vec<Effect> {
    let Some(path) = selected_domain_toml(ctx) else {
        return say("先点一行「编辑」选中领域");
    };
    let Ok(index) = key.trim().parse::<usize>() else {
        return say("这一行没有声明下标，无法移除");
    };
    let res = if kb {
        domain::remove_kb(&path, index)
    } else {
        domain::remove_external(&path, index)
    };
    match res {
        Ok(()) => vec![
            Effect::Say(if kb {
                "已移除知识库声明".into()
            } else {
                "已移除扩展工具".into()
            }),
            Effect::Reload(Reload::Rebuild),
        ],
        Err(e) => say(format!("移除失败：{e}")),
    }
}

// ---------------------------------------------------------------------------
// 空间保存
// ---------------------------------------------------------------------------

/// 空间页提交：没改的字段沿用工作区当前值（不因为前端没回传就清空）。
fn save_space(ctx: &mut ActionCtx<'_>) -> Vec<Effect> {
    let Some(name) = ctx.sel.space.clone().filter(|s| !s.is_empty()) else {
        return say("先点一行「编辑」选中空间");
    };
    let Some(ws) = ctx.ws else {
        return say("空间注册表不可用");
    };
    let Some(mut w) = ws.get(&name) else {
        return say(format!("空间不存在：{name}"));
    };
    let cwd = draft_or(ctx, "cwd", &w.cwd);
    let whitelist = draft_or(ctx, "whitelist", &w.plugins.join("\n"));
    let permission = draft_or(
        ctx,
        "permission",
        if w.unrestricted { "unrestricted" } else { "global" },
    );
    let sandbox = draft_or(
        ctx,
        "sandbox",
        match w.sandbox_enabled {
            Some(true) => "on",
            _ => "off",
        },
    );
    let high_risk = draft_or(
        ctx,
        "high_risk",
        match w.allow_high_risk {
            Some(true) => "on",
            Some(false) => "off",
            None => "domain",
        },
    );
    // 空白名单 = 不设限制（不是"一个工具都不许"），与 `effective_tools` 语义一致
    w.plugins = whitelist
        .lines()
        .map(|l| l.trim().to_string())
        .filter(|l| !l.is_empty())
        .collect();
    w.cwd = cwd.trim().to_string();
    w.unrestricted = permission == "unrestricted";
    w.sandbox_enabled = match sandbox.as_str() {
        "on" => Some(true),
        "off" => Some(false),
        _ => None,
    };
    w.allow_high_risk = match high_risk.as_str() {
        "on" => Some(true),
        "off" => Some(false),
        _ => None,
    };
    clear_page(ctx);
    match ws.update(w) {
        Ok(()) => vec![Effect::Say("空间已保存".into()), Effect::Reload(Reload::Rebuild)],
        Err(e) => say(format!("保存失败：{e}")),
    }
}

// ---------------------------------------------------------------------------
// 模型档案保存
// ---------------------------------------------------------------------------

/// 模型页提交：密钥显示为圆点时表示"不改"，沿用旧值。
fn save_model(ctx: &mut ActionCtx<'_>) -> Vec<Effect> {
    let Some(sel) = ctx.sel.model.clone() else {
        return say("先点「编辑」或右上角「新建」");
    };
    let editing = !sel.is_empty();
    let old = ctx
        .cfg
        .llm
        .profiles
        .iter()
        .find(|p| p.name == sel)
        .cloned();
    let g = |f: fn(&base_llm::LlmProfile) -> String| old.as_ref().map(f).unwrap_or_default();

    let name = if editing { sel.clone() } else { take(ctx, "name") };
    let driver = draft_or(ctx, "driver", &if editing { g(|p| p.driver.clone()) } else { "openai".into() });
    let base_url = draft_or(ctx, "base_url", &g(|p| p.base_url.clone()));
    let model = draft_or(ctx, "model", &g(|p| p.model.clone()));
    let key = {
        let d = draft_or(ctx, "api_key", "••••••");
        if d == "••••••" {
            old.as_ref().and_then(|p| p.api_key.clone()).unwrap_or_default()
        } else {
            d
        }
    };
    let ctx_window = draft_or(
        ctx,
        "context_window",
        &g(|p| p.context_window.unwrap_or(32_000).to_string()),
    );
    let tools_ok = draft_or(ctx, "supports_tools", "true").trim() == "true";
    let vision = draft_or(ctx, "vision", "false").trim() == "true";
    let enabled = draft_or(ctx, "enabled", "true").trim() == "true";

    let name = name.trim().to_string();
    if name.is_empty() || model.trim().is_empty() {
        return say("档案名与模型名不能为空");
    }
    let profile = base_llm::LlmProfile {
        name: name.clone(),
        driver: if driver.trim().is_empty() {
            "openai".into()
        } else {
            driver.trim().to_string()
        },
        base_url: base_url.trim().to_string(),
        model: model.trim().to_string(),
        api_key: {
            let k = key.trim();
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
        context_window: ctx_window.trim().parse().ok().or(Some(32_000)),
        supports_tools: Some(tools_ok),
        supports_vision: Some(vision),
        cost_per_1k_in: None,
        cost_per_1k_out: None,
        reasoning_effort: None,
    };
    match ctx.cfg.llm.profiles.iter().position(|p| p.name == name) {
        Some(i) => ctx.cfg.llm.profiles[i] = profile,
        None => ctx.cfg.llm.profiles.push(profile),
    }
    if ctx.cfg.llm.active.is_none() {
        ctx.cfg.llm.active = Some(name.clone());
        ctx.cfg.llm.model = model.trim().to_string();
    }
    clear_page(ctx);
    ctx.sel.model = None;
    let mut out = vec![Effect::Say(format!("档案 {name} 已保存"))];
    out.extend(save_cfg(ctx));
    out.push(Effect::Reload(Reload::Rebuild));
    out
}

// ---------------------------------------------------------------------------
// 配置页保存
// ---------------------------------------------------------------------------

/// 配置页提交：逐字段走既有校验链，再统一落盘（一页多张卡只写一次文件）。
fn save_config(ctx: &mut ActionCtx<'_>) -> Vec<Effect> {
    let p = format!("{}::", ctx.page);
    let pairs: Vec<(String, String)> = ctx
        .drafts
        .iter()
        .filter_map(|(k, v)| k.strip_prefix(&p).map(|k| (k.to_string(), v.clone())))
        .collect();
    if pairs.is_empty() {
        return say("没有改动");
    }
    let mut errs: Vec<String> = Vec::new();
    for (k, v) in &pairs {
        if let Err(e) = ctx.cfg.set_field(k, v) {
            errs.push(e);
        }
    }
    clear_page(ctx);
    if !errs.is_empty() {
        return say(format!("配置有 {} 处问题：{}", errs.len(), errs.join("；")));
    }
    let v = ctx.cfg.validate();
    if !v.is_empty() {
        return say(format!("配置有 {} 处问题：{}", v.len(), v.join("；")));
    }
    match ctx.cfg.save(ctx.cfg_path) {
        Ok(()) => vec![Effect::Say("配置已保存".into()), Effect::Reload(Reload::Rebuild)],
        Err(e) => say(format!("保存失败：{e}")),
    }
}

// ---------------------------------------------------------------------------
// 组件管理
// ---------------------------------------------------------------------------

enum ComponentOp {
    Disable,
    Enable,
    Uninstall,
}

fn component_op(ctx: &ActionCtx<'_>, key: &str, op: ComponentOp) -> Vec<Effect> {
    let res = match op {
        ComponentOp::Disable => components_admin::disable(ctx.cfg, key),
        ComponentOp::Enable => components_admin::enable(ctx.cfg, key),
        ComponentOp::Uninstall => components_admin::uninstall(ctx.cfg, key),
    };
    match res {
        Ok(msg) => vec![Effect::Say(msg), Effect::Reload(Reload::Rebuild)],
        Err(e) => say(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pages::ACTIONS;

    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

    fn scratch(tag: &str) -> std::path::PathBuf {
        let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let p = std::env::temp_dir().join(format!("wpa-actions-{tag}-{}-{}", std::process::id(), n));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    fn ctx<'a>(
        cfg: &'a mut AppConfig,
        path: &'a Path,
        drafts: &'a mut BTreeMap<String, String>,
        sel: &'a mut PageSel,
    ) -> ActionCtx<'a> {
        ActionCtx {
            cfg,
            cfg_path: path,
            ws: None,
            page: "test",
            drafts,
            sel,
        }
    }

    /// 白名单里的每一条都必须有实现。
    ///
    /// 这条测试就是"按钮点了没反应"的守门人：以后谁往 `ACTIONS` 里加名字却忘了
    /// 在 `route` 里实现，CI 直接红，而不是等用户点到才发现。
    #[test]
    fn every_registered_action_is_implemented() {
        let dir = scratch("case");
        std::fs::create_dir_all(&dir).unwrap();
        let mut cfg = AppConfig::default();
        let mut drafts = BTreeMap::new();
        let mut sel = PageSel::default();
        let path = dir.join("config.toml");

        for &(action, label) in ACTIONS {
            let mut c = ctx(&mut cfg, &path, &mut drafts, &mut sel);
            match route(action, "", &mut c) {
                Ok(_) => {}
                Err(ActionError::Unknown(a)) => panic!("动作「{label}」({a}) 登记了但没实现"),
            }
        }
    }

    /// 反向：实现里出现的名字必须登记，否则组件引用了也拿不到按钮。
    /// 破坏性判断的口径：只有"不可逆"的才算。
    ///
    /// 这条防两个方向：漏判会让误点直接删数据；多判会让每个按钮都弹框，
    /// 用户学会无脑点「是」，等于没有确认。
    #[test]
    fn destructive_actions_are_exactly_the_irreversible_ones() {
        for a in [
            "session.delete",
            "domain.delete",
            "space.delete",
            "todo.remove",
            "model.delete",
        ] {
            assert!(is_destructive(a), "{a} 应算破坏性");
        }
        for a in [
            // 移入 `_removed`，可逆
            "skill.remove",
            "components.uninstall",
            // 只是改 domain.toml 里的声明，可重加
            "domain.kb-remove",
            "domain.ext-remove",
            // 非删除
            "session.open",
            "components.rescan",
        ] {
            assert!(!is_destructive(a), "{a} 不该弹确认");
        }
    }

    #[test]
    fn unknown_action_is_reported() {
        let dir = scratch("case");
        std::fs::create_dir_all(&dir).unwrap();
        let mut cfg = AppConfig::default();
        let mut drafts = BTreeMap::new();
        let mut sel = PageSel::default();
        let path = dir.join("config.toml");
        let mut c = ctx(&mut cfg, &path, &mut drafts, &mut sel);
        match route("nope.nope", "", &mut c) {
            Err(ActionError::Unknown(name)) => assert_eq!(name, "nope.nope"),
            other => panic!("未知动作应报 Unknown，实际 {other:?}"),
        }
    }

    /// 空输入不该写盘：必须是一句提示，而不是静默成功。
    #[test]
    fn empty_todo_submit_says_something() {
        let dir = scratch("case");
        std::fs::create_dir_all(&dir).unwrap();
        let mut cfg = AppConfig::default();
        let mut drafts = BTreeMap::new();
        let mut sel = PageSel::default();
        let path = dir.join("config.toml");
        let mut c = ctx(&mut cfg, &path, &mut drafts, &mut sel);
        let out = route("todo.add", "", &mut c).unwrap();
        assert!(matches!(out.as_slice(), [Effect::Say(_)]), "{out:?}");
    }

    /// 填了内容就是一次工具调用，宿主不碰组件存储。
    #[test]
    fn todo_submit_becomes_tool_call() {
        let dir = scratch("case");
        std::fs::create_dir_all(&dir).unwrap();
        let mut cfg = AppConfig::default();
        let mut drafts = BTreeMap::new();
        let mut sel = PageSel::default();
        let path = dir.join("config.toml");
        let mut c = ctx(&mut cfg, &path, &mut drafts, &mut sel);
        c.drafts.insert(dk("test", "text"), "修登录页".into());
        let out = route("todo.add", "", &mut c).unwrap();
        match out.as_slice() {
            [Effect::Tool { name, args }] => {
                assert_eq!(name, "todo.write");
                assert_eq!(args["text"], "修登录页");
            }
            other => panic!("期望工具调用，实际 {other:?}"),
        }
    }

    /// 两段式导入：无路径 → 弹选择器；有路径 → 真导入。
    #[test]
    fn skill_import_is_two_phase() {
        let dir = scratch("case");
        std::fs::create_dir_all(&dir).unwrap();
        let mut cfg = AppConfig::default();
        cfg.run.data_dir = Some(dir.join("data").display().to_string());
        let mut drafts = BTreeMap::new();
        let mut sel = PageSel::default();
        let path = dir.join("config.toml");

        let mut c = ctx(&mut cfg, &path, &mut drafts, &mut sel);
        let out = route("skill.import", "", &mut c).unwrap();
        assert!(matches!(out.as_slice(), [Effect::PickFile { .. }]), "{out:?}");

        let md = dir.join("demo.md");
        std::fs::write(&md, "---\nname: demo\ntrigger: t\n---\n正文").unwrap();
        let mut c = ctx(&mut cfg, &path, &mut drafts, &mut sel);
        let out = route("skill.import", md.to_str().unwrap(), &mut c).unwrap();
        assert!(out.iter().any(|e| matches!(e, Effect::Reload(Reload::Snapshot))));
        assert!(skills::root(&cfg.data_root()).join("demo/SKILL.md").is_file());
    }

    /// 领域保存没有选中项时不能猜一个领域往上写。
    #[test]
    fn domain_save_without_selection_does_nothing() {
        let dir = scratch("case");
        std::fs::create_dir_all(&dir).unwrap();
        let mut cfg = AppConfig::default();
        let mut drafts = BTreeMap::new();
        let mut sel = PageSel::default();
        let path = dir.join("config.toml");
        let mut c = ctx(&mut cfg, &path, &mut drafts, &mut sel);
        let out = route("domain.save", "", &mut c).unwrap();
        assert!(matches!(out.as_slice(), [Effect::Say(_)]), "{out:?}");
    }
}
