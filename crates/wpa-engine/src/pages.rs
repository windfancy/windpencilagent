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

/// 宿主页允许的行内/页级动作。
///
/// **组件只能引用这里已有的名字**：`from_component_views` 会把不在表内的动作
/// 直接丢弃并记一条拒因。否则一个第三方组件只要写 `action = "file.delete_all"`，
/// 前端就可能把它接到某个真实处理器上——动作名属于宿主，不属于组件。
///
/// 命名规则：`<对象>.<动词>`，对象是页面的数据属主（会话/领域/空间/模型/组件）。
/// 动词只允许**低风险且可逆**的那几种；破坏性动作（删领域、删空间）在表里，
/// 但前端必须先弹确认——名字能登记，不等于点了就执行。
pub const ACTIONS: &[(&str, &str)] = &[
    // —— 会话（数据在 base-store）——
    ("session.new", "新会话"),
    ("session.open", "打开"),
    ("session.delete", "删除"),
    ("session.export", "导出"),
    // —— 任务板（数据在 core.todo 组件）——
    ("todo.add", "新增"),
    ("todo.toggle", "切换完成"),
    ("todo.remove", "删除"),
    // —— 记忆（数据在 core.memory 组件）——
    ("memory.append", "追加"),
    ("memory.load", "载入"),
    // —— 技能（数据在 domains/<id>/skills）——
    ("skill.import", "导入"),
    ("skill.toggle", "启用/停用"),
    ("skill.remove", "移除"),
    // —— 领域（数据在 domains/<id>/domain.toml）——
    ("domain.activate", "启用"),
    ("domain.create", "新建"),
    ("domain.delete", "删除"),
    ("domain.edit", "编辑说明书"),
    ("domain.save", "保存"),
    ("domain.toggle-component", "引用组件"),
    ("domain.toggle-skill", "引用技能"),
    ("domain.ext-add", "添加扩展"),
    ("domain.ext-remove", "移除扩展"),
    ("domain.kb-add", "添加知识库"),
    ("domain.kb-remove", "移除知识库"),
    // —— 空间（数据在 spaces/<name>/）——
    ("space.activate", "切换"),
    ("space.create", "新建"),
    ("space.edit", "编辑"),
    ("space.delete", "删除"),
    ("space.save", "保存"),
    ("space.pick-dir", "选目录"),
    ("space.open-dir", "打开目录"),
    ("space.init-dir", "初始化"),
    // —— 配置（数据在 config.toml）——
    ("config.save", "保存"),
    // —— 模型档案（数据在 [[llm.profiles]]）——
    ("model.use", "启用"),
    ("model.test", "测试"),
    ("model.new", "新建"),
    ("model.edit", "编辑"),
    ("model.save", "保存"),
    ("model.delete", "删除"),
    // —— 组件运行时（数据在 components/ 目录）——
    ("components.rescan", "重新扫描"),
    ("components.open-dir", "打开目录"),
    ("components.install", "安装"),
    ("components.enable", "启用"),
    ("components.disable", "停用"),
    ("components.uninstall", "卸载"),
    ("components.reset-breaker", "复位熔断"),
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
        model_page(snap, cfg),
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
    // 对话页的页头只放一个动作：换会话。其余（导出、删除）属于会话页。
    .action("session.new")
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
    .action("session.new")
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
        // 打开 / 导出 / 删除都挂在行上：删会话是破坏性的，前端必须二次确认；
        // 导出是"把这一轮对话存成文件"，以前只有手写会话页有按钮，删页后漏了。
        actions: vec![
            "session.open".into(),
            "session.export".into(),
            "session.delete".into(),
        ],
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
    .action("domain.create")
    .when_empty("domains/ 下还没有领域");

    // 新建：只收 id 与显示名。组件/说明书建完再填——一次性要七八个字段的表单
    // 会让"新建"看起来很重，而实际常用路径是"照着一个近似的改"。
    if matches!(snap.sel.domain.as_deref(), Some("")) {
        return page
            .with(Block::Text {
                title: "新建领域".into(),
                body: "id 只能用小写字母、数字、连字符，落盘为 domains/<id>/。".into(),
            })
            .with(Block::form_submit(
                vec![
                    FormField::new("id", "领域 id", String::new(), "text"),
                    FormField::new("name", "显示名", String::new(), "text"),
                ],
                "domain.create",
            ));
    }

    // 选中项：显式选中 > 当前激活 > 第一条。
    // 三级回落是为了"打开页面就有东西可看"，而不是必须先点一下表格。
    let target = snap
        .sel
        .domain
        .clone()
        .or_else(|| snap.domains.iter().find(|d| d.active).map(|d| d.id.clone()))
        .or_else(|| snap.domains.first().map(|d| d.id.clone()));
    let Some(d) = target.as_ref().and_then(|id| snap.domains.iter().find(|x| &x.id == id)) else {
        return page;
    };

    let title = if d.name.is_empty() { d.id.clone() } else { d.name.clone() };
    let mut fields = vec![
        FormField::new("persona", "角色", d.persona.clone(), "text").multiline(5),
        FormField::new("workflow", "工作范式", d.workflow_text.clone(), "text").multiline(5),
        FormField::new("constraints", "边界", d.constraints_text.clone(), "text").multiline(4),
    ];

    // 组件/技能引用：多选在当前渲染器里只能表达成"一组布尔字段"。
    // 视觉上退化成复选框列表（不再是 chip），但勾选语义与写回 domain.toml 的
    // 行为一致——这是本轮明确接受的裁剪，不是遗漏。
    let mut comp_ids = d.components.clone();
    for c in &snap.components {
        if !comp_ids.contains(&c.id) {
            comp_ids.push(c.id.clone());
        }
    }
    for id in comp_ids {
        let on = d.components.iter().any(|x| x == &id);
        let help = snap
            .components
            .iter()
            .find(|c| c.id == id)
            .map(|c| format!("{} 个工具 · {}", c.tools, c.world))
            .unwrap_or_else(|| "未装载（勾着也会是空工具面）".to_string());
        fields.push(FormField {
            key: format!("component:{id}"),
            label: format!("组件 {id}"),
            value: on.to_string(),
            kind: "boolean".into(),
            help,
            ..Default::default()
        });
    }
    let mut skill_names = d.skills.clone();
    for s in &snap.skills {
        if !skill_names.contains(&s.name) {
            skill_names.push(s.name.clone());
        }
    }
    for name in skill_names {
        let on = d.skills.iter().any(|x| x == &name);
        fields.push(FormField {
            key: format!("skill:{name}"),
            label: format!("技能 {name}"),
            value: on.to_string(),
            kind: "boolean".into(),
            ..Default::default()
        });
    }

    page = page.with(Block::Text {
        title: format!("说明书 · {title}"),
        body: "三段自然语言会被原样读进系统提示词。改完点本块下方的按钮保存。".into(),
    });
    page = page.with(Block::form_submit(fields, "domain.save"));

    // 知识与扩展工具：表格 + 行内「移除」，表下各一张「新增」表单。
    //
    // 为什么"加一行"是追加表单而不是表格内联编辑：渲染器只有行级动作，没有
    // 格内输入框。追加表单还顺带把校验放在看得见的地方——填错是被表单拒绝，
    // 而不是写出一个到装载期才报错的声明。
    //
    // 两张表都**不**做"空表就不画"：空表要能看见"还没有"，否则第一条永远
    // 加不进去（表单得一直在）。
    page = page.with(Block::Text {
        title: "知识库".into(),
        body: "领域要用的外部数据（漏洞库、词表、向量集）。这里只登记「哪座库、在哪、干什么用」，读写走 kb 组工具。".into(),
    });
    page = page.with(Block::Table {
        columns: vec![
            Column { key: "kind".into(), label: "类型".into(), weight: 2 },
            Column { key: "loc".into(), label: "位置".into(), weight: 4 },
            Column { key: "use".into(), label: "用途".into(), weight: 4 },
            Column { key: "entries".into(), label: "条目".into(), weight: 3 },
        ],
        rows: d.kb.iter().map(kb_row).collect(),
    });
    page = page.with(Block::form_submit(
        vec![
            FormField {
                key: "kb.kind".into(),
                label: "类型".into(),
                value: "file".into(),
                kind: "choice".into(),
                options: vec![
                    "file".into(),
                    "csv".into(),
                    "md".into(),
                    "sqlite".into(),
                    "vector".into(),
                ],
                help: "拿不准就用 file：条目数按非空行统计".into(),
                ..Default::default()
            },
            FormField {
                help: "相对领域目录（如 kb/dict.csv），或 domains/<id>/… 相对数据根".into(),
                ..FormField::new("kb.location", "位置", String::new(), "path")
            },
            FormField::new("kb.purpose", "用途", String::new(), "text"),
            FormField {
                help: "查回来长什么样，如 id,title,cve_id——给模型看的，不参与解析".into(),
                ..FormField::new("kb.format", "数据样例", String::new(), "text")
            },
        ],
        "domain.kb-add",
    ));

    page = page.with(Block::Text {
        title: "扩展工具".into(),
        body: "领域私有的本机程序（不进 plugins/、不进全局注册表）。只填路径就是零参工具；要带参数，先在 domain.toml 写 args/params 再回本页改风险。".into(),
    });
    page = page.with(Block::Table {
        columns: vec![
            Column { key: "name".into(), label: "名称".into(), weight: 3 },
            Column { key: "path".into(), label: "程序".into(), weight: 4 },
            Column { key: "state".into(), label: "状态".into(), weight: 2 },
            Column { key: "tools".into(), label: "产出工具".into(), weight: 3 },
        ],
        rows: d.external.iter().map(external_row).collect(),
    });
    page = page.with(Block::form_submit(
        vec![
            FormField {
                key: "ext.kind".into(),
                label: "类型".into(),
                value: "exe".into(),
                kind: "choice".into(),
                options: vec!["exe".into(), "declarative".into()],
                help: "exe = 直接登记一个本机程序".into(),
                ..Default::default()
            },
            FormField {
                help: "相对领域目录或绝对路径；带空格的路径不用加引号".into(),
                ..FormField::new("ext.path", "程序路径", String::new(), "path")
            },
            FormField::new("ext.name", "显示名", String::new(), "text"),
            FormField::new("ext.usage", "使用说明", String::new(), "text").multiline(3),
            FormField {
                help: "工具名前缀，空 = ext；最终名为 <命名空间>.<文件名>".into(),
                ..FormField::new("ext.namespace", "命名空间", String::new(), "text")
            },
            FormField {
                key: "ext.risk".into(),
                label: "风险档".into(),
                value: "high".into(),
                kind: "choice".into(),
                options: vec!["low".into(), "medium".into(), "high".into(), "critical".into()],
                help: "外部程序默认 high：仍走审批链".into(),
                ..Default::default()
            },
        ],
        "domain.ext-add",
    ));
    if !d.error.is_empty() {
        page = page.with(Block::Text { title: "装载失败".into(), body: d.error.clone() });
    }
    page
}

/// 知识库一行：`key` 是声明下标（行内「移除」靠它定位）。
fn kb_row(k: &crate::domain::KbRow) -> Row {
    Row {
        key: k.index.to_string(),
        cells: vec![
            k.label.clone(),
            k.location.clone(),
            k.purpose.clone(),
            // 数不出条目时把原因写在条目列：这一列本来就是"这库有多少东西"，
            // 空着比写原因更误导。
            if k.error.is_empty() { k.entries.to_string() } else { k.error.clone() },
        ],
        tone: if k.error.is_empty() { Tone::Muted } else { Tone::Error },
        actions: vec!["domain.kb-remove".into()],
    }
}

/// 扩展工具一行：`key` 是声明下标。
fn external_row(e: &crate::domain::ExternalRow) -> Row {
    Row {
        key: e.index.to_string(),
        cells: vec![
            e.name.clone(),
            e.path.clone(),
            if e.exists {
                "就绪".into()
            } else if e.error.is_empty() {
                "不可用".into()
            } else {
                e.error.clone()
            },
            if e.tools.is_empty() { "-".into() } else { e.tools.join(", ") },
        ],
        tone: if e.exists { Tone::Ok } else { Tone::Error },
        actions: vec!["domain.ext-remove".into()],
    }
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
        // 三个动作都挂在行上：当前领域那一行的"启用"前端会置灰，不靠数据层过滤
        // （数据层过滤会让同一行的按钮数量随状态变化，表格会跳）。
        actions: vec![
            "domain.activate".into(),
            "domain.edit".into(),
            "domain.delete".into(),
        ],
    }
}

fn space(snap: &Snapshot) -> PageSpec {
    let mut page = PageSpec::host(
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
    .action("space.create")
    .when_empty("还没有工作区");

    // 新建：名称即目录名，工作目录可以先空着（空 = 用空间自己的数据目录）。
    if matches!(snap.sel.space.as_deref(), Some("")) {
        return page
            .with(Block::Text {
                title: "新建空间".into(),
                body: "空间名会作为目录名；工作目录建完在下方「编辑」里设。".into(),
            })
            .with(Block::form_submit(
                vec![
                    FormField::new("name", "空间名", String::new(), "text"),
                    FormField::new("note", "说明", String::new(), "text"),
                ],
                "space.create",
            ));
    }

    let target = snap
        .sel
        .space
        .clone()
        .or_else(|| snap.spaces.iter().find(|s| s.active).map(|s| s.name.clone()));
    let Some(s) = target.as_ref().and_then(|n| snap.spaces.iter().find(|x| &x.name == n)) else {
        return page;
    };

    page = page.with(Block::Text {
        title: format!("空间 · {}", s.name),
        body: if s.active {
            "这是当前空间：保存后会重建装配（工具面重新计算）。".to_string()
        } else {
            "不是当前空间：保存后，下次切过来时生效。".to_string()
        },
    });
    page.with(Block::form_submit(
        vec![
            // 名称是身份：改名等于换一个空间，所以编辑态只读。
            FormField {
                key: "name".into(),
                label: "空间名".into(),
                value: s.name.clone(),
                kind: "text".into(),
                readonly: true,
                help: "空间名是目录名，不可在此改名".into(),
                ..Default::default()
            },
            FormField::new("cwd", "工作目录", s.cwd.clone(), "dir"),
            FormField::new("whitelist", "工具白名单", s.whitelist.join("\n"), "items").multiline(4),
            FormField {
                key: "permission".into(),
                label: "权限模式".into(),
                value: s.permission.clone(),
                kind: "choice".into(),
                options: vec!["global".into(), "unrestricted".into()],
                help: "global = 继承全局授权；unrestricted = 完全访问".into(),
                ..Default::default()
            },
            FormField {
                key: "sandbox".into(),
                label: "沙箱".into(),
                value: s.sandbox.clone(),
                kind: "choice".into(),
                options: vec!["off".into(), "on".into()],
                ..Default::default()
            },
            FormField {
                key: "high_risk".into(),
                label: "高风险工具".into(),
                value: s.high_risk.clone(),
                kind: "choice".into(),
                options: vec!["domain".into(), "on".into(), "off".into()],
                help: "domain = 跟随领域声明；on = 全部放行；off = 全部拦下".into(),
                ..Default::default()
            },
        ],
        "space.save",
    ))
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
        // 切换空间会重建装配，属"重"操作；编辑会选中该空间让下方表单预填。
        actions: vec![
            "space.activate".into(),
            "space.edit".into(),
            "space.init-dir".into(),
            "space.delete".into(),
            "space.open-dir".into(),
        ],
    }
}

/// 「组件与能力」：装了什么（组件表）+ 模型能调到什么（工具表）。
///
/// 合并成一页的理由：两张表回答的是同一个问题——"这套装配给了我什么"。
/// 分两页时用户要来回对照"这个工具是谁提供的"。
///
/// 组件表是**文件 + 装配**两面的合成（见 `components_admin::rows`）：
/// 停用的、坏掉的也要在表里，否则用户会遇到"我明明停用了，界面却没变化"。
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

    let on = snap.components.iter().filter(|c| c.enabled && c.broken.is_none()).count();
    let off = snap.components.iter().filter(|c| !c.enabled).count();
    let bad = snap.components.iter().filter(|c| c.enabled && c.broken.is_some()).count();
    let mut stats = vec![
        Stat { label: "启用".into(), value: on.to_string(), hint: String::new() },
        Stat { label: "工具".into(), value: snap.tool_count.to_string(), hint: String::new() },
    ];
    if off > 0 {
        stats.push(Stat {
            label: "停用".into(),
            value: off.to_string(),
            hint: "改回文件名即可启用".into(),
        });
    }
    if bad > 0 {
        stats.push(Stat {
            label: "损坏".into(),
            value: bad.to_string(),
            hint: "清单缺失或与二进制不符".into(),
        });
    }

    PageSpec::host(
        ids::COMPONENTS,
        "组件与能力",
        "一个 .wasm 就是一个组件：装进来即启用，停用即改名，卸载移入 _removed。",
        "plug",
        order_of(ids::COMPONENTS),
    )
    .with(Block::Stats(stats))
    .with(Block::Table {
        columns: vec![
            Column { key: "id".into(), label: "组件".into(), weight: 4 },
            Column { key: "world".into(), label: "世界".into(), weight: 1 },
            Column { key: "caps".into(), label: "能力".into(), weight: 3 },
            Column { key: "tools".into(), label: "工具".into(), weight: 1 },
            Column { key: "views".into(), label: "页面".into(), weight: 1 },
            Column { key: "state".into(), label: "状态".into(), weight: 3 },
        ],
        rows: snap.components.iter().map(component_row).collect(),
    })
    .with(Block::Text {
        title: "能装什么".into(),
        body: "组件从 components/ 装载；安装会先校验清单（没有清单的裸 wasm 装进来只会\n\
               变成「点了没反应」）。停用是可逆的：把 .wasm.disabled 改回 .wasm 即可。"
            .into(),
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
    .action("components.rescan")
    .action("components.open-dir")
    .action("components.install")
    .when_empty("组件目录里还没有 .wasm：点「安装」选一个，或「打开目录」把文件放进去")
}

fn component_row(c: &ComponentRow) -> Row {
    let state = if !c.enabled {
        "已停用".to_string()
    } else if let Some(err) = &c.broken {
        format!("损坏：{err}")
    } else if c.breaker == "open" {
        "熔断中".to_string()
    } else if c.breaker == "half-open" {
        "半开探测".to_string()
    } else {
        "运行中".to_string()
    };
    let tone = if !c.enabled {
        Tone::Muted
    } else if c.broken.is_some() || c.breaker == "open" {
        Tone::Error
    } else {
        Tone::Ok
    };

    // 动作按状态给：停用的只能启用/卸载；启用中的可以停用/卸载；
    // 熔断中的额外给一个"复位"——那是唯一能让它立刻恢复的操作。
    let mut actions: Vec<String> = Vec::new();
    if c.enabled {
        actions.push("components.disable".into());
    } else {
        actions.push("components.enable".into());
    }
    if c.breaker == "open" || c.breaker == "half-open" {
        actions.push("components.reset-breaker".into());
    }
    actions.push("components.uninstall".into());

    Row {
        key: c.id.clone(),
        cells: vec![
            format!("{} ({})", c.name, c.id),
            if c.world.is_empty() { "-".into() } else { c.world.clone() },
            if c.caps.is_empty() { "-".into() } else { c.caps.join(", ") },
            c.tools.to_string(),
            c.views.to_string(),
            state,
        ],
        tone,
        actions,
    }
}

/// 模型页：档案表（选/测/编/删）+ 选中档案的编辑表单 + 这一页的配置项。
///
/// 档案不是配置项：它是一份可增删的实体，所以有独立表格与动作；
/// 而"温度、轮数"这类是全局行为，仍走下面的卡片。
fn model_page(snap: &Snapshot, cfg: &AppConfig) -> PageSpec {
    let cols = vec![
        Column { key: "name".into(), label: "档案".into(), weight: 3 },
        Column { key: "model".into(), label: "模型".into(), weight: 3 },
        Column { key: "ctx".into(), label: "上下文".into(), weight: 2 },
        Column { key: "flags".into(), label: "能力".into(), weight: 3 },
        Column { key: "state".into(), label: "状态".into(), weight: 2 },
    ];
    let rows: Vec<Row> = snap
        .models
        .iter()
        .map(|m| {
            let mut flags = Vec::new();
            if m.tools_ok {
                flags.push("工具");
            }
            if m.vision {
                flags.push("视觉");
            }
            Row {
                key: m.name.clone(),
                cells: vec![
                    m.name.clone(),
                    m.model.clone(),
                    m.context_window.to_string(),
                    if flags.is_empty() { "-".into() } else { flags.join(" / ") },
                    match (m.active, m.enabled) {
                        (true, _) => "生效中".into(),
                        (false, false) => "已停用".into(),
                        _ => "待命".into(),
                    },
                ],
                tone: if m.active {
                    Tone::Ok
                } else if !m.enabled {
                    Tone::Muted
                } else {
                    Tone::Warn
                },
                actions: vec![
                    "model.use".into(),
                    "model.test".into(),
                    "model.edit".into(),
                    "model.delete".into(),
                ],
            }
        })
        .collect();

    let mut page = PageSpec::host(
        ids::CFG_MODEL,
        "模型",
        "可插拔的模型档案：一份档案 = 一个厂商 + 一个模型 + 凭证。",
        "model",
        order_of(ids::CFG_MODEL),
    )
    .with(Block::Table { columns: cols, rows })
    // 新建档案不是"配置项"，不能塞进卡片，所以是页级动作。
    .action("model.new")
    .when_empty("还没有模型档案");

    if let Some(sel) = snap.sel.model.as_deref() {
        let editing = !sel.is_empty();
        let p = cfg.llm.profiles.iter().find(|p| p.name == sel);
        let val = |f: fn(&base_llm::LlmProfile) -> String| p.map(f).unwrap_or_default();
        // 密钥只显示"已设置"：真值不出宿主，改的时候整串覆盖。
        let key_shown = p
            .and_then(|p| p.api_key.as_ref())
            .map(|k| if k.trim().is_empty() { String::new() } else { "••••••".to_string() })
            .unwrap_or_default();
        let fields = vec![
            FormField {
                key: "name".into(),
                label: "档案名".into(),
                value: sel.to_string(),
                kind: "text".into(),
                readonly: editing,
                help: "档案名是唯一标识；改名等于新建一条".into(),
                ..Default::default()
            },
            FormField {
                key: "driver".into(),
                label: "驱动".into(),
                value: if editing { val(|p| p.driver.clone()) } else { "openai".into() },
                kind: "choice".into(),
                options: vec!["openai".into(), "anthropic".into(), "gemini".into()],
                ..Default::default()
            },
            FormField::new(
                "base_url",
                "接口地址",
                if editing { val(|p| p.base_url.clone()) } else { String::new() },
                "text",
            ),
            FormField::new(
                "model",
                "模型名",
                if editing { val(|p| p.model.clone()) } else { String::new() },
                "text",
            ),
            FormField {
                key: "api_key".into(),
                label: "密钥".into(),
                value: key_shown,
                kind: "secret".into(),
                help: "已设置时显示为圆点；保持圆点不变 = 不改".into(),
                ..Default::default()
            },
            FormField::new(
                "context_window",
                "上下文窗口",
                if editing { val(|p| p.context_window.unwrap_or(32000).to_string()) } else { "32000".into() },
                "int",
            ),
            FormField {
                key: "supports_tools".into(),
                label: "支持工具调用".into(),
                value: if editing { val(|p| p.supports_tools.unwrap_or(true).to_string()) } else { "true".into() },
                kind: "boolean".into(),
                ..Default::default()
            },
            FormField {
                key: "vision".into(),
                label: "支持视觉".into(),
                value: if editing { val(|p| p.supports_vision.unwrap_or(false).to_string()) } else { "false".into() },
                kind: "boolean".into(),
                ..Default::default()
            },
            FormField {
                key: "enabled".into(),
                label: "启用".into(),
                value: if editing { val(|p| p.enabled.to_string()) } else { "true".into() },
                kind: "boolean".into(),
                help: "停用的档案不进 fallback 链".into(),
                ..Default::default()
            },
        ];
        page = page.with(Block::Text {
            title: if editing { format!("编辑档案 · {sel}") } else { "新建档案".into() },
            body: "字段值取自当前配置；保存时以表单里的为准。".into(),
        });
        page = page.with(Block::form_submit(fields, "model.save"));
    } else {
        page = page.with(Block::Text {
            title: "编辑档案".into(),
            body: "点表格里某一行的「编辑」在这里改；点右上角「新建」加一份。".into(),
        });
    }

    // 这一页自己的配置项（温度、轮数等）仍按卡片渲染。
    for card in cards() {
        if card.page != ConfigPage::Model {
            continue;
        }
        let fields: Vec<FormField> = card.fields.iter().map(|f| form_field(cfg, f)).collect();
        page = page.with(Block::Text {
            title: card.title.to_string(),
            body: card.desc.to_string(),
        });
        page = page.with(Block::form_submit(fields, "config.save"));
    }
    page
}

/// 其余三个配置页从同一张卡片表按 `ConfigPage` 过滤出来。
///
/// 一个函数画三页，是因为这四页结构完全相同（标题 + 若干卡片，卡片里是表单）。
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
        // 每张卡一个提交按钮，但落盘是"这一页的改动一起写"：草稿按页归集，
        // 一张卡存完另一张卡的输入不会被丢。
        out = out.with(Block::form_submit(fields, "config.save"));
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
        FieldKind::Path { dir } => (
            // 目录与文件分开：同一个「…」按钮，弹的对话框不一样（选 exe 与选
            // 工作目录不能共用一个对话框，否则有一边永远选不对）。
            if *dir { "dir" } else { "path" }.to_string(),
            Vec::new(),
        ),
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
    // 列表类字段一行一条，单行输入框里编辑多行条目等于让人用逗号猜语法。
    let lines = if matches!(f.kind, FieldKind::List) { 4 } else { 0 };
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
        lines,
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

        // 页级动作与行内动作同一套规则：只留宿主登记过的名字。
        // 去重是因为"同一页声明两次新增"只会让前端画两个一模一样的按钮。
        let mut actions: Vec<String> = Vec::new();
        for a in &v.actions {
            if !is_known_action(a) {
                rejects.push(format!("页 `{}` 引用了未登记的动作 `{a}`（已丢弃）", v.id));
            } else if !actions.contains(a) {
                actions.push(a.clone());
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
            actions,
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
        // 组件表单可以带提交动作（1.4 起）。动作名同样过白名单：不在表内
        // 就地降级成只读表单，一个 payload 也不外传。提交后走的是宿主的
        // 动作路由，最终仍落到组件自己的工具上——风险分级与审计不绕过。
        wasm_host::ViewBlock::Form { fields, submit } => Block::Form {
            fields: fields
                .iter()
                .map(|f| FormField {
                    key: f.key.clone(),
                    label: f.label.clone(),
                    value: String::new(),
                    help: f.help.clone(),
                    kind: f.kind.clone(),
                    options: f.options.clone(),
                    restart: f.restart,
                    readonly: false,
                    lines: 0,
                })
                .collect(),
            submit: submit.clone(),
        },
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
    let mut out: Vec<String> = rows_of(b)
        .flat_map(|r| r.actions.iter())
        .filter(|a| !is_known_action(a))
        .cloned()
        .collect();
    if let Block::Form { submit: Some(a), .. } = b {
        if !is_known_action(a) {
            out.push(a.clone());
        }
    }
    out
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
        Block::Form { fields, submit } => Block::Form {
            fields,
            submit: submit.filter(|a| is_known_action(a)),
        },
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::snapshot::{ModelRow, PageSel, SkillRow, ToolRow};

    /// **页面里出现的每一个动作都必须登记过**。
    ///
    /// `every_registered_action_is_implemented` 守的是"登记了要能跑"；这条守反方向：
    /// 页面拼出来的动作（行按钮、页级按钮、表单提交）如果没登记，用户点下去只会
    /// 看到「尚未接线」——按钮在、但按了没用。两类断点都要测。
    #[test]
    fn every_action_a_page_can_render_is_registered() {
        // 每种行都给一条：空数据时页面不产生按钮，测不到。
        let snap = Snapshot {
            model: "m".into(),
            space: "默认空间".into(),
            tool_count: 1,
            tools: vec![ToolRow {
                name: "core.read".into(),
                group: "g".into(),
                risk: "low".into(),
                description: "读文件".into(),
            }],
            spaces: vec![SpaceRow {
                name: "默认空间".into(),
                active: true,
                root: "D:/ws".into(),
                permission: "read".into(),
                ..Default::default()
            }],
            skills: vec![SkillRow {
                id: "s1".into(),
                name: "技能".into(),
                enabled: true,
                installed: true,
                status: "可用".into(),
                ..Default::default()
            }],
            domains: vec![DomainCardRow {
                id: "d1".into(),
                name: "领域".into(),
                active: true,
                ..Default::default()
            }],
            models: vec![ModelRow {
                name: "m".into(),
                model: "gpt".into(),
                base_url: "https://api.example.com".into(),
                active: true,
                enabled: true,
                ..Default::default()
            }],
            sessions: vec![SessionRow {
                id: "s1".into(),
                title: "会话".into(),
                ..Default::default()
            }],
            components: vec![
                ComponentRow {
                    id: "core.todo".into(),
                    name: "任务板".into(),
                    version: "0.1.0".into(),
                    abi: "wt@1.0.0".into(),
                    world: "full".into(),
                    tools: 2,
                    views: 1,
                    enabled: true,
                    broken: None,
                    caps: vec!["kv".into()],
                    breaker: "closed".into(),
                },
                ComponentRow {
                    id: "core.off".into(),
                    name: "停用的".into(),
                    enabled: false,
                    ..Default::default()
                },
                ComponentRow {
                    id: "core.bad".into(),
                    name: "坏的".into(),
                    enabled: true,
                    broken: Some("缺少清单".into()),
                    ..Default::default()
                },
                ComponentRow {
                    id: "core.tripped".into(),
                    name: "熔断的".into(),
                    enabled: true,
                    breaker: "open".into(),
                    ..Default::default()
                },
            ],
            sel: PageSel {
                domain: Some("d1".into()),
                space: Some("默认空间".into()),
                model: Some("m".into()),
            },
            ..Default::default()
        };
        let cfg = crate::config::AppConfig::default();
        let (pages, _rejects) = build(&snap, &cfg, &[]);
        assert!(pages.len() >= 9, "宿主页至少 9 页，实际 {}", pages.len());

        let mut checked = 0usize;
        let mut missing: Vec<String> = Vec::new();
        for page in &pages {
            for a in &page.actions {
                checked += 1;
                if !is_known_action(a) {
                    missing.push(format!("{} 页级 {a}", page.id));
                }
            }
            for block in &page.blocks {
                match block {
                    Block::Table { rows, .. } | Block::Entries(rows) => {
                        for row in rows {
                            for a in &row.actions {
                                checked += 1;
                                if !is_known_action(a) {
                                    missing.push(format!("{} 行 {} 的 {a}", page.id, row.key));
                                }
                            }
                        }
                    }
                    Block::Board(lanes) => {
                        for lane in lanes {
                            for row in &lane.rows {
                                for a in &row.actions {
                                    checked += 1;
                                    if !is_known_action(a) {
                                        missing.push(format!("{} 行 {} 的 {a}", page.id, row.key));
                                    }
                                }
                            }
                        }
                    }
                    Block::Form { submit: Some(a), .. } => {
                        checked += 1;
                        if !is_known_action(a) {
                            missing.push(format!("{} 表单 {a}", page.id));
                        }
                    }
                    _ => {}
                }
            }
        }
        assert!(checked > 20, "只检查到 {checked} 个动作，用例可能没覆盖到真实页面");
        assert!(missing.is_empty(), "页面渲染了未登记的动作：{missing:#?}");
    }

    /// 组件页：三种状态（运行 / 停用 / 损坏）都要在表里，动作按状态给。
    ///
    /// 这条测试守的是"停用了却从页面消失"那类问题：页面是用户唯一能看见
    /// "装了什么"的地方，少一行就等于少一个事实。
    #[test]
    fn components_page_lists_every_state_with_matching_actions() {
        let snap = Snapshot {
            components: vec![
            ComponentRow {
                id: "core.todo".into(),
                name: "任务板".into(),
                version: "0.1.0".into(),
                abi: "wpa@1.4.0".into(),
                world: "full".into(),
                tools: 2,
                views: 1,
                enabled: true,
                broken: None,
                caps: vec!["kv".into()],
                breaker: "closed".into(),
            },
            ComponentRow {
                id: "core.off".into(),
                name: "停用的".into(),
                version: "0.1.0".into(),
                abi: "wpa@1.4.0".into(),
                world: "base".into(),
                tools: 0,
                views: 0,
                enabled: false,
                broken: None,
                caps: Vec::new(),
                breaker: String::new(),
            },
            ComponentRow {
                id: "core.bad".into(),
                name: "坏的".into(),
                version: String::new(),
                abi: String::new(),
                world: String::new(),
                tools: 0,
                views: 0,
                enabled: true,
                broken: Some("缺少清单".into()),
                caps: Vec::new(),
                breaker: String::new(),
            },
            ComponentRow {
                id: "core.tripped".into(),
                name: "熔断的".into(),
                version: "0.1.0".into(),
                abi: "wpa@1.4.0".into(),
                world: "full".into(),
                tools: 1,
                views: 0,
                enabled: true,
                broken: None,
                caps: Vec::new(),
                breaker: "open".into(),
            },
            ],
            ..Default::default()
        };

        let page = components(&snap);
        let table = page
            .blocks
            .iter()
            .find_map(|b| match b {
                Block::Table { rows, .. } => Some(rows),
                _ => None,
            })
            .expect("组件页必须有组件表");
        assert_eq!(table.len(), 4, "四种状态都要出现在表里");

        let row = |id: &str| table.iter().find(|r| r.key == id).expect("行存在");
        assert!(row("core.todo").actions.contains(&"components.disable".to_string()));
        assert!(row("core.off").actions.contains(&"components.enable".to_string()));
        assert!(
            row("core.tripped")
                .actions
                .contains(&"components.reset-breaker".to_string()),
            "熔断中的组件必须给一个能立刻恢复的按钮"
        );
        assert!(row("core.bad").cells.last().unwrap().contains("损坏"));

        for a in ["components.rescan", "components.open-dir", "components.install"] {
            assert!(page.actions.iter().any(|x| x == a), "缺少页级动作 {a}");
            assert!(is_known_action(a), "{a} 没登记进 ACTIONS");
        }
    }

    /// 领域页：选中一个领域后，表单必须带三段说明书 + 组件勾选，且提交名是 domain.save。
    #[test]
    fn domain_page_prefills_form_for_selected_domain() {
        let mut snap = Snapshot::default();
        snap.domains.push(DomainCardRow {
            id: "default".into(),
            name: "默认".into(),
            kind: "base".into(),
            persona: "你是助手".into(),
            workflow_text: "先读再改".into(),
            constraints_text: "不碰系统盘".into(),
            components: vec!["core.todo".into()],
            skills: vec!["review".into()],
            kb: vec![crate::domain::KbRow {
                index: 0,
                kind: "dir".into(),
                label: "目录".into(),
                location: "kb/".into(),
                purpose: "资料".into(),
                format: String::new(),
                entries: 2,
                error: String::new(),
            }],
            ..Default::default()
        });
        snap.sel.domain = Some("default".into());

        let page = domain(&snap);
        let form = page
            .blocks
            .iter()
            .find_map(|b| match b {
                Block::Form { fields, submit } => Some((fields, submit)),
                _ => None,
            })
            .expect("选中领域后必须有表单");
        assert_eq!(form.1.as_deref(), Some("domain.save"));
        assert!(form.0.iter().any(|f| f.key == "persona" && f.value == "你是助手"));
        assert!(form.0.iter().any(|f| f.key == "workflow" && f.value == "先读再改"));
        assert!(form.0.iter().any(|f| f.key == "component:core.todo" && f.value == "true"));
        assert!(form.0.iter().any(|f| f.key == "skill:review" && f.value == "true"));
        // 未选中的组件不能被预勾
        assert!(!form.0.iter().any(|f| f.key == "component:core.memory" && f.value == "true"));
        // 知识库：行 key = 声明下标，行内带「移除」；表下另有「添加知识库」表单
        let kb = page
            .blocks
            .iter()
            .find_map(|b| match b {
                Block::Table { rows, .. }
                    if rows.iter().any(|r| r.cells.contains(&"目录".to_string())) =>
                {
                    Some(rows)
                }
                _ => None,
            })
            .expect("知识库要以表格呈现");
        assert_eq!(kb[0].key, "0", "行实体必须是声明下标");
        assert_eq!(kb[0].actions, vec!["domain.kb-remove"], "行内要有移除动作");
        assert!(page.blocks.iter().any(|b| matches!(b, Block::Form { submit: Some(s), .. }
            if s == "domain.kb-add")));
    }

    /// 领域页在没有 KB / 扩展工具时也必须画两张「新增」表单。
    ///
    /// 上一版是 `if !d.kb.is_empty()` 才出块——那意味着第一条声明永远加不进去，
    /// 只能去改 domain.toml。空表由渲染器画「暂无数据」，块本身必须一直在。
    #[test]
    fn domain_page_offers_add_forms_even_when_lists_are_empty() {
        let mut snap = Snapshot::default();
        snap.domains.push(DomainCardRow { id: "d".into(), name: "D".into(), ..Default::default() });
        snap.sel.domain = Some("d".into());

        let page = domain(&snap);
        let submits: Vec<&str> = page
            .blocks
            .iter()
            .filter_map(|b| match b {
                Block::Form { submit: Some(s), .. } => Some(s.as_str()),
                _ => None,
            })
            .collect();
        assert!(submits.contains(&"domain.kb-add"), "缺知识库新增表单：{submits:?}");
        assert!(submits.contains(&"domain.ext-add"), "缺扩展工具新增表单：{submits:?}");
        let tables = page.blocks.iter().filter(|b| matches!(b, Block::Table { .. })).count();
        assert_eq!(tables, 3, "领域表 + 知识库表 + 扩展表，实际 {tables}");
    }

    /// 空间页：选中空间后表单预填，且名称字段只读（改名等于换一个空间）。
    #[test]
    fn space_page_prefills_form_and_keeps_name_readonly() {
        let mut snap = Snapshot::default();
        snap.spaces.push(SpaceRow {
            name: "demo".into(),
            active: true,
            cwd: "D:/work".into(),
            root: "D:/work".into(),
            whitelist: vec!["core.todo".into()],
            permission: "global".into(),
            sandbox: "off".into(),
            high_risk: "domain".into(),
            ..Default::default()
        });
        snap.sel.space = Some("demo".into());

        let page = space(&snap);
        let (fields, submit) = page
            .blocks
            .iter()
            .find_map(|b| match b {
                Block::Form { fields, submit } => Some((fields, submit)),
                _ => None,
            })
            .expect("选中空间后必须有表单");
        assert_eq!(submit.as_deref(), Some("space.save"));
        let name = fields.iter().find(|f| f.key == "name").expect("要有名称字段");
        assert!(name.readonly, "名称是身份，编辑态必须只读");
        assert!(fields.iter().any(|f| f.key == "cwd" && f.value == "D:/work"));
        assert!(fields.iter().any(|f| f.key == "whitelist" && f.value == "core.todo"));
    }

    fn view(id: &str, actions: &[&str]) -> wasm_host::ComponentView {
        wasm_host::ComponentView {
            id: id.to_string(),
            title: "T".into(),
            desc: String::new(),
            icon: String::new(),
            order: 200,
            actions: actions.iter().map(|s| s.to_string()).collect(),
            blocks: Vec::new(),
            component: "core.probe".into(),
        }
    }

    /// 组件写了一个没登记的动作名：必须丢弃并留拒因，不能画出一个点不动的按钮。
    #[test]
    fn unknown_page_action_is_dropped_with_reason() {
        let (pages, rejects) = from_component_views(&[view(
            "core.probe.page",
            &["todo.add", "file.delete_all", "todo.add"],
        )]);
        assert_eq!(pages.len(), 1);
        // 认识的留下，重复的去掉一个，不认识的一个字都不留。
        assert_eq!(pages[0].actions, vec!["todo.add"]);
        assert!(
            rejects.iter().any(|r| r.contains("file.delete_all")),
            "拒因应点名那个动作：{rejects:?}"
        );
    }

    /// 组件声明的表单提交：登记过的动作原样留下（按钮贴在输入框下面），
    /// 没登记的一律降级成只读表单——否则组件凭一个字符串就能造出"点了会写盘"的按钮。
    #[test]
    fn component_form_submit_goes_through_whitelist() {
        let mut v = view("core.probe.page", &[]);
        v.blocks = vec![
            wasm_host::ViewBlock::Form {
                fields: vec![wasm_host::ViewField {
                    key: "text".into(),
                    label: "新任务".into(),
                    help: String::new(),
                    kind: "text".into(),
                    options: Vec::new(),
                    section: "tasks".into(),
                    restart: false,
                }],
                submit: Some("todo.add".into()),
            },
            wasm_host::ViewBlock::Form {
                fields: vec![],
                submit: Some("file.delete_all".into()),
            },
        ];
        let (pages, rejects) = from_component_views(&[v]);
        match &pages[0].blocks[0] {
            Block::Form { fields, submit } => {
                assert_eq!(fields.len(), 1);
                assert_eq!(submit.as_deref(), Some("todo.add"));
            }
            other => panic!("第一块应是表单：{other:?}"),
        }
        match &pages[0].blocks[1] {
            Block::Form { submit, .. } => assert!(submit.is_none(), "未登记的动作必须被清空"),
            other => panic!("第二块应是表单：{other:?}"),
        }
        assert!(
            rejects.iter().any(|r| r.contains("file.delete_all")),
            "拒因应点名那个动作：{rejects:?}"
        );
    }

    /// 宿主页引用到的每个动作——页级 / 行内 / 表单提交——都必须在动作表里。
    ///
    /// 只查页级是不够的：行内动作漏登记时按钮显示英文原名，点了落到前端兜底
    /// 分支，用户看到的只是"没反应"。
    #[test]
    fn host_pages_only_reference_registered_actions() {
        let mut snap = Snapshot::default();
        snap.domains.push(DomainCardRow {
            id: "d".into(),
            name: "D".into(),
            kb: vec![crate::domain::KbRow { index: 0, ..Default::default() }],
            external: vec![crate::domain::ExternalRow { index: 0, ..Default::default() }],
            ..Default::default()
        });
        snap.sel.domain = Some("d".into());
        snap.spaces.push(SpaceRow { name: "s".into(), ..Default::default() });
        snap.sel.space = Some("s".into());

        let pages = host_pages(&snap, &AppConfig::default());
        for p in &pages {
            for a in &p.actions {
                assert!(is_known_action(a), "页 `{}` 的页级动作 `{a}` 未登记", p.id);
            }
            for b in &p.blocks {
                match b {
                    Block::Form { submit: Some(s), .. } => {
                        assert!(is_known_action(s), "页 `{}` 的表单提交 `{s}` 未登记", p.id)
                    }
                    Block::Table { rows, .. } | Block::Entries(rows) => {
                        for r in rows {
                            for a in &r.actions {
                                assert!(is_known_action(a), "页 `{}` 的行内动作 `{a}` 未登记", p.id);
                            }
                        }
                    }
                    Block::Board(lanes) => {
                        for r in lanes.iter().flat_map(|l| l.rows.iter()) {
                            for a in &r.actions {
                                assert!(is_known_action(a), "页 `{}` 的行内动作 `{a}` 未登记", p.id);
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
    }

    /// 宿主页的每个动作都必须有中文名，否则按钮会显示成 `space.activate` 这种。
    #[test]
    fn every_host_action_has_a_label() {
        let pages = host_pages(&Snapshot::default(), &AppConfig::default());
        for p in &pages {
            for a in &p.actions {
                assert!(action_label(a).is_some(), "动作 `{a}` 缺中文名");
            }
        }
    }

    /// 配置页的每张卡都应可保存：`submit` 指向 `config.save`。
    #[test]
    fn config_forms_are_submittable() {
        let pages = host_pages(&Snapshot::default(), &AppConfig::default());
        let cfg_pages: Vec<&PageSpec> = pages
            .iter()
            .filter(|p| p.id.starts_with("config."))
            .collect();
        assert_eq!(cfg_pages.len(), 4, "宿主配置页应为 4 页");
        for p in cfg_pages {
            let forms = p
                .blocks
                .iter()
                .filter(|b| matches!(b, Block::Form { submit: Some(_), .. }))
                .count();
            assert!(forms > 0, "配置页 `{}` 没有可提交表单", p.id);
        }
    }
}
