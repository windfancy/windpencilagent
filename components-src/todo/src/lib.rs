//! `core.todo` 组件：任务板（todo 清单 + 提示词注入 + 只读通道）。
//!
//! ## 为什么是组件而不是内核能力
//!
//! 内核（`wpa-core::Agent`）刻意不维护 todo——它只做循环、工具与检查点。
//! 任务清单属于"模型的记忆辅助"，语义可以完全外移，所以做成组件。
//!
//! ## 存储格式（行式，不用 JSON）
//!
//! `no_std` 下没有 serde，手写 JSON 解析在转义与嵌套上极易出错；任务条目
//! 本身就是"一行一件事"，用行式格式更稳：
//!
//! ```text
//! 0|3|修登录页
//! 1|4|写周报
//! ```
//!
//! 首列 `0` = 未完成、`1` = 已完成；第二列是自增 id；第三列是标题（可含空格，
//! 但不含换行——新增时会把换行压成空格）。
//!
//! ## 两条通道
//!
//! - **工具**：`todo.write` / `todo.list`，模型自己维护清单；
//! - **页面声明**：本组件导出 `ui.view`，把统计、新增表单与看板交给宿主渲染。
//!   宿主**不读**这里的 kv——行式格式是本组件的私事，改格式不该让宿主跟着改。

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

const KEY: &str = "todos";
const TOOL_WRITE: &str = "todo.write";
const TOOL_LIST: &str = "todo.list";

/// 提示词里最多列几条未完成：列全会把上下文变成待办墙。
const MAX_IN_PROMPT: usize = 10;
/// 单条标题上限：防止模型把整段推理塞进来。
const MAX_TITLE: usize = 200;
/// 清单总条数上限：防止无限增长把 kv 文件撑大。
const MAX_ITEMS: usize = 200;

struct Todo;

#[derive(Clone)]
struct Item {
    done: bool,
    id: u32,
    text: String,
}

fn load() -> Vec<Item> {
    let raw = match kv::get(KEY) {
        Ok(Some(s)) => s,
        _ => return Vec::new(),
    };
    let mut out = Vec::new();
    for line in raw.lines() {
        let line = line.trim_end_matches('\r');
        if line.trim().is_empty() {
            continue;
        }
        let mut parts = line.splitn(3, '|');
        let done = parts.next().unwrap_or("").trim() == "1";
        let id = parts
            .next()
            .and_then(|s| s.trim().parse::<u32>().ok())
            .unwrap_or(0);
        let text = parts.next().unwrap_or("").to_string();
        if id == 0 || text.trim().is_empty() {
            continue;
        }
        out.push(Item { done, id, text });
    }
    out.sort_by_key(|i| i.id);
    out
}

fn save(items: &[Item]) -> Result<(), ToolError> {
    let mut raw = String::new();
    for it in items {
        raw.push_str(if it.done { "1|" } else { "0|" });
        raw.push_str(&format!("{}|{}\n", it.id, one_line(&it.text)));
    }
    kv::set(KEY, &raw).map_err(|_| ToolError::Runtime("写入任务清单失败".to_string()))
}

/// 压成单行：行式格式的字段里不能出现换行。
fn one_line(text: &str) -> String {
    let mut s = String::new();
    for c in text.chars() {
        if c == '\n' || c == '\r' {
            s.push(' ');
        } else if c != '|' {
            s.push(c);
        } else {
            s.push('/');
        }
    }
    let s = s.trim().to_string();
    if s.chars().count() > MAX_TITLE {
        s.chars().take(MAX_TITLE).collect()
    } else {
        s
    }
}

fn render(items: &[Item]) -> String {
    let mut out = String::new();
    for it in items {
        out.push_str(if it.done { "- [x] " } else { "- [ ] " });
        out.push_str(&format!("#{} {}\n", it.id, it.text));
    }
    if out.is_empty() {
        out.push_str("（清单为空）");
    }
    out
}

fn write(args: &str) -> Result<ToolReply, ToolError> {
    let action = arg_str(args, "action")?;
    let mut items = load();
    match action.as_str() {
        "add" => {
            let text = one_line(&arg_str(args, "text")?);
            if text.is_empty() {
                return Err(ToolError::InvalidArgs("text 不能为空".to_string()));
            }
            if items.len() >= MAX_ITEMS {
                return Err(ToolError::InvalidArgs(format!(
                    "清单已达 {MAX_ITEMS} 条上限，请先完成或删除部分条目"
                )));
            }
            let id = items.iter().map(|i| i.id).max().unwrap_or(0) + 1;
            items.push(Item {
                done: false,
                id,
                text: text.clone(),
            });
            save(&items)?;
            Ok(ToolReply {
                ok: true,
                summary: format!("已添加任务 #{id}：{text}"),
                detail: None,
                duration_ms: 0,
            })
        }
        // 界面上的"切换"按钮只知道行 id：完成状态属于组件自己，
        // 宿主若去解析 kv 猜状态，就把组件的存储格式复制进了宿主。
        "toggle" => {
            let id = arg_u32(args, "id")?;
            let Some(it) = items.iter_mut().find(|i| i.id == id) else {
                return Err(ToolError::InvalidArgs(format!("没有 id 为 {id} 的任务")));
            };
            it.done = !it.done;
            let (text, done) = (it.text.clone(), it.done);
            save(&items)?;
            Ok(ToolReply {
                ok: true,
                summary: format!(
                    "任务 #{id} 已标记为{}：{text}",
                    if done { "完成" } else { "未完成" }
                ),
                detail: None,
                duration_ms: 0,
            })
        }
        "done" | "undone" => {
            let id = arg_u32(args, "id")?;
            let Some(it) = items.iter_mut().find(|i| i.id == id) else {
                return Err(ToolError::InvalidArgs(format!("没有 id 为 {id} 的任务")));
            };
            it.done = action == "done";
            let (text, done) = (it.text.clone(), it.done);
            save(&items)?;
            Ok(ToolReply {
                ok: true,
                summary: format!(
                    "任务 #{id} 已标记为{}：{text}",
                    if done { "完成" } else { "未完成" }
                ),
                detail: None,
                duration_ms: 0,
            })
        }
        "remove" => {
            let id = arg_u32(args, "id")?;
            let before = items.len();
            items.retain(|i| i.id != id);
            if items.len() == before {
                return Err(ToolError::InvalidArgs(format!("没有 id 为 {id} 的任务")));
            }
            save(&items)?;
            Ok(ToolReply {
                ok: true,
                summary: format!("已删除任务 #{id}"),
                detail: None,
                duration_ms: 0,
            })
        }
        "clear" => {
            let n = items.len();
            save(&[])?;
            Ok(ToolReply {
                ok: true,
                summary: format!("已清空清单（{n} 条）"),
                detail: None,
                duration_ms: 0,
            })
        }
        other => Err(ToolError::InvalidArgs(format!(
            "action 只能是 add / done / undone / toggle / remove / clear，收到：{other}"
        ))),
    }
}

fn list() -> Result<ToolReply, ToolError> {
    let items = load();
    let open = items.iter().filter(|i| !i.done).count();
    let body = render(&items);
    Ok(ToolReply {
        ok: true,
        summary: format!("任务 {} 条（未完成 {} 条）", items.len(), open),
        detail: Some(DetailBody::Text(body)),
        duration_ms: 0,
    })
}

/// 从 JSON 字符串里取一个字符串字段。
///
/// 与 `skill` / `knowledge` 组件同一份实现（含 `\n` `\t` `\"` 转义）。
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
    Err(ToolError::InvalidArgs(format!("{key} 字段未闭合")))
}

/// 取一个整数字段。只接受裸数字，不接受字符串形式的数字。
fn arg_u32(raw: &str, key: &str) -> Result<u32, ToolError> {
    let needle = format!("\"{key}\"");
    let i = raw
        .find(&needle)
        .ok_or_else(|| ToolError::InvalidArgs(format!("缺少 {key} 字段")))?;
    let rest = raw[i + needle.len()..].trim_start();
    let rest = rest
        .strip_prefix(':')
        .ok_or_else(|| ToolError::InvalidArgs(format!("{key} 字段缺少值")))?
        .trim_start();
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    digits
        .parse::<u32>()
        .map_err(|_| ToolError::InvalidArgs(format!("{key} 必须是正整数")))
}

impl Guest for Todo {
    fn describe() -> PluginManifest {
        PluginManifest {
            id: "core.todo".to_string(),
            name: "任务板".to_string(),
            version: "0.1.0".to_string(),
            abi: "wpa@1.1.0".to_string(),
            sandbox: "full".to_string(),
            description: "任务清单：模型自维护 + kv 落盘，桌面任务板直接读 kv".to_string(),
            capabilities: vec!["todo".to_string()],
            depends_on: vec![],
            phases: vec![],
            min_host_version: None,
            hook_priority: 100,
        }
    }

    fn tools() -> Vec<ToolSpec> {
        vec![
            ToolSpec {
                name: TOOL_WRITE.to_string(),
                brief: "维护任务清单（新增/完成/删除/清空）".to_string(),
                description: "维护当前会话的任务清单。多步任务开始时先 add 拆成条目，\
每完成一步用 done 标记；不要用它记录已完成的一次性小事。\
action：add（需 text）/ done（需 id）/ undone（需 id）/ toggle（需 id，翻转完成状态）/ remove（需 id）/ clear。".to_string(),
                input_schema: r#"{"type":"object","required":["action"],"properties":{"action":{"type":"string","enum":["add","done","undone","toggle","remove","clear"]},"id":{"type":"integer","description":"任务 id（done/undone/toggle/remove 必填）"},"text":{"type":"string","description":"任务标题（add 必填，一行）"}}}"#
                    .to_string(),
                capabilities: vec!["todo".to_string()],
                risk: RiskTier::Low,
                concurrency_safe: true,
            },
            ToolSpec {
                name: TOOL_LIST.to_string(),
                brief: "查看任务清单".to_string(),
                description: "列出全部任务及其完成状态。system 提示里只列未完成的前几条，\
本工具用于查看全量或确认状态。".to_string(),
                input_schema: r#"{"type":"object","properties":{}}"#.to_string(),
                capabilities: vec!["todo".to_string()],
                risk: RiskTier::Low,
                concurrency_safe: true,
            },
        ]
    }

    fn prompt_sections() -> Vec<PromptSection> {
        let items = load();
        let open: Vec<&Item> = items.iter().filter(|i| !i.done).collect();
        if open.is_empty() {
            return vec![];
        }
        let mut body = String::from("当前任务清单（未完成部分，用 `todo.write` 维护）：\n");
        for it in open.iter().take(MAX_IN_PROMPT) {
            body.push_str(&format!("- #{} {}\n", it.id, it.text));
        }
        if open.len() > MAX_IN_PROMPT {
            body.push_str(&format!(
                "…另有 {} 条未列出，用 `todo.list` 查看全量。\n",
                open.len() - MAX_IN_PROMPT
            ));
        }
        vec![PromptSection {
            title: "任务清单".to_string(),
            body,
            order: 20,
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
            TOOL_WRITE => write(&req.args),
            TOOL_LIST => list(),
            other => Err(ToolError::InvalidArgs(format!("未知工具：{other}"))),
        }
    }

    fn shutdown() {}
}

/// full world 的 `hooks` 出口：本组件不改流程，一律放行。
impl exports::windpencil::wpa::hooks::Guest for Todo {
    fn on_event(
        _ev: exports::windpencil::wpa::hooks::PluginEvent,
    ) -> exports::windpencil::wpa::hooks::Verdict {
        exports::windpencil::wpa::hooks::Verdict::Pass
    }
}

// ---------------------------------------------------------------------------
// 界面声明（`ui` 导出）
// ---------------------------------------------------------------------------

/// 任务板页：统计 + 清单。
///
/// 为什么由组件声明而不是宿主：数据就在本组件的 kv 里（`todos` 键）。
/// 宿主硬编码这张表，等于让宿主替组件维护它的存储格式——组件的行式格式
/// 一改（比如加一列"优先级"），宿主界面就静默落后一版。
///
/// 反过来，组件声明页也只是"读自己的 kv"，申请不到任何新权限。
impl exports::windpencil::wpa::ui::Guest for Todo {
    fn views() -> Vec<exports::windpencil::wpa::ui::View> {
        use exports::windpencil::wpa::ui::{Block, Form, Lane, Row, Stat, View};
        use windpencil::wpa::types::{Field, FieldKind};

        let items = load();
        let done = items.iter().filter(|i| i.done).count();
        let total = items.len();

        // 两列而不是四列：组件的存储只有 done 一个状态位（`0|3|标题`），
        // 声明四列就得凭空造出"待规划/进行中"——那是**假装有**，点进去还是空。
        let mut todo_lane: Vec<Row> = Vec::new();
        let mut done_lane: Vec<Row> = Vec::new();
        for i in &items {
            let row = Row {
                key: format!("{}", i.id),
                cells: vec![i.text.clone(), format!("#{}", i.id)],
                tone: if i.done { "muted".to_string() } else { "ok".to_string() },
                // 两个按钮都是宿主登记过的动作名：切换完成 / 删除。
                actions: alloc::vec!["todo.toggle".to_string(), "todo.remove".to_string()],
            };
            if i.done {
                done_lane.push(row);
            } else {
                todo_lane.push(row);
            }
        }

        let lanes = alloc::vec![
            Lane { id: "todo".to_string(), title: "待办".to_string(), rows: todo_lane },
            Lane { id: "done".to_string(), title: "已完成".to_string(), rows: done_lane },
        ];

        alloc::vec![View {
            id: "core.todo.tasks".to_string(),
            title: "任务板".to_string(),
            desc: "模型维护的任务清单，落盘在本组件的 kv。".to_string(),
            icon: "task-board".to_string(),
            order: 30,
            // 页头不放"新增"：新增需要文字，入口就是下面的表单块。
            actions: Vec::new(),
            blocks: alloc::vec![
                Block::Stats(alloc::vec![
                    Stat {
                        label: "未完成".to_string(),
                        value: (total - done).to_string(),
                        hint: String::new(),
                    },
                    Stat {
                        label: "已完成".to_string(),
                        value: done.to_string(),
                        hint: String::new(),
                    },
                    Stat {
                        label: "上限".to_string(),
                        value: format!("{total}/{MAX_ITEMS}"),
                        hint: String::new(),
                    },
                ]),
                // 输入框和提交按钮是同一个块：页头放"新增"按钮的话，用户
                // 点按钮后还得在页面中间找输入框——中间隔着统计和看板。
                Block::Form(Form {
                    fields: alloc::vec![Field {
                        key: "text".to_string(),
                        label: "新任务".to_string(),
                        help: "一行一件事；换行会被压成空格".to_string(),
                        kind: FieldKind::Text,
                        section: "tasks".to_string(),
                        restart: false,
                    }],
                    submit: Some("todo.add".to_string()),
                }),
                Block::Board(lanes),
            ],
        }]
    }
}

export!(Todo);
