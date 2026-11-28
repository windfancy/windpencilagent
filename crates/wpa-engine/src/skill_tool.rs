//! `skill.load`：按名称加载技能正文（渐进披露的取数端）。
//!
//! 技能**目录**（名称 + 触发场景）由 system prompt 注入，正文只在模型主动调用本工具
//! 时才进上下文——技能数量增长不膨胀提示词。
//!
//! 技能来自全局技能组（`plugins/skills/<name>/SKILL.md`），装配期按「领域声明 →
//! 空间白名单」逐级收窄后写入本表。表用 `RwLock` 而不是不可变引用，因为工具只在
//! 装配时注册一次（内核按 (kind, name) 去重），会话重建时整表替换内容。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::time::Instant;

use async_trait::async_trait;
use serde_json::{json, Value};

use kern_core::model::{ExecutionContext, RiskLevel};
use toolkit_core::tools::{Tool, ToolResult};

/// 正文回传上限（字符）。超出截断并给出绝对路径，模型可再用 `file.read` 读全。
pub const MAX_BODY_CHARS: usize = 8_000;
/// 资源清单最多列几条（避免一个技能塞几百个文件把返回撑爆）。
const MAX_ASSETS: usize = 20;

/// 一条可加载技能。
#[derive(Debug, Clone)]
pub struct SkillEntry {
    pub name: String,
    /// 触发场景（进目录的那句话）。
    pub trigger: String,
    pub body: String,
    /// 技能目录：资源相对路径以它为根，一并发给模型便于 `file.read`。
    pub dir: PathBuf,
}

/// 技能表句柄（注册一次，装配时整表替换）。
pub type SkillTable = Arc<RwLock<BTreeMap<String, SkillEntry>>>;

pub fn new_table() -> SkillTable {
    Arc::new(RwLock::new(BTreeMap::new()))
}

/// 整表替换：装配期算出「本领域可用的技能」后调用。
pub fn replace_table(table: &SkillTable, entries: Vec<SkillEntry>) {
    if let Ok(mut w) = table.write() {
        w.clear();
        for e in entries {
            if !e.name.trim().is_empty() {
                w.insert(e.name.clone(), e);
            }
        }
    }
}

pub struct SkillLoadTool {
    table: SkillTable,
}

impl SkillLoadTool {
    pub fn new(table: SkillTable) -> Self {
        Self { table }
    }
}

#[async_trait]
impl Tool for SkillLoadTool {
    fn name(&self) -> &str {
        "skill.load"
    }

    fn description(&self) -> String {
        "按名称加载技能的完整正文（方法论）。system 提示里的「可用技能目录」只给名称与\
触发场景，不展开正文；任务命中某技能的触发场景时先调用本工具取正文，再按正文步骤执行。\
参数：name=技能名（照抄目录里的名字，不要翻译或改写）。"
            .into()
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "required": ["name"],
            "properties": {
                "name": {
                    "type": "string",
                    "description": "技能名（「可用技能目录」里列出的名字）"
                }
            }
        })
    }

    fn risk(&self) -> RiskLevel {
        RiskLevel::Low
    }

    async fn call(&self, _ctx: &ExecutionContext, args: Value) -> ToolResult {
        let start = Instant::now();
        let ms = || start.elapsed().as_millis() as u64;

        let name = args
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        if name.is_empty() {
            return ToolResult::error("缺少 name 参数（要加载的技能名）", ms());
        }

        let Ok(map) = self.table.read() else {
            return ToolResult::error("技能表读取失败（锁中毒）", ms());
        };
        if map.is_empty() {
            return ToolResult::error(
                "当前领域没有可用技能：未在领域页引用任何技能，或全局技能未启用",
                ms(),
            );
        }
        let Some(entry) = map.get(&name) else {
            let mut names: Vec<&str> = map.keys().map(String::as_str).collect();
            names.sort_unstable();
            return ToolResult::error(
                format!("技能 `{name}` 不存在。可用技能：{}", names.join("、")),
                ms(),
            );
        };

        let total = entry.body.chars().count();
        let (body, truncated) = if total > MAX_BODY_CHARS {
            (
                entry.body.chars().take(MAX_BODY_CHARS).collect::<String>(),
                true,
            )
        } else {
            (entry.body.clone(), false)
        };
        if body.trim().is_empty() {
            return ToolResult::error(format!("技能 `{name}` 的正文为空（SKILL.md 没有内容）"), ms());
        }

        let assets = list_assets(&entry.dir);
        let path = entry.dir.join("SKILL.md");
        let detail = json!({
            "name": entry.name,
            "trigger": entry.trigger,
            "dir": entry.dir.display().to_string(),
            "path": path.display().to_string(),
            "chars": total,
            "truncated": truncated,
            "assets": assets,
            "body": body,
        });
        let tail = if truncated {
            format!(
                "（正文 {total} 字，已截断到 {MAX_BODY_CHARS} 字；完整内容用 file.read 读 {}）",
                path.display()
            )
        } else {
            String::new()
        };
        ToolResult::json(
            format!(
                "技能 `{}` 已加载：{total} 字，{}{tail}",
                entry.name,
                if assets.is_empty() {
                    "无附带资源".to_string()
                } else {
                    format!("{} 个资源", assets.len())
                }
            ),
            detail,
            ms(),
        )
    }
}

/// 技能目录里的附带资源（不含清单与正文本身），最多 `MAX_ASSETS` 条。
fn list_assets(dir: &Path) -> Vec<String> {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out: Vec<String> = rd
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().to_string();
            if name == "SKILL.md" || name == "PnC.toml" || name.starts_with('.') {
                return None;
            }
            let ft = e.file_type().ok()?;
            // 目录加斜杠，模型据此决定用 file.read 还是列目录
            Some(if ft.is_dir() { format!("{name}/") } else { name })
        })
        .collect();
    out.sort();
    out.truncate(MAX_ASSETS);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use kern_core::model::{AgentId, SessionId, TaskId};

    fn ctx() -> ExecutionContext {
        ExecutionContext {
            session_id: SessionId::new(),
            agent_id: AgentId::new("a-test"),
            task_id: TaskId::new("t-test"),
            target: String::new(),
            risk: RiskLevel::Low,
            approved: true,
            scope: Vec::new(),
            workspace: Default::default(),
        }
    }

    fn entry(name: &str, body: &str) -> SkillEntry {
        SkillEntry {
            name: name.into(),
            trigger: "做这件事的时候用".into(),
            body: body.into(),
            dir: std::env::temp_dir(),
        }
    }

    fn detail_text(r: &ToolResult) -> String {
        r.detail
            .as_ref()
            .map(|v| v.to_string())
            .unwrap_or_default()
    }

    #[tokio::test]
    async fn loads_body_by_name() {
        let table = new_table();
        replace_table(&table, vec![entry("pdf", "第一步：拆页；第二步：OCR")]);
        let tool = SkillLoadTool::new(table);
        let r = tool.call(&ctx(), json!({"name": "pdf"})).await;
        assert!(r.ok, "{}", r.summary);
        assert!(r.summary.contains("已加载"));
        let d = detail_text(&r);
        assert!(d.contains("第一步"), "{d}");
        assert!(d.contains("SKILL.md"), "{d}");
    }

    #[tokio::test]
    async fn unknown_name_lists_available() {
        let table = new_table();
        replace_table(&table, vec![entry("pdf", "x"), entry("ocr", "y")]);
        let tool = SkillLoadTool::new(table);
        let r = tool.call(&ctx(), json!({"name": "nope"})).await;
        assert!(!r.ok);
        assert!(r.summary.contains("ocr") && r.summary.contains("pdf"), "{}", r.summary);
    }

    #[tokio::test]
    async fn empty_table_and_missing_arg_are_reported() {
        let tool = SkillLoadTool::new(new_table());
        assert!(!tool.call(&ctx(), json!({"name": "x"})).await.ok);
        let table = new_table();
        replace_table(&table, vec![entry("x", "正文")]);
        let tool = SkillLoadTool::new(table);
        assert!(!tool.call(&ctx(), json!({})).await.ok);
    }

    #[tokio::test]
    async fn long_body_is_truncated_with_path() {
        let table = new_table();
        let long: String = "字".repeat(MAX_BODY_CHARS + 100);
        replace_table(&table, vec![entry("long", &long)]);
        let tool = SkillLoadTool::new(table);
        let r = tool.call(&ctx(), json!({"name": "long"})).await;
        assert!(r.ok);
        assert!(detail_text(&r).contains("\"truncated\":true"));
        assert!(r.summary.contains("截断"));
    }

    #[test]
    fn replace_table_drops_blank_names() {
        let table = new_table();
        replace_table(&table, vec![entry("", "空名"), entry("ok", "正文")]);
        let map = table.read().unwrap();
        assert_eq!(map.len(), 1);
        assert!(map.contains_key("ok"));
    }
}
