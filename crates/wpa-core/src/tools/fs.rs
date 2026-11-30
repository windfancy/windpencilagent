//! 文件三件套：`read` / `write` / `edit`。
//!
//! 三者共用 [`Policy`] 的路径判定：先规范化、再判前缀、最后查授权清单。
//! 这里不做"猜用户想改哪个文件"之类的容错——改错文件的代价远高于报错。

use std::time::Instant;

use async_trait::async_trait;
use serde_json::{json, Value};
use wpa_api::{RiskTier, Tool, ToolCtx, ToolResult};

use crate::policy::Policy;
use crate::tools::{truncate, MAX_TOOL_OUTPUT};

const MAX_READ_LINES: usize = 2_000;
const MAX_READ_BYTES: u64 = 4 * 1024 * 1024;

fn get_str(args: &Value, key: &str) -> Result<String, String> {
    args.get(key)
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| format!("缺少参数 `{key}`（字符串）"))
}

fn get_u64(args: &Value, key: &str) -> Option<u64> {
    args.get(key)
        .and_then(Value::as_u64)
        .or_else(|| {
            args.get(key)
                .and_then(Value::as_str)
                .and_then(|s| s.trim().parse().ok())
        })
}

fn elapsed_ms(start: Instant) -> u64 {
    start.elapsed().as_millis() as u64
}

// ---------------------------------------------------------------------------
// read
// ---------------------------------------------------------------------------

pub struct ReadTool;

#[async_trait]
impl Tool for ReadTool {
    fn name(&self) -> &str {
        "read"
    }

    fn brief(&self) -> String {
        "读取工作区内的文本文件，可按行范围分段读取".into()
    }

    fn description(&self) -> String {
        "读取一个文本文件。大文件用 offset/limit 分段读取，超长内容会被截断。二进制文件会被拒绝。".into()
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": {"type": "string", "description": "工作区内相对路径（也接受工作区内的绝对路径）"},
                "offset": {"type": "integer", "description": "起始行号，从 1 计"},
                "limit": {"type": "integer", "description": "最多读取的行数"}
            },
            "required": ["path"]
        })
    }

    fn risk(&self) -> RiskTier {
        RiskTier::Low
    }

    async fn call(&self, ctx: &ToolCtx, args: Value) -> ToolResult {
        let start = Instant::now();
        let out = (|| -> Result<String, String> {
            let raw = get_str(&args, "path")?;
            let policy = Policy::new(ctx);
            let path = policy.resolve(&raw)?;

            let meta = std::fs::metadata(&path)
                .map_err(|e| format!("无法读取 {}：{e}", path.display()))?;
            if !meta.is_file() {
                return Err(format!("{} 不是普通文件", path.display()));
            }
            if meta.len() > MAX_READ_BYTES {
                return Err(format!(
                    "文件过大（{} 字节，上限 {MAX_READ_BYTES}），请改用分段工具或组件处理",
                    meta.len()
                ));
            }

            let bytes = std::fs::read(&path).map_err(|e| format!("读取失败：{e}"))?;
            if bytes.iter().take(8192).any(|b| *b == 0) {
                return Err("看起来是二进制文件，拒绝按文本读取".into());
            }
            let text = String::from_utf8(bytes).map_err(|_| "文件不是合法 UTF-8，拒绝读取".to_string())?;

            let total_lines = text.lines().count();
            let offset = get_u64(&args, "offset").unwrap_or(1).max(1) as usize;
            let limit = get_u64(&args, "limit").unwrap_or(MAX_READ_LINES as u64) as usize;
            let limit = limit.clamp(1, MAX_READ_LINES);

            if offset > total_lines {
                return Err(format!("起始行 {offset} 超出文件总行数 {total_lines}"));
            }

            let mut body = String::new();
            for (i, line) in text.lines().skip(offset - 1).take(limit).enumerate() {
                let no = offset + i;
                body.push_str(&format!("{no:>6}\t{line}\n"));
            }
            let shown_to = (offset - 1 + limit).min(total_lines);
            let header = format!(
                "{}（共 {total_lines} 行，显示 {offset}-{shown_to}）\n",
                path.display()
            );
            Ok(truncate(&format!("{header}{body}"), MAX_TOOL_OUTPUT))
        })();

        match out {
            Ok(c) => ToolResult::success(c).with_duration(elapsed_ms(start)),
            Err(e) => ToolResult::failure(e).with_duration(elapsed_ms(start)),
        }
    }
}

// ---------------------------------------------------------------------------
// write
// ---------------------------------------------------------------------------

pub struct WriteTool;

#[async_trait]
impl Tool for WriteTool {
    fn name(&self) -> &str {
        "write"
    }

    fn brief(&self) -> String {
        "把完整内容写入文件（覆盖），父目录不存在时自动创建".into()
    }

    fn description(&self) -> String {
        "写入文件并覆盖原内容。只用于新建或整体重写；局部修改请用 edit。父目录会自动创建。".into()
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": {"type": "string", "description": "工作区内相对路径"},
                "content": {"type": "string", "description": "完整的新内容"}
            },
            "required": ["path", "content"]
        })
    }

    fn risk(&self) -> RiskTier {
        RiskTier::Medium
    }

    async fn call(&self, ctx: &ToolCtx, args: Value) -> ToolResult {
        let start = Instant::now();
        let out = (|| -> Result<String, String> {
            let raw = get_str(&args, "path")?;
            let content = get_str(&args, "content")?;
            let policy = Policy::new(ctx);
            policy.ensure_writable("写文件")?;
            let path = policy.resolve(&raw)?;

            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)
                    .map_err(|e| format!("创建目录 {} 失败：{e}", parent.display()))?;
            }
            let existed = path.exists();
            std::fs::write(&path, content.as_bytes()).map_err(|e| format!("写入失败：{e}"))?;
            Ok(format!(
                "{} {}（{} 字节）",
                if existed { "已覆盖" } else { "已创建" },
                path.display(),
                content.len()
            ))
        })();

        match out {
            Ok(c) => ToolResult::success(c).with_duration(elapsed_ms(start)),
            Err(e) => ToolResult::failure(e).with_duration(elapsed_ms(start)),
        }
    }
}

// ---------------------------------------------------------------------------
// edit
// ---------------------------------------------------------------------------

pub struct EditTool;

#[async_trait]
impl Tool for EditTool {
    fn name(&self) -> &str {
        "edit"
    }

    fn brief(&self) -> String {
        "对文件做精确字符串替换（默认要求唯一匹配）".into()
    }

    fn description(&self) -> String {
        "把文件中的 old 替换为 new。old 必须唯一匹配；有多处时需显式 replace_all=true。\
         old 必须包含足够上下文以唯一定位，不要只给一行泛泛的代码。".into()
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": {"type": "string", "description": "工作区内相对路径"},
                "old": {"type": "string", "description": "被替换的原文（需唯一匹配）"},
                "new": {"type": "string", "description": "替换后的内容"},
                "replace_all": {"type": "boolean", "description": "是否替换全部匹配，默认 false"}
            },
            "required": ["path", "old", "new"]
        })
    }

    fn risk(&self) -> RiskTier {
        RiskTier::Medium
    }

    async fn call(&self, ctx: &ToolCtx, args: Value) -> ToolResult {
        let start = Instant::now();
        let out = (|| -> Result<String, String> {
            let raw = get_str(&args, "path")?;
            let old = get_str(&args, "old")?;
            let new = get_str(&args, "new")?;
            let all = args
                .get("replace_all")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if old.is_empty() {
                return Err("`old` 不能为空".into());
            }
            let policy = Policy::new(ctx);
            policy.ensure_writable("修改文件")?;
            let path = policy.resolve(&raw)?;

            let text = std::fs::read_to_string(&path)
                .map_err(|e| format!("读取 {} 失败：{e}", path.display()))?;

            // CRLF 容忍：模型给的 old/new 通常只有 \n，直接匹配会"找不到"。
            // 只在文件确实是 CRLF 且 old 不含 \r 时转换，避免破坏已有混排文件。
            let (needle, repl) = if text.contains("\r\n") && !old.contains('\r') {
                (old.replace('\n', "\r\n"), new.replace('\n', "\r\n"))
            } else {
                (old.clone(), new.clone())
            };

            let hits = text.matches(&needle).count();
            if hits == 0 {
                return Err("未找到匹配内容（old 必须与文件中的原文完全一致，含缩进）".into());
            }
            if hits > 1 && !all {
                return Err(format!(
                    "匹配到 {hits} 处，请提供更长的上下文使其唯一，或显式 replace_all=true"
                ));
            }

            let updated = if all {
                text.replace(&needle, &repl)
            } else {
                text.replacen(&needle, &repl, 1)
            };
            std::fs::write(&path, updated.as_bytes())
                .map_err(|e| format!("写回失败：{e}"))?;
            let hits_show = if all { hits } else { 1 };
            Ok(format!("已修改 {}（替换 {hits_show} 处，{} 字节）", path.display(), updated.len()))
        })();

        match out {
            Ok(c) => ToolResult::success(c).with_duration(elapsed_ms(start)),
            Err(e) => ToolResult::failure(e).with_duration(elapsed_ms(start)),
        }
    }
}
