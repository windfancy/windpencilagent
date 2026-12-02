//! `knowledge` 组件：文件式知识库（`knowledge.md` + `learn.jsonl`）→ `kb.search` / `kb.list`。
//!
//! ## 为什么是组件而不是内核工具
//!
//! 知识库不是"产品能力"，是"一类内容"。放内核里意味着内核要知道 md 的 `##` 约定、
//! jsonl 的字段名、检索打分规则——这些都是可替换的实现细节。做成组件后：
//! 想换向量检索就换一个组件，内核一行不改。
//!
//! ## 内容格式（**沿用旧的，这是用户数据不是框架**）
//!
//! ```text
//! <data>/knowledge/<库名>/knowledge.md   手写知识，`## 标题` 分段
//! <data>/knowledge/<库名>/learn.jsonl    学习沉淀，每行一个 {"id","title","body"}
//! ```
//!
//! 框架可以随时改（dll → wasm），但用户已经写好的知识文件不该因为"换了个容器"
//! 而读不出来。因此载体换了、实现重写了，**文件格式保持原样**。
//!
//! ## 权限面
//!
//! full world：只 import `filesystem`（只读）与 `kv`（读宿主预置的 `app.data`）。
//! 不联网、不起进程、不回调其它工具。宿主侧 `[components].fs_roots` 必须包含
//! `<data>`，否则每次调用都会得到明确的"未授予 filesystem 能力"。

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

const TOOL_SEARCH: &str = "kb.search";
const TOOL_LIST: &str = "kb.list";

/// 单条命中正文回传上限（字符）。超出截断：宁可让模型再调一次，也不要把
/// 整篇知识塞进上下文——一轮就吃掉几千 token，且模型通常只需要开头几句。
const MAX_BODY_CHARS: usize = 600;
/// 一次检索最多返回几条（参数上限，防模型写 `limit=10000`）。
const MAX_HITS: usize = 20;
/// 提示词里最多列几个库名，避免"装了 50 个库"把 system prompt 撑爆。
const MAX_KBS_IN_PROMPT: usize = 12;

struct Knowledge;

// ---------------------------------------------------------------------------
// 数据模型与加载
// ---------------------------------------------------------------------------

/// 一条知识条目。`id` 与 `title` 分开：`learn.jsonl` 里 id 是 `exp-00001`，
/// 标题是人话——检索时两者都要能命中。
struct Entry {
    kb: String,
    id: String,
    title: String,
    body: String,
}

impl Entry {
    fn haystack(&self) -> String {
        format!("{} {} {}", self.id, self.title, self.body).to_lowercase()
    }
}

struct Kb {
    name: String,
    entries: Vec<Entry>,
}

/// 知识库根目录：宿主预置的 `app.data` + `/knowledge`。
///
/// 不猜 `./data`：从别的目录启动时那会静默读到空库。宿主没给就直接报错
/// ——"没有知识库"和"路径猜错了"必须能区分开。
fn kb_root() -> Result<String, ToolError> {
    match kv::get("app.data") {
        Ok(Some(d)) if !d.trim().is_empty() => Ok(format!("{}/knowledge", d.trim_end_matches('/'))),
        Ok(_) => Err(ToolError::Runtime(
            "宿主未预置 app.data：无法定位知识库目录".into(),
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

/// 加载全部知识库（可按名字过滤）。读不出来的库直接跳过：一个库的格式坏了
/// 不该让其余库也检索不了。
fn load_kbs(only: Option<&str>) -> Result<Vec<Kb>, ToolError> {
    let root = kb_root()?;
    let names = filesystem::list_dir(&root).map_err(|e| {
        ToolError::Runtime(format!(
            "列出知识库目录失败（{root}）：{e:?}。检查 [components].fs_roots 是否包含数据目录"
        ))
    })?;

    let mut out: Vec<Kb> = Vec::new();
    for name in names {
        if let Some(f) = only {
            if f != name {
                continue;
            }
        }
        let dir = format!("{root}/{name}");
        if !is_dir(&dir) {
            continue;
        }
        let mut entries = Vec::new();
        if let Some(md) = read_text(&format!("{dir}/knowledge.md")) {
            entries.extend(parse_markdown(&name, &md));
        }
        // 学习沉淀：上一轮写回的条目，与手写条目同场检索。
        if let Some(jsonl) = read_text(&format!("{dir}/learn.jsonl")) {
            entries.extend(parse_jsonl(&name, &jsonl));
        }
        if !entries.is_empty() {
            out.push(Kb { name, entries });
        }
    }
    Ok(out)
}

/// `## 标题` 分段。一级标题与前言段落丢弃：它们是库的说明，不是可检索条目。
fn parse_markdown(kb: &str, text: &str) -> Vec<Entry> {
    let mut out: Vec<Entry> = Vec::new();
    let mut title = String::new();
    let mut body = String::new();
    let flush = |title: &mut String, body: &mut String, out: &mut Vec<Entry>| {
        let t = title.trim();
        if !t.is_empty() && !body.trim().is_empty() {
            out.push(Entry {
                kb: kb.to_string(),
                id: t.to_string(),
                title: t.to_string(),
                body: body.trim().to_string(),
            });
        }
        title.clear();
        body.clear();
    };
    for line in text.lines() {
        if let Some(rest) = line.trim().strip_prefix("## ") {
            flush(&mut title, &mut body, &mut out);
            title.push_str(rest.trim());
        } else if !title.is_empty() {
            body.push_str(line);
            body.push('\n');
        }
    }
    flush(&mut title, &mut body, &mut out);
    out
}

/// `learn.jsonl`：每行一个对象。坏行跳过，不整库失败。
fn parse_jsonl(kb: &str, text: &str) -> Vec<Entry> {
    let mut out = Vec::new();
    for line in text.lines() {
        let l = line.trim();
        if l.is_empty() || l.starts_with('#') {
            continue;
        }
        let id = json_field(l, "id").unwrap_or_default();
        let title = json_field(l, "title").unwrap_or_else(|| id.clone());
        let body = json_field(l, "body").unwrap_or_default();
        if id.is_empty() && title.is_empty() {
            continue;
        }
        out.push(Entry {
            kb: kb.to_string(),
            id,
            title,
            body,
        });
    }
    out
}

// ---------------------------------------------------------------------------
// 检索打分
// ---------------------------------------------------------------------------

/// 分级打分：精确 id > id 包含 > 标题 > 词命中 > 整串模糊。
///
/// 用整数而不是浮点：分数只用来排序，精度毫无意义，而 f32 在 no_std 下
/// 又要拖进一堆比较函数。
fn score(q: &str, terms: &[&str], e: &Entry) -> i32 {
    let id = e.id.to_lowercase();
    let title = e.title.to_lowercase();
    let hay = e.haystack();

    let mut s = 0;
    if id == q {
        s += 1000;
    } else if !id.is_empty() && id.contains(q) {
        s += 200;
    }
    if title.contains(q) {
        s += 100;
    }
    let mut hits = 0;
    for t in terms {
        if title.contains(t) {
            s += 40;
            hits += 1;
        } else if hay.contains(t) {
            s += 10;
            hits += 1;
        }
    }
    if !terms.is_empty() && hits == terms.len() {
        s += 20;
    }
    if s == 0 && hay.contains(q) {
        s += 5;
    }
    s
}

/// 命中片段：截 `MAX_BODY_CHARS`，并尽量在断句处收尾。
fn snippet(body: &str) -> (String, bool) {
    let total = body.chars().count();
    if total <= MAX_BODY_CHARS {
        return (body.to_string(), false);
    }
    let cut: String = body.chars().take(MAX_BODY_CHARS).collect();
    let trimmed = match cut.rfind(['。', '；', '\n']) {
        Some(i) if i > MAX_BODY_CHARS / 2 => cut[..=i].to_string(),
        _ => cut,
    };
    (trimmed, true)
}

// ---------------------------------------------------------------------------
// 工具实现
// ---------------------------------------------------------------------------

fn search(args: &str) -> Result<ToolReply, ToolError> {
    let raw = arg_str(args, "query")?;
    let q = raw.trim().to_lowercase();
    if q.is_empty() {
        return Err(ToolError::InvalidArgs(
            "query 不能为空：知识检索需要具体的关键词或条目名".into(),
        ));
    }
    let limit = arg_usize(args, "limit")
        .unwrap_or(5)
        .clamp(1, MAX_HITS);
    let only = arg_str_opt(args, "kb");
    let terms: Vec<&str> = q.split_whitespace().filter(|t| !t.is_empty()).collect();

    let kbs = load_kbs(only.as_deref())?;
    if kbs.is_empty() {
        return Ok(ToolReply {
            ok: true,
            summary: "没有可检索的知识库（<data>/knowledge 下没有含条目的目录）".into(),
            detail: None,
            duration_ms: 0,
        });
    }

    let mut scored: Vec<(i32, &Entry)> = Vec::new();
    for kb in &kbs {
        for e in &kb.entries {
            let s = score(&q, &terms, e);
            if s > 0 {
                scored.push((s, e));
            }
        }
    }
    scored.sort_by(|a, b| b.0.cmp(&a.0));

    if scored.is_empty() {
        let names: Vec<&str> = kbs.iter().map(|k| k.name.as_str()).collect();
        return Ok(ToolReply {
            ok: true,
            summary: format!(
                "在 {} 个知识库（{}）中没有匹配 `{}` 的条目。改换关键词再试，或如实说没查到。",
                kbs.len(),
                names.join("、"),
                raw.trim()
            ),
            detail: None,
            duration_ms: 0,
        });
    }

    let mut summary = format!("命中 {} 条（按相关度降序）：", scored.len().min(limit));
    let mut hits_json = String::new();
    for (i, (s, e)) in scored.iter().take(limit).enumerate() {
        let (body, cut) = snippet(&e.body);
        let tail = if cut { "…（已截断）" } else { "" };
        summary.push_str(&format!(
            "\n{}. [{}] {}（{} 分）{}{}",
            i + 1,
            e.kb,
            e.title,
            s,
            if e.body.trim().is_empty() { "" } else { "：" },
            body.replace('\n', " ")
        ));
        if cut {
            summary.push_str(tail);
        }
        if !hits_json.is_empty() {
            hits_json.push(',');
        }
        hits_json.push_str(&format!(
            r#"{{"kb":"{}","id":"{}","title":"{}","score":{},"body":"{}"}}"#,
            escape(&e.kb),
            escape(&e.id),
            escape(&e.title),
            s,
            escape(&body)
        ));
    }

    Ok(ToolReply {
        ok: true,
        summary,
        detail: Some(DetailBody::Json(format!(
            r#"{{"query":"{}","total":{},"hits":[{}]}}"#,
            escape(raw.trim()),
            scored.len(),
            hits_json
        ))),
        duration_ms: 0,
    })
}

fn list(args: &str) -> Result<ToolReply, ToolError> {
    let _ = args;
    let kbs = load_kbs(None)?;
    if kbs.is_empty() {
        return Ok(ToolReply {
            ok: true,
            summary: "没有知识库（<data>/knowledge 下没有含条目的目录）".into(),
            detail: None,
            duration_ms: 0,
        });
    }
    let mut summary = format!("{} 个知识库：", kbs.len());
    let mut json = String::new();
    for kb in &kbs {
        let titles: Vec<&str> = kb.entries.iter().take(8).map(|e| e.title.as_str()).collect();
        summary.push_str(&format!(
            "\n- {}（{} 条）：{}{}",
            kb.name,
            kb.entries.len(),
            titles.join("、"),
            if kb.entries.len() > titles.len() { "…" } else { "" }
        ));
        if !json.is_empty() {
            json.push(',');
        }
        json.push_str(&format!(
            r#"{{"kb":"{}","count":{}}}"#,
            escape(&kb.name),
            kb.entries.len()
        ));
    }
    Ok(ToolReply {
        ok: true,
        summary,
        detail: Some(DetailBody::Json(format!(r#"{{"kbs":[{}]}}"#, json))),
        duration_ms: 0,
    })
}

// ---------------------------------------------------------------------------
// 组件导出
// ---------------------------------------------------------------------------

impl Guest for Knowledge {
    fn describe() -> PluginManifest {
        PluginManifest {
            id: "core.knowledge".to_string(),
            name: "知识库检索".to_string(),
            version: "0.1.0".to_string(),
            abi: "wpa@1.1.0".to_string(),
            sandbox: "full".to_string(),
            description: "文件式知识库的分级检索（knowledge.md + learn.jsonl）".to_string(),
            capabilities: vec!["knowledge".to_string(), "retrieval".to_string()],
            depends_on: vec![],
            phases: vec![],
            min_host_version: None,
            hook_priority: 100,
        }
    }

    fn tools() -> Vec<ToolSpec> {
        vec![
            ToolSpec {
                name: TOOL_SEARCH.to_string(),
                brief: "按关键词检索知识库条目".to_string(),
                description: "在已装载的知识库里检索条目：先精确匹配条目 id，再匹配标题，\
最后检索正文关键词。用于查证具体技术事实（版本、参数、命令、CVE、内部规范等）。\
返回最相关的若干条及其正文摘要。查不到就是查不到——不要凭印象编造。"
                    .to_string(),
                input_schema: r#"{"type":"object","required":["query"],"properties":{"query":{"type":"string","description":"关键词或条目名，多个词用空格分隔"},"limit":{"type":"integer","description":"返回条数上限，默认 5，最多 20"},"kb":{"type":"string","description":"只查指定知识库（可选）"}}}"#
                    .to_string(),
                capabilities: vec!["knowledge".to_string()],
                risk: RiskTier::Low,
                concurrency_safe: true,
            },
            ToolSpec {
                name: TOOL_LIST.to_string(),
                brief: "列出知识库与条目名".to_string(),
                description: "列出已装载的知识库、各自条目数与部分条目标题。\
不确定该查什么词、或想确认某类知识是否存在时先调它，再决定 kb.search 的关键词。"
                    .to_string(),
                input_schema: r#"{"type":"object","properties":{}}"#.to_string(),
                capabilities: vec!["knowledge".to_string()],
                risk: RiskTier::Low,
                concurrency_safe: true,
            },
        ]
    }

    fn risk_for(_tool: String, _args: String) -> RiskTier {
        // 只读检索，参数不影响风险。
        RiskTier::Low
    }

    fn call(req: ToolRequest) -> Result<ToolReply, ToolError> {
        match req.tool.as_str() {
            TOOL_SEARCH => search(&req.args),
            TOOL_LIST => list(&req.args),
            other => Err(ToolError::InvalidArgs(format!("未知工具：{other}"))),
        }
    }

    /// 装配期算一次：告诉模型"有这些库、该查的时候查"。
    ///
    /// 不把条目正文写进来——那是 `kb.search` 的活。这里只报库名与规模，
    /// 相当于一份目录，几十个 token。
    fn prompt_sections() -> Vec<PromptSection> {
        let Ok(kbs) = load_kbs(None) else {
            // 读不到（未授权 / 目录不存在）就不注入：提示词里写着"有知识库"
            // 但工具调不动，比不写更糟——模型会反复尝试。
            return vec![];
        };
        if kbs.is_empty() {
            return vec![];
        }
        let total: usize = kbs.iter().map(|k| k.entries.len()).sum();
        let names: Vec<String> = kbs
            .iter()
            .take(MAX_KBS_IN_PROMPT)
            .map(|k| format!("{}（{} 条）", k.name, k.entries.len()))
            .collect();
        let more = if kbs.len() > names.len() {
            format!("，另有 {} 个库", kbs.len() - names.len())
        } else {
            String::new()
        };
        vec![PromptSection {
            title: "知识库".to_string(),
            body: format!(
                "已装载 {} 个知识库共 {} 条：{}{}。\n\
涉及具体技术事实（版本、参数、命令、编号、内部规范）时，先调 `kb.search` 查证；\
查不到就如实说没有，不要凭印象编造。不确定该用什么关键词时先调 `kb.list` 看目录。",
                kbs.len(),
                total,
                names.join("、"),
                more
            ),
            order: 40,
        }]
    }

    fn settings() -> SettingsSchema {
        SettingsSchema { cards: vec![] }
    }

    fn shutdown() {}
}

/// full world 必须实现 `hooks`（`world full-plugin` 从 standard 继承了它）。
///
/// 本组件不介入流程：一律 `pass`。押上"我什么都不改"比押上"我在什么时机
/// 应该拦一下"更安全——后者出错就是拦掉用户的操作。
impl exports::windpencil::wpa::hooks::Guest for Knowledge {
    fn on_event(_ev: exports::windpencil::wpa::hooks::PluginEvent) -> exports::windpencil::wpa::hooks::Verdict {
        exports::windpencil::wpa::hooks::Verdict::Pass
    }
}

// ---------------------------------------------------------------------------
// 极简 JSON 取值 / 转义（不引 serde：组件侧依赖越少，体积与攻击面越小）
// ---------------------------------------------------------------------------

/// 从一段 JSON 文本里取字符串字段。用于解析 `learn.jsonl` 与工具参数。
///
/// 只认 `"key": "value"` 这一种形状：这两个来源都是我们自己写的，
/// 不是通用 JSON 解析器，也不假装是。
fn json_field(raw: &str, key: &str) -> Option<String> {
    let needle = format!("\"{key}\"");
    let mut from = 0usize;
    loop {
        let i = raw[from..].find(&needle)? + from;
        let rest = raw[i + needle.len()..].trim_start();
        let Some(rest) = rest.strip_prefix(':') else {
            from = i + needle.len();
            continue;
        };
        let rest = rest.trim_start();
        let Some(rest) = rest.strip_prefix('"') else {
            from = i + needle.len();
            continue;
        };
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
                    None => return None,
                },
                other => out.push(other),
            }
        }
        return None;
    }
}

fn arg_str(raw: &str, key: &str) -> Result<String, ToolError> {
    json_field(raw, key).ok_or_else(|| ToolError::InvalidArgs(format!("缺少 {key} 字段（字符串）")))
}

fn arg_str_opt(raw: &str, key: &str) -> Option<String> {
    json_field(raw, key).filter(|s| !s.trim().is_empty())
}

/// 取整数字段。JSON 里可能是 `5` 也可能是 `"5"`，两种都认。
fn arg_usize(raw: &str, key: &str) -> Option<usize> {
    if let Some(s) = json_field(raw, key) {
        return s.trim().parse().ok();
    }
    let needle = format!("\"{key}\"");
    let i = raw.find(&needle)?;
    let rest = raw[i + needle.len()..].trim_start().strip_prefix(':')?;
    let digits: String = rest
        .trim_start()
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect();
    digits.parse().ok()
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

/// 知识库暂无独立页面：它的内容已经通过 `kb.search` 以"提示词注入 + 工具回显"
/// 的方式进入对话，再单独给一页只是重复展示。
///
/// 之所以仍然实现这个出口：`full-plugin` world 声明了 `export ui`，
/// 不实现就装不进去。返回空表是合法答案——宿主会跳过，不会多出一个空页。
impl exports::windpencil::wpa::ui::Guest for Knowledge {
    fn views() -> Vec<exports::windpencil::wpa::ui::View> {
        Vec::new()
    }
}

export!(Knowledge);
