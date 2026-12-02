//! 把快照翻译成 [`PageSpec`]：**宿主 9 页的声明** + 组件页的合并与校验。
//!
//! ## 一条规则：数据属主 = 页面属主
//!
//! - 数据在组件里（任务板/技能/记忆）→ 组件声明，装一个组件就多一页；
//! - 数据在宿主里（会话库/配置/空间/领域/组件清单）→ 宿主声明。
//!
//! 后者的理由不是"宿主更强"，而是**声明一页等于读那一页的数据**：把会话页交给
//! 组件，就得给组件读全部历史对话的权限；把配置页交给组件，组件就能声称
//! "这页有个 `sandbox = false` 开关"。一处放权，永久放权。
//!
//! ## 与前端的关系
//!
//! 本模块**只产出数据**，不渲染、不认识 Slint / ratatui。两个前端拿到的是同一份
//! `Vec<PageSpec>`，动作一律按 `(page.id, row.key, row.action)` 三元组路由。

use wpa_ui_model::{ids, Block, Column, FormField, Lane, PageSpec, Row, Stat, Tone};

use crate::config::AppConfig;
use crate::config_schema::{cards, ConfigPage, FieldKind, PickSource};
use crate::snapshot::{ComponentRow, DomainCardRow, SessionRow, Snapshot, SpaceRow};

/// 导航排序：宿主页占 10 的倍数，**空出来的位置留给组件页**。
///
/// 为什么不是"宿主 0..=99、组件 >=100"：那样任务板会被挤到配置页后面。
/// 用户的心智顺序是「对话 → 会话 → 任务板 → 领域…」，任务是主界面的一员，
/// 不该因为它是组件提供的就排到最后。
pub const ORDER: &[(&str, u32)] = &[
    (ids::CHAT, 10),
    (ids::SESSIONS, 20),
    // 30 预留给 core.todo（任务板）
    (ids::DOMAIN, 40),
    // 60 预留给 core.skill（技能）
    // 70 预留给 core.memory（记忆）
    (ids::SPACE, 80),
    (ids::COMPONENTS, 90),
    (ids::CFG_MODEL, 100),
    (ids::CFG_CAPABILITY, 110),
    (ids::CFG_SECURITY, 120),
    (ids::CFG_DATA, 130),
];

/// 宿主页允许的行内动作。
///
/// **组件只能引用这里已有的名字**：`from_component_views` 会把不在表内的动作
/// 直接丢弃并记一条拒因。否则一个第三方组件只要写 `action = "file.delete_all"`，
/// 前端就可能把它接到某个真实处理器上——动作名属于宿主，不属于组件。
pub const ACTIONS: &[(&str, &str)] = &[
    ("session.open", "打开"),
    ("session.delete", "删除"),
    ("domain.activate", "启用"),
    ("space.open", "打开目录"),
    ("todo.toggle", "切换完成"),
    ("todo.remove", "删除"),
    ("skill.toggle", "启用/停用"),
];

/// 动作 id 是否属于宿主。
pub fn is_known_action(id: &str) -> bool {
    ACTIONS.iter().any(|(k, _)| *k == id)
}

/// 动作的中文按钮名（前端画按钮用；未知返回 None = 不画）。
pub fn action_label(id: &str) -> Option<&'static str> {
    ACTIONS.iter().find(|(k, _)| *k == id).map(|(_, v)| *v)
}

/// 生成宿主侧 9 页（不含组件页）。
pub fn host_pages(snap: &Snapshot, cfg: &AppConfig) -> Vec<PageSpec> {
    vec![
        chat(snap),
        sessions(snap),
        domain(snap),
        space(snap),
        components(snap),
        config_page(
            cfg,
            ids::CFG_MODEL,
            "模型",
            "可插拔的模型档案：一份档案 = 一个厂商 + 一个模型 + 凭证。",
            "model",
            100,
            ConfigPage::Model,
        ),
        config_page(
            cfg,
            ids::CFG_CAPABILITY,
            "内置能力",
            "基座固有行为：循环轮数、授权范围、沙箱。全局只有一份。",
            "wrench",
            110,
            ConfigPage::Capability,
        ),
        config_page(
            cfg,
            ids::CFG_SECURITY,
            "插件与安全",
            "有安全后果的开关：沙箱、授权红线、组件运行时。",
            "shield",
            120,
            ConfigPage::Security,
        ),
        config_page(
            cfg,
            ids::CFG_DATA,
            "数据与路径",
            "落盘位置与诊断：数据目录、日志级别与留存。",
            "database",
            130,
            ConfigPage::Data,
        ),
    ]
}

/// 宿主页的 `order`（按 id 查表；未登记返回 `u32::MAX` 以便排最后）。
pub fn order_of(id: &str) -> u32 {
    ORDER
        .iter()
        .find(|(k, _)| *k == id)
        .map(|(_, v)| *v)
        .unwrap_or(u32::MAX)
}

// ---------------------------------------------------------------------------
// 9 个宿主页
// ---------------------------------------------------------------------------

fn chat(snap: &Snapshot) -> PageSpec {
    let model = if snap.model.is_empty() { "未配置".to_string() } else { snap.model.clone() };
    let space = if snap.space.is_empty() { "全局".to_string() } else { snap.space.clone() };
    let mut page = PageSpec::host(
        ids::CHAT,
        "对话",
        "与模型交互；工具调用、审批与流式回复都在这里发生。",
        "chat",
        order_of(ids::CHAT),
    )
    .with(Block::Facts(vec![
        ("模型".into(), model),
        ("空间".into(), space),
        ("工具".into(), format!("{} 个", snap.tool_count)),
        ("数据目录".into(), snap.data_root.clone()),
    ]))
    .when_empty("还没有对话");

    if !snap.warnings.is_empty() {
        page = page.with(Block::Text {
            title: "装配告警".into(),
            body: snap.warnings.join("\n"),
        });
    }
    page
}

fn sessions(snap: &Snapshot) -> PageSpec {
    let cols = vec![
        Column { key: "title".into(), label: "标题".into(), weight: 4 },
        Column { key: "turns".into(), label: "轮次".into(), weight: 1 },
        Column { key: "space".into(), label: "空间".into(), weight: 2 },
        Column { key: "profile".into(), label: "模型".into(), weight: 2 },
        Column { key: "time".into(), label: "更新时间".into(), weight: 2 },
    ];
    PageSpec::host(
        ids::SESSIONS,
        "会话",
        "历史会话：切换、续聊、删除。落盘在 base-store 的 sess 库。",
        "history",
        order_of(ids::SESSIONS),
    )
    .with(Block::Table { columns: cols, rows: snap.sessions.iter().map(session_row).collect() })
    .when_empty("还没有会话")
}

fn session_row(s: &SessionRow) -> Row {
    Row {
        key: s.id.clone(),
        cells: vec![
            if s.title.is_empty() { "(无标题)".into() } else { s.title.clone() },
            s.turns.to_string(),
            if s.workspace.is_empty() { "全局".into() } else { s.workspace.clone() },
            if s.profile.is_empty() { "-".into() } else { s.profile.clone() },
            format_time(s.updated_ms),
        ],
        tone: if s.turns == 0 { Tone::Muted } else { Tone::Ok },
        actions: vec!["session.open".into()],
    }
}

fn domain(snap: &Snapshot) -> PageSpec {
    let active = if snap.domain.is_empty() { "纯基座".to_string() } else { snap.domain.clone() };
    let cols = vec![
        Column { key: "name".into(), label: "领域".into(), weight: 3 },
        Column { key: "kind".into(), label: "类型".into(), weight: 1 },
        Column { key: "groups".into(), label: "组件".into(), weight: 2 },
        Column { key: "tools".into(), label: "工具".into(), weight: 1 },
        Column { key: "kb".into(), label: "知识".into(), weight: 1 },
    ];
    let mut page = PageSpec::host(
        ids::DOMAIN,
        "领域",
        "决定这套工具面干什么用：说明书 + 组件引用 + 技能。",
        "domain",
        order_of(ids::DOMAIN),
    )
    .with(Block::Stats(vec![
        Stat { label: "领域".into(), value: snap.domains.len().to_string(), hint: String::new() },
        Stat { label: "当前".into(), value: active, hint: String::new() },
    ]))
    .with(Block::Table {
        columns: cols,
        rows: snap.domains.iter().map(domain_row).collect(),
    })
    .when_empty("domains/ 下还没有领域");

    // 激活领域的说明书正文：领域页的核心是"这个领域把模型当成谁"。
    if let Some(d) = snap.domains.iter().find(|d| d.active) {
        if !d.persona.trim().is_empty() {
            page = page.with(Block::Text { title: "角色".into(), body: d.persona.clone() });
        }
        if !d.workflow_text.trim().is_empty() {
            page = page.with(Block::Text { title: "工作范式".into(), body: d.workflow_text.clone() });
        }
        if !d.constraints_text.trim().is_empty() {
            page = page.with(Block::Text { title: "边界".into(), body: d.constraints_text.clone() });
        }
    }
    page
}

fn domain_row(d: &DomainCardRow) -> Row {
    let tone = if !d.error.is_empty() {
        Tone::Error
    } else if d.active {
        Tone::Ok
    } else {
        Tone::Muted
    };
    Row {
        key: d.id.clone(),
        cells: vec![
            if d.name.is_empty() { d.id.clone() } else { d.name.clone() },
            d.kind.clone(),
            if d.components.is_empty() { "-".into() } else { d.components.join(", ") },
            d.tools.to_string(),
            d.knowledge_entries.to_string(),
        ],
        tone,
        actions: vec!["domain.activate".into()],
    }
}

fn space(snap: &Snapshot) -> PageSpec {
    PageSpec::host(
        ids::SPACE,
        "空间",
        "工作区：每个空间独立目录、独立工具白名单。切换即重建装配。",
        "space",
        order_of(ids::SPACE),
    )
    .with(Block::Table {
        columns: vec![
            Column { key: "name".into(), label: "空间".into(), weight: 3 },
            Column { key: "active".into(), label: "当前".into(), weight: 1 },
            Column { key: "files".into(), label: "文件".into(), weight: 1 },
            Column { key: "root".into(), label: "根目录".into(), weight: 6 },
        ],
        rows: snap.spaces.iter().map(space_row).collect(),
    })
    .when_empty("还没有工作区")
}

fn space_row(s: &SpaceRow) -> Row {
    Row {
        key: s.name.clone(),
        cells: vec![
            s.name.clone(),
            if s.active { "●".into() } else { String::new() },
            format!("{}/{}", s.files.len(), s.file_total),
            if s.root.is_empty() { s.cwd.clone() } else { s.root.clone() },
        ],
        tone: if s.active { Tone::Ok } else { Tone::Muted },
        actions: vec!["space.open".into()],
    }
}

/// 「组件与能力」：装了什么（组件表）+ 模型能调到什么（工具表）。
///
/// 合并成一页的理由：两张表回答的是同一个问题——"这套装配给了我什么"。
/// 分两页时用户要来回对照"这个工具是谁提供的"。
fn components(snap: &Snapshot) -> PageSpec {
    let tool_rows: Vec<Row> = snap
        .tools
        .iter()
        .map(|t| Row {
            key: t.name.clone(),
            cells: vec![t.name.clone(), t.risk.clone(), t.group.clone(), t.description.clone()],
            tone: match t.risk.as_str() {
                "critical" | "high" => Tone::Warn,
                _ => Tone::Ok,
            },
            actions: Vec::new(),
        })
        .collect();

    PageSpec::host(
        ids::COMPONENTS,
        "组件与能力",
        "已装载的 wasm 组件与它们注册的工具：模型能调到什么，全在这里。",
        "plug",
        order_of(ids::COMPONENTS),
    )
    .with(Block::Stats(vec![
        Stat { label: "组件".into(), value: snap.components.len().to_string(), hint: String::new() },
        Stat { label: "工具".into(), value: snap.tool_count.to_string(), hint: String::new() },
    ]))
    .with(Block::Table {
        columns: vec![
            Column { key: "id".into(), label: "组件".into(), weight: 4 },
            Column { key: "version".into(), label: "版本".into(), weight: 1 },
            Column { key: "tools".into(), label: "工具".into(), weight: 1 },
            Column { key: "views".into(), label: "页面".into(), weight: 1 },
        ],
        rows: snap.components.iter().map(component_row).collect(),
    })
    .with(Block::Table {
        columns: vec![
            Column { key: "name".into(), label: "工具".into(), weight: 4 },
            Column { key: "risk".into(), label: "风险".into(), weight: 1 },
            Column { key: "from".into(), label: "来自".into(), weight: 3 },
            Column { key: "desc".into(), label: "说明".into(), weight: 6 },
        ],
        rows: tool_rows,
    })
    .when_empty("没有装载任何组件")
}

fn component_row(c: &ComponentRow) -> Row {
    Row {
        key: c.id.clone(),
        cells: vec![
            format!("{} ({})", c.name, c.id),
            c.version.clone(),
            c.tools.to_string(),
            c.views.to_string(),
        ],
        tone: if c.tools == 0 && c.views == 0 { Tone::Muted } else { Tone::Ok },
        actions: Vec::new(),
    }
}

/// 配置页的四个宿主页从同一张卡片表按 `ConfigPage` 过滤出来。
///
/// 一个函数画四页，是因为这四页结构完全相同（标题 + 若干卡片，卡片里是表单）。
/// 为每页各写一遍只会让"新增一个配置项要改四处"的历史重演。
fn config_page(
    cfg: &AppConfig,
    id: &str,
    title: &str,
    desc: &str,
    icon: &str,
    order: u32,
    page: ConfigPage,
) -> PageSpec {
    let mut out = PageSpec::host(id, title, desc, icon, order);
    for card in cards() {
        if card.page != page {
            continue;
        }
        let fields: Vec<FormField> = card.fields.iter().map(|f| form_field(cfg, f)).collect();
        out = out.with(Block::Text {
            title: card.title.to_string(),
            body: card.desc.to_string(),
        });
        out = out.with(Block::Form(fields));
    }
    out.when_empty("这一页没有可配置项")
}

fn form_field(cfg: &AppConfig, f: &crate::config_schema::Field) -> FormField {
    let raw = cfg.get_field(f.key).unwrap_or_default();
    let (kind, options) = match &f.kind {
        FieldKind::Bool => ("boolean".to_string(), Vec::new()),
        FieldKind::Int { .. } => ("int".to_string(), Vec::new()),
        FieldKind::Slider { .. } => ("slider".to_string(), Vec::new()),
        FieldKind::Float { .. } => ("float".to_string(), Vec::new()),
        FieldKind::Text => ("text".to_string(), Vec::new()),
        FieldKind::Secret => ("secret".to_string(), Vec::new()),
        FieldKind::Path { .. } => ("path".to_string(), Vec::new()),
        FieldKind::Enum { options } => {
            ("choice".to_string(), options.iter().map(|s| s.to_string()).collect())
        }
        FieldKind::Pick { from } | FieldKind::Action { from } => {
            ("choice".to_string(), pick_options(cfg, *from))
        }
        FieldKind::List => ("items".to_string(), Vec::new()),
    };
    // 密钥不外传：页面只显示"已设置/未设置"，值一律掩码。
    let value = if matches!(f.kind, FieldKind::Secret) {
        if raw.trim().is_empty() {
            String::new()
        } else {
            "••••••".to_string()
        }
    } else {
        raw
    };
    FormField {
        key: f.key.to_string(),
        label: f.label.to_string(),
        value,
        help: f.help.to_string(),
        kind,
        options,
        // 分区不可热更新 = 改完要重启，与卡片上的「需重启」提示同源。
        restart: !f.section.is_hot(),
        readonly: false,
    }
}

/// 动态候选项的解析（领域列表 / 已有档案 / 内置预设）。
///
/// 放在装配层而不是 `config_schema` 里，是因为它要读 `domains/` 目录——
/// 那是装配层的知识，不是配置元数据的知识。
pub fn pick_options(cfg: &AppConfig, from: PickSource) -> Vec<String> {
    from.options(cfg)
}

// ---------------------------------------------------------------------------
// 组件声明的页
// ---------------------------------------------------------------------------

/// 把组件声明的视图翻成 [`PageSpec`]。
///
/// 校验四条（都只**拒绝**、不修正）：
/// 1. id 不得占用宿主页（否则"配置在哪"会随装载顺序漂移）；
/// 2. id 必须是 `<命名空间>.<页名>`，且命名空间等于组件 id 的前缀；
/// 3. id 不得重复（后到者丢，不静默顶替）；
/// 4. 行内动作必须在 [`ACTIONS`] 里（动作名属于宿主，组件只能引用）。
pub fn from_component_views(
    views: &[wasm_host::ComponentView],
) -> (Vec<PageSpec>, Vec<String>) {
    let mut out: Vec<PageSpec> = Vec::new();
    let mut rejects: Vec<String> = Vec::new();
    for v in views {
        if ids::is_host_page(&v.id) {
            rejects.push(format!("组件 `{}` 试图声明宿主页 `{}`（已拒绝）", v.component, v.id));
            continue;
        }
        let Some(prefix) = v.id.rsplit_once('.') else {
            rejects.push(format!(
                "组件 `{}` 的页 id `{}` 缺少页名（应是 `{}.页名`）",
                v.component, v.id, v.component
            ));
            continue;
        };
        if prefix.0 != v.component {
            rejects.push(format!(
                "组件 `{}` 的页 id `{}` 命名空间不符（应是 `{}.页名`）",
                v.component, v.id, v.component
            ));
            continue;
        }
        if out.iter().any(|p| p.id == v.id) {
            rejects.push(format!("页 id `{}` 重复声明（保留先到者）", v.id));
            continue;
        }

        let mut blocks = Vec::new();
        for b in &v.blocks {
            match convert_block(b) {
                Ok(block) => {
                    // 未知动作就地降级成"不可点"，并把原因交回去。
                    for r in unknown_actions(&block) {
                        rejects.push(format!("页 `{}` 引用了未登记的动作 `{r}`（已丢弃）", v.id));
                    }
                    blocks.push(strip_unknown_actions(block));
                }
                Err(e) => rejects.push(format!("页 `{}` 的块被拒绝：{e}", v.id)),
            }
        }

        out.push(PageSpec {
            id: v.id.clone(),
            title: if v.title.trim().is_empty() { v.id.clone() } else { v.title.clone() },
            desc: v.desc.clone(),
            icon: v.icon.clone(),
            // 组件页不许挤进宿主页的固定位置上：与宿主页同序时往后挪一，
            // 保证"宿主骨架的顺序"永远由宿主决定。
            order: free_order(v.order),
            owner: wpa_ui_model::PageOwner::Component,
            source: v.component.clone(),
            blocks,
            empty: "该组件的这一页暂无数据".into(),
        });
    }
    out.sort_by(|a, b| a.order.cmp(&b.order).then_with(|| a.id.cmp(&b.id)));
    (out, rejects)
}

/// 组件声明的 order 若与宿主页的基准位冲突，顺移一位。
///
/// 不比"最小可用空位"更聪明：过度分配会让"我以为它排在第三"变成玄学。
fn free_order(order: u32) -> u32 {
    if ORDER.iter().any(|(_, o)| *o == order) {
        order + 1
    } else {
        order
    }
}

fn convert_block(b: &wasm_host::ViewBlock) -> Result<Block, String> {
    Ok(match b {
        wasm_host::ViewBlock::Stats(v) => Block::Stats(
            v.iter()
                .map(|s| Stat { label: s.label.clone(), value: s.value.clone(), hint: s.hint.clone() })
                .collect(),
        ),
        wasm_host::ViewBlock::Entries(v) => Block::Entries(v.iter().map(convert_row).collect()),
        wasm_host::ViewBlock::Table { columns, rows } => Block::Table {
            columns: columns
                .iter()
                .map(|c| Column { key: c.key.clone(), label: c.label.clone(), weight: c.weight })
                .collect(),
            rows: rows.iter().map(convert_row).collect(),
        },
        wasm_host::ViewBlock::Form(v) => Block::Form(
            v.iter()
                .map(|f| FormField {
                    key: f.key.clone(),
                    label: f.label.clone(),
                    value: String::new(),
                    help: f.help.clone(),
                    kind: f.kind.clone(),
                    options: f.options.clone(),
                    restart: f.restart,
                    readonly: false,
                })
                .collect(),
        ),
        wasm_host::ViewBlock::Board(v) => Block::Board(
            v.iter()
                .map(|l| Lane {
                    id: l.id.clone(),
                    title: l.title.clone(),
                    rows: l.rows.iter().map(convert_row).collect(),
                })
                .collect(),
        ),
    })
}

fn convert_row(r: &wasm_host::ViewRow) -> Row {
    Row {
        key: r.key.clone(),
        cells: r.cells.clone(),
        tone: Tone::parse(&r.tone),
        actions: r.actions.clone(),
    }
}

/// 收集块里所有未登记的动作名（用于拒因）。
fn unknown_actions(b: &Block) -> Vec<String> {
    rows_of(b)
        .flat_map(|r| r.actions.iter())
        .filter(|a| !is_known_action(a))
        .cloned()
        .collect()
}

/// 把块里未登记的动作清空：宁可不可点，也不给一个点了没反应的假按钮。
fn strip_unknown_actions(b: Block) -> Block {
    fn fix(rows: Vec<Row>) -> Vec<Row> {
        rows.into_iter()
            .map(|mut r| {
                r.actions.retain(|a| is_known_action(a));
                r
            })
            .collect()
    }
    match b {
        Block::Entries(v) => Block::Entries(fix(v)),
        Block::Table { columns, rows } => Block::Table { columns, rows: fix(rows) },
        Block::Board(v) => Block::Board(
            v.into_iter()
                .map(|mut l| {
                    l.rows = fix(l.rows);
                    l
                })
                .collect(),
        ),
        other => other,
    }
}

fn rows_of(b: &Block) -> Box<dyn Iterator<Item = &Row> + '_> {
    match b {
        Block::Entries(v) => Box::new(v.iter()),
        Block::Table { rows, .. } => Box::new(rows.iter()),
        Block::Board(v) => Box::new(v.iter().flat_map(|l| l.rows.iter())),
        _ => Box::new(std::iter::empty()),
    }
}

/// 组装整页清单：宿主页在前，组件页按 order 插入，冲突写进告警。
pub fn build(
    snap: &Snapshot,
    cfg: &AppConfig,
    views: &[wasm_host::ComponentView],
) -> (Vec<PageSpec>, Vec<String>) {
    let mut pages = host_pages(snap, cfg);
    let (mut from_components, rejects) = from_component_views(views);
    pages.append(&mut from_components);
    pages.sort_by(|a, b| a.order.cmp(&b.order).then_with(|| a.id.cmp(&b.id)));
    (pages, rejects)
}

// ---------------------------------------------------------------------------
// 小工具
// ---------------------------------------------------------------------------

/// 毫秒时间戳 → `YYYY-MM-DD HH:MM`（UTC+8 近似）。
///
/// 不引时间库：只需要"人能看懂"的一行，20 行算术比一个依赖便宜。
pub fn format_time(ms: u64) -> String {
    if ms == 0 {
        return "-".to_string();
    }
    let secs = (ms / 1000) as i64 + 8 * 3600;
    let days = secs.div_euclid(86_400);
    let tod = secs.rem_euclid(86_400);
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = y + if m <= 2 { 1 } else { 0 };
    format!("{y:04}-{m:02}-{d:02} {:02}:{:02}", tod / 3600, (tod % 3600) / 60)
}
