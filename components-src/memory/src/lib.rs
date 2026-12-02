//! `core.memory` 组件：长期记忆（curated）+ 当日记录（daily）。
//!
//! ## 为什么不用数据库
//!
//! 记忆是给人看的散文，不是查询表。用两个 markdown 文件：
//!
//! ```text
//! <data>/memory/curated.md      ← 长期有效（用户偏好、项目约定）
//! <data>/memory/daily/日期.md   ← 当天发生了什么
//! ```
//!
//! 好处：用户能直接打开改、能 git diff、坏了能手修。代价：没有检索——但这个
//! 规模（几百条）不需要检索，全量注入前 N 字即可。
//!
//! ## 与空间记忆的分工
//!
//! - 本组件：**跨会话的个人记忆**，跟着应用走（`<data>/memory`）；
//! - `workspace-core::memory`：**某个空间内的记忆**，跟着空间目录走。
//!
//! 两者不合并：换空间时空间记忆应当消失，个人偏好不该消失。
//!
//! ## 权限面
//!
//! full world：`filesystem`（限定在 `<data>/memory` 下）+ `kv`（读 `app.data` / `app.today`）。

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
use windpencil::wpa::kv;
use windpencil::wpa::types::{DetailBody, RiskTier};
use windpencil::wpa::filesystem;

const TOOL_ADD: &str = "memory.add";
const TOOL_LIST: &str = "memory.list";

/// 注入上限：1200 字 ≈ 600 token。再多就开始挤占正文上下文。
const MAX_INJECT_CHARS: usize = 1_200;
/// 单条记忆上限。
const MAX_ENTRY_CHARS: usize = 400;
/// 注入时最多列几条。
const MAX_INJECT_LINES: usize = 20;

struct Memory;

fn mem_dir() -> Result<String, ToolError> {
    match kv::get("app.data") {
        Ok(Some(d)) if !d.trim().is_empty() => Ok(format!(
            "{}/memory",
            d.trim().trim_end_matches(['/', '\\'])
        )),
        Ok(_) => Err(ToolError::Runtime(
            "宿主未预置 app.data：无法定位记忆目录".to_string(),
        )),
        Err(_) => Err(ToolError::Runtime("读取 app.data 失败".to_string())),
    }
}

fn today() -> String {
    match kv::get("app.today") {
        Ok(Some(d)) if !d.trim().is_empty() => d.trim().to_string(),
        _ => String::from("unknown-date"),
    }
}

fn curated_path() -> Result<String, ToolError> {
    Ok(format!("{}/curated.md", mem_dir()?))
}

fn daily_path(date: &str) -> Result<String, ToolError> {
    Ok(format!("{}/daily/{}.md", mem_dir()?, date))
}

fn read_file(path: &str) -> String {
    match filesystem::read(path) {
        Ok(bytes) => String::from_utf8_lossy(&bytes).to_string(),
        Err(_) => String::new(),
    }
}

/// 追加一条。文件不存在时按空文件处理；父目录由宿主在写入时补齐
/// （`filesystem` 契约里没有 mkdir，组件也不该自己造目录）。
fn append(path: &str, line: &str) -> Result<(), ToolError> {
    let old = read_file(path);
    let mut next = old;
    if !next.is_empty() && !next.ends_with('\n') {
        next.push('\n');
    }
    next.push_str(line);
    next.push('\n');
    filesystem::write(path, next.as_bytes())
        .map_err(|_| ToolError::Runtime(format!("写入失败：{path}")))
}

fn add(args: &str) -> Result<ToolReply, ToolError> {
    let text = arg_str(args, "text")?;
    let text = one_line(&text);
    if text.is_empty() {
        return Err(ToolError::InvalidArgs("text 不能为空".to_string()));
    }
    let kind = arg_str_opt(args, "kind").unwrap_or_else(|| String::from("curated"));
    let (path, label) = match kind.as_str() {
        "curated" => (curated_path()?, "长期记忆"),
        "daily" => (daily_path(&today())?, "当日记录"),
        other => {
            return Err(ToolError::InvalidArgs(format!(
                "kind 只能是 curated / daily，收到：{other}"
            )))
        }
    };
    append(&path, &format!("- {text}"))?;
    Ok(ToolReply {
        ok: true,
        summary: format!("已记入{label}：{text}"),
        detail: None,
        duration_ms: 0,
    })
}

fn list(args: &str) -> Result<ToolReply, ToolError> {
    let kind = arg_str_opt(args, "kind").unwrap_or_else(|| String::from("curated"));
    let (path, label) = match kind.as_str() {
        "curated" => (curated_path()?, "长期记忆"),
        "daily" => {
            let date = arg_str_opt(args, "date").unwrap_or_else(today);
            (daily_path(&date)?, "当日记录")
        }
        other => {
            return Err(ToolError::InvalidArgs(format!(
                "kind 只能是 curated / daily，收到：{other}"
            )))
        }
    };
    let body = read_file(&path);
    if body.trim().is_empty() {
        return Ok(ToolReply {
            ok: true,
            summary: format!("{label}为空"),
            detail: None,
            duration_ms: 0,
        });
    }
    let n = body.lines().filter(|l| l.trim_start().starts_with("- ")).count();
    Ok(ToolReply {
        ok: true,
        summary: format!("{label}共 {n} 条"),
        detail: Some(DetailBody::Text(body)),
        duration_ms: 0,
    })
}

fn one_line(text: &str) -> String {
    let mut s = String::new();
    for c in text.chars() {
        s.push(if c == '\n' || c == '\r' { ' ' } else { c });
    }
    let s = s.trim().to_string();
    if s.chars().count() > MAX_ENTRY_CHARS {
        s.chars().take(MAX_ENTRY_CHARS).collect()
    } else {
        s
    }
}

fn prompt_body() -> String {
    let raw = match curated_path() {
        Ok(p) => read_file(&p),
        Err(_) => String::new(),
    };
    let mut body = String::new();
    let mut used = 0usize;
    let mut count = 0usize;
    for line in raw.lines() {
        let line = line.trim();
        if !line.starts_with("- ") {
            continue;
        }
        if count >= MAX_INJECT_LINES || used >= MAX_INJECT_CHARS {
            body.push_str("…（更多见记忆页）\n");
            break;
        }
        let n = line.chars().count();
        used += n;
        count += 1;
        body.push_str(line);
        body.push('\n');
    }
    body
}

fn arg_str(raw: &str, key: &str) -> Result<String, ToolError> {
    arg_str_opt(raw, key).ok_or_else(|| ToolError::InvalidArgs(format!("缺少 {key} 字段")))
}

fn arg_str_opt(raw: &str, key: &str) -> Option<String> {
    let needle = format!("\"{key}\"");
    let i = raw.find(&needle)?;
    let rest = raw[i + needle.len()..].trim_start();
    let rest = rest.strip_prefix(':')?.trim_start();
    let rest = rest.strip_prefix('"')?;
    let mut out = String::new();
    let mut chars = rest.chars();
    while let Some(c) = chars.next() {
        match c {
            '"' => return Some(out),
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
    None
}

impl Guest for Memory {
    fn describe() -> PluginManifest {
        PluginManifest {
            id: "core.memory".to_string(),
            name: "记忆".to_string(),
            version: "0.1.0".to_string(),
            abi: "wpa@1.1.0".to_string(),
            sandbox: "full".to_string(),
            description: "长期记忆与当日记录（<data>/memory/*.md），前若干条注入提示词".to_string(),
            capabilities: vec!["memory".to_string()],
            depends_on: vec![],
            phases: vec![],
            min_host_version: None,
            hook_priority: 100,
        }
    }

    fn tools() -> Vec<ToolSpec> {
        vec![
            ToolSpec {
                name: TOOL_ADD.to_string(),
                brief: "记一条长期记忆或当日记录".to_string(),
                description: "把值得跨会话保留的事实写入记忆。只记稳定信息：\
用户偏好、项目约定、环境限制、已确认的决策；**不要**记临时任务进度或一次性的命令输出。\
kind=curated（默认，长期有效）/ daily（当天发生的事）。".to_string(),
                input_schema: r#"{"type":"object","required":["text"],"properties":{"text":{"type":"string","description":"一条记忆，一行，越短越好"},"kind":{"type":"string","enum":["curated","daily"],"description":"默认 curated"}}}"#
                    .to_string(),
                capabilities: vec!["memory".to_string()],
                risk: RiskTier::Low,
                concurrency_safe: true,
            },
            ToolSpec {
                name: TOOL_LIST.to_string(),
                brief: "查看记忆全文".to_string(),
                description: "列出长期记忆或某天的记录。system 提示里只注入了长期记忆的前若干条，\
本工具用于查看全量。".to_string(),
                input_schema: r#"{"type":"object","properties":{"kind":{"type":"string","enum":["curated","daily"]},"date":{"type":"string","description":"daily 用，格式 YYYY-MM-DD；缺省为今天"}}}"#
                    .to_string(),
                capabilities: vec!["memory".to_string()],
                risk: RiskTier::Low,
                concurrency_safe: true,
            },
        ]
    }

    fn prompt_sections() -> Vec<PromptSection> {
        let body = prompt_body();
        if body.is_empty() {
            return vec![];
        }
        vec![PromptSection {
            title: "长期记忆".to_string(),
            body,
            order: 10,
        }]
    }

    fn settings() -> SettingsSchema {
        SettingsSchema { cards: vec![] }
    }

    fn risk_for(_tool: String, _args: String) -> RiskTier {
        RiskTier::Low
    }

    fn call(req: ToolRequest) -> Result<ToolReply, ToolError> {
        match req.tool.as_str() {
            TOOL_ADD => add(&req.args),
            TOOL_LIST => list(&req.args),
            other => Err(ToolError::InvalidArgs(format!("未知工具：{other}"))),
        }
    }

    fn shutdown() {}
}

impl exports::windpencil::wpa::hooks::Guest for Memory {
    fn on_event(
        _ev: exports::windpencil::wpa::hooks::PluginEvent,
    ) -> exports::windpencil::wpa::hooks::Verdict {
        exports::windpencil::wpa::hooks::Verdict::Pass
    }
}

// ---------------------------------------------------------------------------
// 界面声明（`ui` 导出）
// ---------------------------------------------------------------------------

/// 记忆页：长期记忆 + 当日记录的条目。
///
/// 数据是本组件写在 `<data>/memory/*.md` 的文件，宿主读不到（也不该读）：
/// 记忆的存储格式归组件所有，界面跟着格式走才能"改格式不改宿主"。
impl exports::windpencil::wpa::ui::Guest for Memory {
    fn views() -> Vec<exports::windpencil::wpa::ui::View> {
        use exports::windpencil::wpa::ui::{Block, Form, Row, Stat, View};
        use windpencil::wpa::types::{Field, FieldKind};

        let curated = curated_path().map(|p| read_file(&p)).unwrap_or_default();
        let daily = daily_path(&today()).map(|p| read_file(&p)).unwrap_or_default();
        let curated_items= entries(&curated);
        let daily_items = entries(&daily);

        let mut rows: Vec<Row> = Vec::new();
        for t in &curated_items {
            rows.push(Row {
                key: String::new(),
                cells: vec![t.clone()],
                tone: "ok".to_string(),
                actions: Vec::new(),
            });
        }
        for t in &daily_items {
            rows.push(Row {
                key: String::new(),
                cells: vec![t.clone()],
                tone: "muted".to_string(),
                actions: Vec::new(),
            });
        }

        vec![View {
            id: "core.memory.board".to_string(),
            title: "记忆".to_string(),
            desc: "长期记忆与当日记录：模型跨会话能记住的东西。".to_string(),
            icon: "memory".to_string(),
            order: 70,
            // 页头不放"追加"：入口是下面的表单块。
            actions: Vec::new(),
            blocks: vec![
                Block::Stats(vec![
                    Stat {
                        label: "长期".to_string(),
                        value: curated_items.len().to_string(),
                        hint: "curated.md".to_string(),
                    },
                    Stat {
                        label: "当日".to_string(),
                        value: daily_items.len().to_string(),
                        hint: today(),
                    },
                    Stat {
                        label: "注入上限".to_string(),
                        value: format!("{MAX_INJECT_LINES} 条"),
                        hint: format!("≤{MAX_INJECT_CHARS} 字"),
                    },
                ]),
                // 追加记忆需要一段文字：输入框+提交按钮放在统计下方、清单上方，
                // 与"从上往下写一条"的读法一致。
                Block::Form(Form {
                    fields: vec![Field {
                        key: "text".to_string(),
                        label: "新记忆".to_string(),
                        help: "只记稳定信息：偏好、项目约定、环境限制".to_string(),
                        kind: FieldKind::Text,
                        section: "memory".to_string(),
                        restart: false,
                    }],
                    submit: Some("memory.append".to_string()),
                }),
                Block::Entries(rows),
            ],
        }]
    }
}

/// 抽 markdown 里的 `- ` 条目（去掉前缀与首尾空白）。
fn entries(text: &str) -> Vec<String> {
    text.lines()
        .filter_map(|l| l.trim().strip_prefix("- "))
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty())
        .collect()
}

export!(Memory);
