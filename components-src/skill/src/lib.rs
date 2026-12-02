//! `skill` 组件：技能目录注入 + `skill.list` / `skill.load`（渐进披露）。
//!
//! ## 为什么是"目录进提示词、正文走工具"
//!
//! 技能正文动辄几千字。全部塞进 system prompt，十个技能就把上下文吃光，
//! 而且每轮都为"这次用不到的那九个"付钱。所以：**目录**（名字 + 触发场景）
//! 进提示词让模型知道"[ ]存在"，**正文**只在模型调 `skill.load` 时才进上下文。
//!
//! ## 格式（新格式：没有清单文件）
//!
//! ```text
//! <data>/skills/pdf/SKILL.md        ← 目录式，可带 resources/
//! <data>/skills/pdf.md              ← 单文件式，等价
//! ```
//!
//! `SKILL.md` 头部可选 front-matter：
//!
//! ```text
//! ---
//! name: pdf
//! trigger: 需要读写 PDF 时
//! ---
//! 第一步……
//! ```
//!
//! 没有 front-matter 也能用：名字取目录名（或文件名），触发场景取正文第一行。
//! **刻意不要求 `PnC.toml` 之类的清单**——技能是给人写的散文，多一个必填的
//! 结构化文件只会让人写错、让模型读不到。缺什么就用缺省值推出来。
//!
//! ## 权限面
//!
//! full world：只 import `filesystem`（只读）与 `kv`（读宿主预置的 `app.data`）。

#![no_std]

extern crate alloc;

mod guest_rt;

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;

wit_bindgen::generate!({
    path: "../../wit",
    world: "full-plugin",
});

use exports::windpencil::wpa::core::{
    Guest, PluginManifest, PromptSection, SettingsSchema, ToolError, ToolReply, ToolRequest,
    ToolSpec,
};
use windpencil::wpa::filesystem;
use windpencil::wpa::kv;
use windpencil::wpa::types::{DetailBody, RiskTier};

const TOOL_LIST: &str = "skill.list";
const TOOL_LOAD: &str = "skill.load";

/// 正文回传上限。超出截断并给出磁盘路径，模型可再用 `read` 读全。
const MAX_BODY_CHARS: usize = 8_000;
/// 目录里最多列几个技能：贪多会把提示词变成一堵墙。
const MAX_IN_PROMPT: usize = 30;

struct Skill;

struct SkillEntry {
    name: String,
    trigger: String,
    body: String,
    /// 磁盘路径：截断时告诉模型"剩下的在哪"。
    path: String,
}

fn skills_root() -> Result<String, ToolError> {
    match kv::get("app.data") {
        Ok(Some(d)) if !d.trim().is_empty() => Ok(format!("{}/skills", d.trim_end_matches('/'))),
        Ok(_) => Err(ToolError::Runtime(
            "宿主未预置 app.data：无法定位技能目录".into(),
        )),
        Err(e) => Err(ToolError::Runtime(format!("读取 app.data 失败：{e:?}"))),
    }
}

fn read_text(path: &str) -> Option<String> {
    let bytes = filesystem::read(path).ok()?;
    Some(String::from_utf8_lossy(&bytes).to_string())
}

fn is_dir(path: &str) -> bool {
    filesystem::list_dir(path).is_ok()
}

/// 加载全部技能。读不出来的单个技能跳过，不影响其它技能。
fn load_skills() -> Result<Vec<SkillEntry>, ToolError> {
    let root = skills_root()?;
    let names = filesystem::list_dir(&root).map_err(|e| {
        ToolError::Runtime(format!(
            "列出技能目录失败（{root}）：{e:?}。检查 [components].fs_roots 是否包含数据目录"
        ))
    })?;

    let mut out: Vec<SkillEntry> = Vec::new();
    for name in names {
        let full = format!("{root}/{name}");
        if is_dir(&full) {
            // 目录式：<dir>/SKILL.md
            let path = format!("{full}/SKILL.md");
            if let Some(text) = read_text(&path) {
                if let Some(e) = parse(&name, &path, &text) {
                    out.push(e);
                }
            }
            continue;
        }
        // 单文件式：<dir>/<name>.md（大小写不敏感，Windows 用户常写 .MD）
        let lower = name.to_lowercase();
        if let Some(stem) = lower.strip_suffix(".md") {
            let path = format!("{root}/{name}");
            if let Some(text) = read_text(&path) {
                if let Some(e) = parse(stem, &path, &text) {
                    out.push(e);
                }
            }
        }
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(out)
}

/// 解析一份 SKILL.md：可选 front-matter + 正文。
fn parse(dir_name: &str, path: &str, text: &str) -> Option<SkillEntry> {
    let (mut name, mut trigger, body) = split_front_matter(text);
    if name.trim().is_empty() {
        name = dir_name.to_string();
    }
    let body = body.trim().to_string();
    if body.is_empty() {
        return None;
    }
    if trigger.trim().is_empty() {
        // 没有 trigger：用正文第一行。模型据此判断"这技能管什么"，
        // 比一句"（未声明）"有用得多。
        trigger = body
            .lines()
            .find(|l| !l.trim().is_empty())
            .map(|l| l.trim().trim_start_matches('#').trim().to_string())
            .unwrap_or_default();
    }
    Some(SkillEntry {
        name: name.trim().to_string(),
        trigger: trigger.trim().to_string(),
        body,
        path: path.to_string(),
    })
}

/// 拆 front-matter：`---` 起止的头部只认 `name:` 与 `trigger:` 两个键。
///
/// 不实现完整 YAML：技能头部没有别的信息需要表达，多写的键也没人读。
/// 没有 front-matter 时整段都是正文。
fn split_front_matter(text: &str) -> (String, String, String) {
    let mut name = String::new();
    let mut trigger = String::new();
    let trimmed = text.trim_start_matches('\u{feff}').trim_start();
    if !trimmed.starts_with("---") {
        return (name, trigger, text.to_string());
    }
    let mut lines = trimmed.lines();
    lines.next(); // 吃掉开头的 ---
    let mut consumed = 0usize;
    let mut closed = false;
    for line in lines.by_ref() {
        consumed += 1;
        let l = line.trim();
        if l == "---" {
            closed = true;
            break;
        }
        if let Some(v) = l.strip_prefix("name:") {
            name = v.trim().trim_matches('"').to_string();
        } else if let Some(v) = l.strip_prefix("trigger:") {
            trigger = v.trim().trim_matches('"').to_string();
        }
    }
    if !closed {
        // 头部没闭合：当成没有 front-matter，整段都是正文。
        // 否则用户漏一个 `---` 会让正文整段消失——最难查的那种"静默失败"。
        return (String::new(), String::new(), text.to_string());
    }
    // 正文 = 跳过开头 `---` 行 + 头部各行 + 结束 `---` 行
    let skip = 1 + consumed;
    let body: Vec<&str> = trimmed.lines().skip(skip).collect();
    (name, trigger, body.join("\n"))
}

// ---------------------------------------------------------------------------
// 工具实现
// ---------------------------------------------------------------------------

fn list(_args: &str) -> Result<ToolReply, ToolError> {
    let skills = load_skills()?;
    if skills.is_empty() {
        return Ok(ToolReply {
            ok: true,
            summary: "没有可用技能（<data>/skills 下没有 SKILL.md）".into(),
            detail: None,
            duration_ms: 0,
        });
    }
    let mut summary = format!("{} 个可用技能：", skills.len());
    let mut json = String::new();
    for s in &skills {
        summary.push_str(&format!("\n- {}：{}", s.name, s.trigger));
        if !json.is_empty() {
            json.push(',');
        }
        json.push_str(&format!(
            r#"{{"name":"{}","trigger":"{}"}}"#,
            escape(&s.name),
            escape(&s.trigger)
        ));
    }
    Ok(ToolReply {
        ok: true,
        summary,
        detail: Some(DetailBody::Json(format!(r#"{{"skills":[{}]}}"#, json))),
        duration_ms: 0,
    })
}

fn load(args: &str) -> Result<ToolReply, ToolError> {
    let want = arg_str(args, "name")?;
    let want = want.trim();
    if want.is_empty() {
        return Err(ToolError::InvalidArgs("缺少 name 参数（要加载的技能名）".into()));
    }
    let skills = load_skills()?;
    if skills.is_empty() {
        return Ok(ToolReply {
            ok: true,
            summary: "当前没有可用技能：<data>/skills 下没有 SKILL.md".into(),
            detail: None,
            duration_ms: 0,
        });
    }
    // 名字匹配：先精确，再大小写不敏感。技能名是给人看的标识，不是主键。
    let found = skills
        .iter()
        .find(|s| s.name == want)
        .or_else(|| {
            let w = want.to_lowercase();
            skills.iter().find(|s| s.name.to_lowercase() == w)
        });
    let Some(s) = found else {
        let names: Vec<&str> = skills.iter().map(|x| x.name.as_str()).collect();
        return Err(ToolError::InvalidArgs(format!(
            "技能 `{want}` 不存在。可用技能：{}",
            names.join("、")
        )));
    };

    let total = s.body.chars().count();
    let (body, truncated) = if total > MAX_BODY_CHARS {
        (
            s.body.chars().take(MAX_BODY_CHARS).collect::<String>(),
            true,
        )
    } else {
        (s.body.clone(), false)
    };
    let tail = if truncated {
        format!(
            "（正文 {total} 字，已截断到 {MAX_BODY_CHARS} 字；完整内容用 `read` 读 {}）",
            s.path
        )
    } else {
        String::new()
    };
    Ok(ToolReply {
        ok: true,
        summary: format!(
            "技能 `{}` 已加载（{total} 字）。触发场景：{}\n\n{body}{}",
            s.name,
            s.trigger,
            if truncated { "\n\n" } else { "" }
        ) + &tail,
        detail: Some(DetailBody::Json(format!(
            r#"{{"name":"{}","trigger":"{}","path":"{}","chars":{},"truncated":{},"body":"{}"}}"#,
            escape(&s.name),
            escape(&s.trigger),
            escape(&s.path),
            total,
            truncated,
            escape(&body)
        ))),
        duration_ms: 0,
    })
}

// ---------------------------------------------------------------------------
// 组件导出
// ---------------------------------------------------------------------------

impl Guest for Skill {
    fn describe() -> PluginManifest {
        PluginManifest {
            id: "core.skill".to_string(),
            name: "技能库".to_string(),
            version: "0.1.0".to_string(),
            abi: "wpa@1.1.0".to_string(),
            sandbox: "full".to_string(),
            description: "技能目录注入与按需加载（<data>/skills/*/SKILL.md）".to_string(),
            capabilities: vec!["skill".to_string()],
            depends_on: vec![],
            phases: vec![],
            min_host_version: None,
            hook_priority: 100,
        }
    }

    fn tools() -> Vec<ToolSpec> {
        vec![
            ToolSpec {
                name: TOOL_LIST.to_string(),
                brief: "列出可用技能的名字与触发场景".to_string(),
                description: "列出当前可用技能：名字 + 触发场景。system 提示里已有同样的目录，\
本工具用于确认技能是否加载、或目录被截断时查全量。".to_string(),
                input_schema: r#"{"type":"object","properties":{}}"#.to_string(),
                capabilities: vec!["skill".to_string()],
                risk: RiskTier::Low,
                concurrency_safe: true,
            },
            ToolSpec {
                name: TOOL_LOAD.to_string(),
                brief: "按名字加载技能完整正文（方法论）".to_string(),
                description: "加载某技能的完整正文。system 提示里的「可用技能」只给名字与\
触发场景，不展开正文；任务命中某个技能的触发场景时**先调本工具取正文**，\
再按正文里的步骤执行。参数 name 照抄目录里的名字，不要翻译或改写。".to_string(),
                input_schema: r#"{"type":"object","required":["name"],"properties":{"name":{"type":"string","description":"技能名（「可用技能」目录里列出的名字）"}}}"#
                    .to_string(),
                capabilities: vec!["skill".to_string()],
                risk: RiskTier::Low,
                concurrency_safe: true,
            },
        ]
    }

    fn risk_for(_tool: String, _args: String) -> RiskTier {
        RiskTier::Low
    }

    fn call(req: ToolRequest) -> Result<ToolReply, ToolError> {
        match req.tool.as_str() {
            TOOL_LIST => list(&req.args),
            TOOL_LOAD => load(&req.args),
            other => Err(ToolError::InvalidArgs(format!("未知工具：{other}"))),
        }
    }

    /// 技能目录进提示词：名字 + 触发场景，正文不进。
    ///
    /// 装配期算一次（装载组件时）。新增技能文件要重开会话才见效——这是刻意的
    /// 取舍：每回合重算意味着每回合都要进一次组件实例，代价远大于收益。
    fn prompt_sections() -> Vec<PromptSection> {
        let Ok(skills) = load_skills() else {
            return vec![];
        };
        if skills.is_empty() {
            return vec![];
        }
        let mut body = format!(
            "技能正文不在提示词里。任务命中下列触发场景时，**先调 `skill.load` 取正文**，\
再按正文步骤做；不要凭名字猜方法论。\n"
        );
        for s in skills.iter().take(MAX_IN_PROMPT) {
            body.push_str(&format!("\n- {}：{}", s.name, s.trigger));
        }
        if skills.len() > MAX_IN_PROMPT {
            body.push_str(&format!(
                "\n- （另有 {} 个技能未列出，用 `skill.list` 查看）",
                skills.len() - MAX_IN_PROMPT
            ));
        }
        vec![PromptSection {
            title: "可用技能".to_string(),
            body,
            order: 30,
        }]
    }

    fn settings() -> SettingsSchema {
        SettingsSchema { cards: vec![] }
    }

    fn shutdown() {}
}

/// full world 的 `hooks` 出口：本组件不改流程，一律放行。
impl exports::windpencil::wpa::hooks::Guest for Skill {
    fn on_event(
        _ev: exports::windpencil::wpa::hooks::PluginEvent,
    ) -> exports::windpencil::wpa::hooks::Verdict {
        exports::windpencil::wpa::hooks::Verdict::Pass
    }
}

// ---------------------------------------------------------------------------
// 极简 JSON（不引 serde）
// ---------------------------------------------------------------------------

fn arg_str(raw: &str, key: &str) -> Result<String, ToolError> {
    let needle = format!("\"{key}\"");
    let i = raw
        .find(&needle)
        .ok_or_else(|| ToolError::InvalidArgs(format!("缺少 {key} 字段")))?;
    let rest = raw[i + needle.len()..].trim_start();
    let rest = rest
        .strip_prefix(':')
        .ok_or_else(|| ToolError::InvalidArgs(format!("{key} 字段缺少值")))?
        .trim_start();
    let rest = rest
        .strip_prefix('"')
        .ok_or_else(|| ToolError::InvalidArgs(format!("{key} 必须是字符串")))?;
    let mut out = String::new();
    let mut chars = rest.chars();
    while let Some(c) = chars.next() {
        match c {
            '"' => return Ok(out),
            '\\' => match chars.next() {
                Some('n') => out.push('\n'),
                Some('t') => out.push('\t'),
                Some('r') => out.push('\r'),
                Some(other) => out.push(other),
                None => break,
            },
            other => out.push(other),
        }
    }
    Err(ToolError::InvalidArgs(format!("{key} 的字符串未闭合")))
}

fn escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push(' '),
            c => out.push(c),
        }
    }
    out
}

// ---------------------------------------------------------------------------
// 界面声明（`ui` 导出）
// ---------------------------------------------------------------------------

/// 技能页：名字 + 触发场景 + 正文规模。
///
/// 与 `skill.list` 工具的区别：工具返回给**模型**（要精简、要能直接塞进上下文），
/// 这里返回给**人**（要能一眼看出"哪个技能被触发了、正文多长"）。
impl exports::windpencil::wpa::ui::Guest for Skill {
    fn views() -> Vec<exports::windpencil::wpa::ui::View> {
        use exports::windpencil::wpa::ui::{Block, Column, Row, Stat, View};

        let entries = load_skills().unwrap_or_default();
        let rows: Vec<Row> = entries
            .iter()
            .map(|e| {
                // 正文超长意味着"这个技能会吃掉大量上下文"，是用户该看见的信号。
                let heavy = e.body.chars().count() > MAX_BODY_CHARS / 4;
                Row {
                    key: e.name.clone(),
                    cells: vec![
                        e.name.clone(),
                        e.trigger.clone(),
                        format!("{} 字", e.body.chars().count()),
                    ],
                    tone: if heavy { "warn".to_string() } else { "ok".to_string() },
                    // 启用/停用 = 给目录改名加 `.disabled`；动作名由宿主登记。
                    actions: vec!["skill.toggle".to_string()],
                }
            })
            .collect();

        vec![View {
            id: "core.skill.list".to_string(),
            title: "技能".to_string(),
            desc: "装好的技能：名字、触发场景、正文规模。".to_string(),
            icon: "skill".to_string(),
            order: 60,
            // 导入技能：宿主弹文件选择器，把 .md 拷进当前领域的 skills/。
            actions: vec!["skill.import".to_string()],
            blocks: vec![
                Block::Stats(vec![
                    Stat {
                        label: "技能".to_string(),
                        value: entries.len().to_string(),
                        hint: String::new(),
                    },
                    Stat {
                        label: "注入上限".to_string(),
                        value: format!("{MAX_IN_PROMPT} 条"),
                        hint: "超出部分按触发场景取舍".to_string(),
                    },
                ]),
                Block::Table((
                    vec![
                        Column { key: "name".to_string(), label: "技能".to_string(), weight: 2 },
                        Column { key: "trigger".to_string(), label: "触发场景".to_string(), weight: 6 },
                        Column { key: "size".to_string(), label: "正文".to_string(), weight: 1 },
                    ],
                    rows,
                )),
            ],
        }]
    }
}

export!(Skill);
