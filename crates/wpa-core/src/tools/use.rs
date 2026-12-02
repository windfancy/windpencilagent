//! `use`：按名字调用**不在直接工具面里**的工具。
//!
//! 存在理由：扩展工具（领域私有的本机程序、可热插拔的进程型插件）如果用
//! "命令行"的形态交给模型，它只能拿 `bash` 去拼
//! `"C:\Tools\cleaner.exe" --dir "D:\x" --level 3`。后果有三层：
//!
//! 1. **参数丢失结构**：模型自己猜引号与顺序，路径带空格或 `&` 时语言模型
//!    几乎必然拼错，而错误表现为"插件没反应"，不是"参数错了"；
//! 2. **注入面**：拼进 shell 的那一刻，参数里的 `&`、`|`、`%VAR%` 就变成了
//!    命令的一部分——插件参数成了新的命令注入入口；
//! 3. **风险不可归因**：审批卡片上只有一条 `bash` 命令，用户看不出
//!    "我允许的到底是哪个插件、它会被传什么"，也就无从判断该不该点允许。
//!
//! `use(target, args)` 把这三件事一次收掉：目标是一个真实的 [`Tool`]，
//! 参数是 JSON，风险按目标自己的档位算。
//!
//! ## 边界
//!
//! 内核**不认识**"插件"这个词。它只拿到一张 `name → Arc<dyn Tool>` 的表，
//! 谁装进来的它对谁负责。领域解析、exe 启动方式、argv 模板，全在装配层
//! （`wpa-engine` 的 `external_tool`）。这条边界是硬的：`cargo tree -p wpa-core`
//! 里不能因为 `use` 冒出 wasmtime 或 toml。
//!
//! ## 为什么不给 `use` 加"列出全部工具"的子命令
//!
//! 目录已经在 `description()` 里了。再加一个 `list` 动作，模型会先 `list`
//! 再 `use`，凭空多一轮往返，还多一次"它列的和它调的不是同一批"的可能。

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Instant;

use async_trait::async_trait;
use serde_json::{json, Value};
use wpa_api::{RiskTier, Tool, ToolCtx, ToolResult};

pub struct UseTool {
    /// 目录按名字排序：`description()` 会进每轮的 system prompt，
    /// 顺序不稳定会让前缀缓存整段失效（每轮都像"新对话"）。
    targets: BTreeMap<String, Arc<dyn Tool>>,
    /// 目录里的最高风险档。`risk()` 只用于展示，宁可显示 High 也不显示 Low——
    /// 真实档位由 [`Tool::risk_for`] 按目标算，审批走的是后者。
    max_risk: RiskTier,
}

impl UseTool {
    /// 重名**拒绝**：目录里两个同名目标，模型永远只能调到先来的那个，
    /// 而它对"为什么调不到另一个"没有任何线索。装配层负责去重。
    pub fn new(targets: Vec<Arc<dyn Tool>>) -> Result<Self, String> {
        let mut map: BTreeMap<String, Arc<dyn Tool>> = BTreeMap::new();
        for t in targets {
            let name = t.name().to_string();
            if map.contains_key(&name) {
                return Err(format!("`use` 的目标名重复：{name}"));
            }
            map.insert(name, t);
        }
        let max_risk = map
            .values()
            .map(|t| t.risk())
            .max()
            .unwrap_or(RiskTier::Low);
        Ok(Self {
            targets: map,
            max_risk,
        })
    }

    pub fn is_empty(&self) -> bool {
        self.targets.is_empty()
    }

    pub fn target_names(&self) -> Vec<String> {
        self.targets.keys().cloned().collect()
    }

    fn catalog(&self) -> String {
        self.targets
            .iter()
            .map(|(n, t)| format!("- `{n}`（{}）：{}", t.risk().as_str(), t.brief()))
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// 参数名列表：只用于错误消息，告诉模型"这个目标要哪些键"。
    fn required_of(tool: &dyn Tool) -> Vec<String> {
        tool.input_schema()
            .get("required")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect())
            .unwrap_or_default()
    }
}

#[async_trait]
impl Tool for UseTool {
    fn name(&self) -> &str {
        "use"
    }

    fn brief(&self) -> String {
        "调用扩展工具（插件 / 领域私有本机程序）；直接可见的工具不要走这里".into()
    }

    fn description(&self) -> String {
        let mut s = String::from(
            "按名字调用未直接出现在工具面里的扩展工具（插件、领域私有的本机程序）。\n\
             **直接可见的工具不要走这里**——它们有自己的名字，直接调即可。\n\
             \n\
             用法：`use(target, args)`。只给 `target` 不给 `args` 时，返回该工具的参数说明\
             （不确定参数怎么填时先这样问一次）。\n\
             \n\
             ## 可调用的目标\n",
        );
        s.push_str(&self.catalog());
        s
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "target": {
                    "type": "string",
                    "description": "目标工具名（形如 `ext.cleaner`），取自下方清单"
                },
                "args": {
                    "type": "object",
                    "description": "目标工具的参数对象；省略或 null = 只返回该工具的参数说明"
                }
            },
            "required": ["target"]
        })
    }

    fn risk(&self) -> RiskTier {
        self.max_risk
    }

    /// 风险委托给目标：`use` 本身没有行为，行为全在目标里。
    /// 未知目标返回 `Critical`（与注册表对未知工具的口径一致：fail-closed）。
    fn risk_for(&self, args: &Value) -> RiskTier {
        let Some(name) = args.get("target").and_then(Value::as_str) else {
            return RiskTier::Critical;
        };
        match self.targets.get(name.trim()) {
            Some(t) => match args.get("args") {
                Some(inner) if inner.is_object() => t.risk_for(inner),
                _ => t.risk(),
            },
            None => RiskTier::Critical,
        }
    }

    async fn call(&self, ctx: &ToolCtx, args: Value) -> ToolResult {
        let start = Instant::now();
        let raw = args.get("target").and_then(Value::as_str).unwrap_or("");
        let name = raw.trim();
        if name.is_empty() {
            return ToolResult::failure("缺少参数 `target`（目标工具名）");
        }
        let Some(tool) = self.targets.get(name) else {
            return ToolResult::failure(format!(
                "没有名为 `{name}` 的可调用工具。可用目标：{}",
                self.targets.keys().cloned().collect::<Vec<_>>().join("、")
            ));
        };

        // 省略 args = 自描述。这不是"宽容"，而是必要的：`use` 的 description
        // 只放得下一句话简介，参数细节必须有一条按需取用的路，否则模型只能猜。
        let inner = match args.get("args") {
            None | Some(Value::Null) => {
                let schema = serde_json::to_string_pretty(&tool.input_schema())
                    .unwrap_or_else(|_| "{}".into());
                return ToolResult::success(format!(
                    "`{name}`——{}\n\n{}\n\n参数 schema：\n{schema}",
                    tool.risk().as_str(),
                    tool.description()
                ))
                .with_duration(start.elapsed().as_millis() as u64);
            }
            Some(v) if v.is_object() => v.clone(),
            Some(_) => {
                return ToolResult::failure(format!(
                    "`args` 必须是 JSON 对象；`{name}` 需要的是：{}",
                    Self::required_of(tool.as_ref()).join("、")
                ))
            }
        };

        // 内层工具的必填由这里补拦：注册表只校验 `use` 自己的 schema（只有 target），
        // 不校验目标。少了这一步，缺参就会以"空值跑一遍"的形态出现在插件里。
        let missing = wpa_api::missing_required(&tool.input_schema(), &inner);
        if !missing.is_empty() {
            return ToolResult::failure(format!(
                "`{name}` 缺少必填参数：{}。可先只传 target 查看完整说明。",
                missing.join("、")
            ));
        }

        let mut r = tool.call(ctx, inner).await;
        // 审计里必须能回溯到真实工具：只看 `use` 一条，等于把"谁干的"抹掉了。
        r.detail = Some(match r.detail.take() {
            Some(Value::Object(mut o)) => {
                o.insert("via".into(), Value::String(name.to_string()));
                Value::Object(o)
            }
            Some(other) => json!({ "via": name, "inner": other }),
            None => json!({ "via": name }),
        });
        if r.duration_ms == 0 {
            r.duration_ms = start.elapsed().as_millis() as u64;
        }
        r
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Probe {
        name: &'static str,
        risk: RiskTier,
        schema: Value,
        seen: Arc<std::sync::Mutex<Vec<Value>>>,
    }

    impl Probe {
        fn new(name: &'static str, risk: RiskTier, schema: Value) -> (Self, Arc<std::sync::Mutex<Vec<Value>>>) {
            let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
            (
                Self {
                    name,
                    risk,
                    schema,
                    seen: seen.clone(),
                },
                seen,
            )
        }
    }

    #[async_trait]
    impl Tool for Probe {
        fn name(&self) -> &str {
            self.name
        }
        fn brief(&self) -> String {
            format!("{} 的简介", self.name)
        }
        fn description(&self) -> String {
            format!("{} 的完整说明", self.name)
        }
        fn input_schema(&self) -> Value {
            self.schema.clone()
        }
        fn risk(&self) -> RiskTier {
            self.risk
        }
        async fn call(&self, _ctx: &ToolCtx, args: Value) -> ToolResult {
            self.seen.lock().unwrap().push(args.clone());
            ToolResult::success(format!("{} 收到 {}", self.name, args))
                .with_detail(json!({ "inner_ok": true }))
        }
    }

    fn ctx() -> ToolCtx {
        ToolCtx::new("s")
    }

    #[tokio::test]
    async fn schema_only_call_returns_target_description() {
        let (p, _) = Probe::new("ext.a", RiskTier::High, json!({"type": "object"}));
        let u = UseTool::new(vec![Arc::new(p)]).unwrap();
        let r = u.call(&ctx(), json!({"target": "ext.a"})).await;
        assert!(r.ok);
        assert!(r.content.contains("ext.a 的完整说明"), "实际：{}", r.content);
        assert!(r.content.contains("参数 schema"), "实际：{}", r.content);
    }

    #[tokio::test]
    async fn args_are_forwarded_verbatim_and_marked_via() {
        let (p, seen) = Probe::new(
            "ext.a",
            RiskTier::High,
            json!({"type": "object", "required": ["q"]}),
        );
        let u = UseTool::new(vec![Arc::new(p)]).unwrap();
        let r = u
            .call(&ctx(), json!({"target": "ext.a", "args": {"q": "a & b"}}))
            .await;
        assert!(r.ok, "{}", r.content);
        assert_eq!(seen.lock().unwrap()[0], json!({"q": "a & b"}));
        assert_eq!(r.detail.unwrap()["via"], "ext.a");
    }

    #[tokio::test]
    async fn unknown_target_lists_available_names() {
        let (p, _) = Probe::new("ext.a", RiskTier::High, json!({"type": "object"}));
        let u = UseTool::new(vec![Arc::new(p)]).unwrap();
        let r = u.call(&ctx(), json!({"target": "ext.nope"})).await;
        assert!(!r.ok);
        assert!(r.content.contains("ext.a"), "实际：{}", r.content);
    }

    #[tokio::test]
    async fn missing_inner_required_is_rejected_not_run_with_empty() {
        let (p, seen) = Probe::new(
            "ext.a",
            RiskTier::High,
            json!({"type": "object", "required": ["q"]}),
        );
        let u = UseTool::new(vec![Arc::new(p)]).unwrap();
        let r = u.call(&ctx(), json!({"target": "ext.a", "args": {}})).await;
        assert!(!r.ok);
        assert!(r.content.contains("q"), "实际：{}", r.content);
        assert!(seen.lock().unwrap().is_empty(), "缺参时不得真的调用目标");
    }

    #[test]
    fn risk_follows_target_and_unknown_is_critical() {
        let (a, _) = Probe::new("ext.a", RiskTier::High, json!({"type": "object"}));
        let (b, _) = Probe::new("ext.b", RiskTier::Low, json!({"type": "object"}));
        let u = UseTool::new(vec![Arc::new(a), Arc::new(b)]).unwrap();
        assert_eq!(u.risk_for(&json!({"target": "ext.a"})), RiskTier::High);
        assert_eq!(u.risk_for(&json!({"target": "ext.b"})), RiskTier::Low);
        assert_eq!(u.risk_for(&json!({"target": "ext.zzz"})), RiskTier::Critical);
        assert_eq!(u.risk_for(&json!({})), RiskTier::Critical);
        // 静态档取目录最高，展示时不至于把"能调到高危插件"报成 low。
        assert_eq!(u.risk(), RiskTier::High);
    }

    #[test]
    fn duplicate_target_names_are_rejected() {
        let (a, _) = Probe::new("ext.a", RiskTier::Low, json!({"type": "object"}));
        let (b, _) = Probe::new("ext.a", RiskTier::Low, json!({"type": "object"}));
        let err = UseTool::new(vec![Arc::new(a), Arc::new(b)])
            .err()
            .expect("重名必须被拒绝");
        assert!(err.contains("ext.a"), "实际：{err}");
    }

    #[test]
    fn description_lists_catalog_in_stable_order() {
        let (a, _) = Probe::new("ext.z", RiskTier::Low, json!({"type": "object"}));
        let (b, _) = Probe::new("ext.a", RiskTier::Low, json!({"type": "object"}));
        let u = UseTool::new(vec![Arc::new(a), Arc::new(b)]).unwrap();
        let d = u.description();
        let ia = d.find("ext.a").unwrap();
        let iz = d.find("ext.z").unwrap();
        assert!(ia < iz, "目录应按名字排序：\n{d}");
    }
}
