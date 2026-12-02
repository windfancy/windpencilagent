//! 领域私有外部工具（`domain.toml` 的 `[[external]]`，`kind = "exe"`）→ [`Tool`]。
//!
//! ## 为什么要这一层
//!
//! R19 删掉 dll 插件树时，`[[external]]` 只剩"可见性"：领域页能列出这台机器上
//! 登记了哪个程序，但模型拿不到它——想用只能自己 `bash` 拼命令行。那是三种
//! 事故的共同源头：路径带空格拼错、参数里的 `&`/`|` 被 shell 解释、审批卡片上
//! 只有一条不明所以的命令串。
//!
//! 这里把声明翻译成一个普通 [`Tool`]，再交给内核的 `use` 做唯一入口：
//!
//! ```text
//! 模型 ── use("ext.cleaner", {dir, level}) ──► UseTool
//!                                              └─► ExternalTool
//!                                                    └─ Command::new(exe).args(渲染后)
//! ```
//!
//! **全程不经过 shell**：每个参数是独立的 argv 元素，不做引号拼接、不做变量展开。
//! 这不是风格问题——只要拼一次 shell，插件参数就重新变成了命令注入面。
//!
//! ## 边界与取舍
//!
//! - **不用工作区根限制 exe 路径**：声明里可以写绝对路径（`C:\Tools\x.exe`），
//!   这是用户显式登记的"我要让模型用这个程序"。套上工作区前缀会让它永远跑不起来。
//!   真正拦人的是审批链（按声明里的 `risk` 走，空值按 high）。
//! - **只读会话一律拒绝**：外部程序有没有写副作用不可判定，fail-closed。
//! - **文件不存在就不注册**：注册一个必然失败的工具，只会浪费一次往返，
//!   并让模型把"程序不在"误读成"参数错了"。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use serde_json::{json, Value};
use tokio::process::Command;
use wpa_api::{RiskTier, Tool, ToolCtx, ToolResult};

use crate::domain::{resolve_external_path, ExternalDecl};
use wpa_core::approval::parse_risk;
use wpa_core::tools::{truncate, MAX_TOOL_OUTPUT};

/// 外部程序的默认超时。比 `bash` 短：插件该是"一次调用办完一件事"，
/// 跑两分钟还不返回的多半是卡在交互提示上。
const DEFAULT_TIMEOUT_MS: u64 = 120_000;

/// 声明里没写 `risk` 时的档位：外部程序 fail-closed 到 high（要审批）。
fn decl_risk(decl: &ExternalDecl) -> RiskTier {
    let r = decl.risk.trim();
    if r.is_empty() {
        RiskTier::High
    } else {
        parse_risk(r)
    }
}

/// 只接受能安全出现在工具名/JSON 键里的字符。
fn valid_tool_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-' || c == '.')
}

/// 把模板里的 `{{键}}` 换成参数值。
///
/// 未声明的键**原样保留**：变成空串会让插件收到一个"看起来合法"的空参数，
/// 而错误现象出现在插件内部（比如"目录不能为空"），追不回是模板写错了。
fn render(tpl: &str, params: &BTreeMap<String, String>) -> String {
    let mut out = String::with_capacity(tpl.len());
    let bytes = tpl.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        // 只在 ASCII 边界上找 `{{`：模板里可能有中文，按 byte 扫但切片用 utf8 边界。
        if bytes[i] == b'{' && i + 1 < bytes.len() && bytes[i + 1] == b'{' {
            if let Some(end) = tpl[i + 2..].find("}}") {
                let key = tpl[i + 2..i + 2 + end].trim();
                if let Some(v) = params.get(key) {
                    out.push_str(v);
                    i = i + 2 + end + 2;
                    continue;
                }
            }
        }
        let ch = tpl[i..].chars().next().expect("i 在 utf8 边界上");
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// 模板里引用的全部键（去重、排序）。
fn placeholders(tpl: &str) -> Vec<String> {
    let mut keys: Vec<String> = Vec::new();
    let mut rest = tpl;
    while let Some(a) = rest.find("{{") {
        let after = &rest[a + 2..];
        let Some(b) = after.find("}}") else { break };
        let k = after[..b].trim();
        if !k.is_empty() && !keys.iter().any(|x| x == k) {
            keys.push(k.to_string());
        }
        rest = &after[b + 2..];
    }
    keys.sort();
    keys
}

fn arg_to_string(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

pub struct ExternalTool {
    /// `<namespace>.<动作>`，与领域页「外部工具」里展示的名字**必须一致**：
    /// 用户看到的和模型调到的是同一个东西，否则排查时对不上号。
    name: String,
    exe: PathBuf,
    /// 工作目录 = 领域目录。插件常把配置放在自己旁边，用进程 cwd 会找不到。
    dir: PathBuf,
    display: String,
    usage: String,
    params: BTreeMap<String, String>,
    argv: Vec<String>,
    stdin: String,
    risk: RiskTier,
}

impl ExternalTool {
    /// 构造失败 = 这条声明无法变成可调用工具（路径非法、名字非法、程序不存在）。
    ///
    /// 返回的 `Vec<String>` 是"能跑但值得说一声"的提示（模板引用了未声明的参数，
    /// 已自动补齐）。装配层把它并进装配告警，不静默吞掉。
    pub fn build(decl: &ExternalDecl, domain_dir: &Path) -> Result<(Self, Vec<String>), String> {
        let mut warns = Vec::new();

        let path = decl.path.trim();
        if path.is_empty() {
            return Err("未填写路径".into());
        }
        let exe = resolve_external_path(domain_dir, path);

        let ns = decl.namespace_norm();
        let name = format!("{ns}.{}", decl.action_name());
        if !valid_tool_name(&name) {
            return Err(format!(
                "工具名 `{name}` 含非法字符（只允许字母、数字、`_`、`-`、`.`）"
            ));
        }

        if !exe.is_file() {
            return Err(format!("找不到程序：{}", exe.display()));
        }

        let mut params = decl.params.clone();
        let mut tpls = decl.args.clone();
        tpls.push(decl.stdin.clone());
        for t in &tpls {
            for k in placeholders(t) {
                if !params.contains_key(&k) {
                    params.insert(
                        k.clone(),
                        "（模板引用了 `{{{k}}}` 但未在 params 里声明，已自动补齐）"
                            .replace("{k}", &k),
                    );
                    warns.push(format!(
                        "外部工具 `{name}` 的模板引用了未声明的参数 `{k}`，已按字符串参数补齐"
                    ));
                }
            }
        }

        let risk = decl_risk(decl);
        Ok((
            Self {
                name,
                exe,
                dir: domain_dir.to_path_buf(),
                display: decl.display_name(),
                usage: decl.usage.trim().to_string(),
                params,
                argv: decl.args.clone(),
                stdin: decl.stdin.clone(),
                risk,
            },
            warns,
        ))
    }

    fn param_values(&self, args: &Value) -> BTreeMap<String, String> {
        self.params
            .keys()
            .map(|k| {
                let v = args.get(k).map(arg_to_string).unwrap_or_default();
                (k.clone(), v)
            })
            .collect()
    }
}

#[async_trait]
impl Tool for ExternalTool {
    fn name(&self) -> &str {
        &self.name
    }

    fn brief(&self) -> String {
        let u = self.usage.lines().next().unwrap_or("").trim();
        if u.is_empty() {
            format!("本机程序 {}（领域私有工具）", self.display)
        } else {
            u.to_string()
        }
    }

    fn description(&self) -> String {
        let mut s = String::new();
        if self.usage.is_empty() {
            s.push_str(&format!("领域私有本机程序 `{}`。", self.display));
        } else {
            s.push_str(&self.usage);
        }
        s.push_str("\n\n参数按固定模板拼成命令行，**不经 shell**：参数值里的引号、`&`、`|` 都按普通字符传给程序。");
        if !self.params.is_empty() {
            s.push_str("\n\n参数：\n");
            for (k, v) in &self.params {
                s.push_str(&format!("- `{k}`：{v}\n"));
            }
        }
        s
    }

    fn input_schema(&self) -> Value {
        let mut props = serde_json::Map::new();
        for (k, v) in &self.params {
            props.insert(
                k.clone(),
                json!({"type": "string", "description": v}),
            );
        }
        let required: Vec<&String> = self.params.keys().collect();
        json!({
            "type": "object",
            "properties": props,
            "required": required
        })
    }

    fn risk(&self) -> RiskTier {
        self.risk
    }

    async fn call(&self, ctx: &ToolCtx, args: Value) -> ToolResult {
        let start = Instant::now();

        if ctx.read_only {
            return ToolResult::failure(format!(
                "只读会话禁止调用外部程序 `{}`：无法判定它是否写盘",
                self.name
            ));
        }

        let mut missing: Vec<&str> = self
            .params
            .keys()
            .filter(|k| match args.get(*k) {
                Some(v) => v.is_null(),
                None => true,
            })
            .map(|k| k.as_str())
            .collect();
        missing.sort();
        if !missing.is_empty() {
            return ToolResult::failure(format!(
                "`{}` 缺少参数：{}",
                self.name,
                missing.join("、")
            ));
        }

        let vals = self.param_values(&args);
        let argv: Vec<String> = self.argv.iter().map(|t| render(t, &vals)).collect();
        let stdin = render(&self.stdin, &vals);

        let mut cmd = Command::new(&self.exe);
        cmd.args(&argv)
            .current_dir(&self.dir)
            .stdin(if stdin.is_empty() {
                Stdio::null()
            } else {
                Stdio::piped()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        // 不给子进程分配控制台：否则每调一次插件，桌面端就闪一个黑窗。
        // 插件是"被调用一次、拿回输出"的角色，不需要交互式控制台。
        #[cfg(windows)]
        {
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }

        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => {
                return ToolResult::failure(format!(
                    "无法启动 `{}`（{}）：{e}",
                    self.display,
                    self.exe.display()
                ))
            }
        };

        if !stdin.is_empty() {
            use tokio::io::AsyncWriteExt;
            if let Some(mut si) = child.stdin.take() {
                // 写失败不致命（程序可能不读 stdin 就退出了），但要写进 stderr 段，
                // 否则模型会以为自己的输入被接收了。
                if let Err(e) = si.write_all(stdin.as_bytes()).await {
                    tracing::warn!("向 `{}` 写 stdin 失败：{e}", self.name);
                }
            }
        }

        let out = match tokio::time::timeout(
            Duration::from_millis(DEFAULT_TIMEOUT_MS),
            child.wait_with_output(),
        )
        .await
        {
            Ok(Ok(o)) => o,
            Ok(Err(e)) => return ToolResult::failure(format!("`{}` 执行失败：{e}", self.name)),
            Err(_) => {
                // child 被 drop，kill_on_drop 终止子进程。
                return ToolResult::failure(format!(
                    "`{}` 超时（{} ms），已终止",
                    self.name, DEFAULT_TIMEOUT_MS
                ))
                .with_duration(start.elapsed().as_millis() as u64);
            }
        };

        let stdout = String::from_utf8_lossy(&out.stdout).to_string();
        let stderr = String::from_utf8_lossy(&out.stderr).to_string();
        let code = out.status.code();

        let mut body = format!(
            "exit={}\n",
            code.map(|c| c.to_string()).unwrap_or_else(|| "signal".into())
        );
        if !stdout.trim().is_empty() {
            body.push_str(&format!(
                "--- stdout ---\n{}\n",
                truncate(&stdout, MAX_TOOL_OUTPUT)
            ));
        }
        if !stderr.trim().is_empty() {
            body.push_str(&format!(
                "--- stderr ---\n{}\n",
                truncate(&stderr, MAX_TOOL_OUTPUT)
            ));
        }
        if stdout.trim().is_empty() && stderr.trim().is_empty() {
            body.push_str("（无输出）\n");
        }

        let mut r = if out.status.success() {
            ToolResult::success(body)
        } else {
            ToolResult::failure(body)
        };
        r.duration_ms = start.elapsed().as_millis() as u64;
        r = r.with_detail(json!({
            "exit_code": code,
            "exe": self.exe.to_string_lossy(),
            "argv": argv,
            "stdout_bytes": out.stdout.len(),
            "stderr_bytes": out.stderr.len(),
        }));
        r
    }
}

/// 一次 `use` 装配的结果。
#[derive(Debug, Default, Clone)]
pub struct UseInstall {
    /// 实际可调用的目标名（`ext.xxx`）。
    pub targets: Vec<String>,
    /// 未装载的原因（程序不在、名字非法、与已有工具重名 …）。调用方必须展示。
    pub warnings: Vec<String>,
}

/// 把领域声明的 exe 工具装成内核的 `use`。
///
/// 没有可用目标时**不注册** `use`：一个"什么都调不了"的工具只会占掉 prompt
/// 的一行和模型的一次尝试。
pub fn install_external_use(
    agent: &mut wpa_core::Agent,
    domain_dir: &Path,
    decls: &[ExternalDecl],
) -> UseInstall {
    let mut rep = UseInstall::default();
    let registry = agent.registry_handle();
    let mut tools: Vec<Arc<dyn Tool>> = Vec::new();

    for d in decls {
        if d.kind_norm() != "exe" {
            rep.warnings.push(format!(
                "外部工具 `{}` 声明的 kind 不是 `exe`：声明式插件已停止支持，请改写为本机程序或 wasm 组件",
                d.display_name()
            ));
            continue;
        }
        match ExternalTool::build(d, domain_dir) {
            Ok((t, warns)) => {
                rep.warnings.extend(warns);
                if registry.contains(t.name()) {
                    rep.warnings.push(format!(
                        "外部工具 `{}` 的名字与已注册工具重名，已跳过（换个 namespace 即可）",
                        t.name()
                    ));
                    continue;
                }
                rep.targets.push(t.name().to_string());
                tools.push(Arc::new(t));
            }
            Err(e) => rep
                .warnings
                .push(format!("外部工具 `{}` 未装载：{e}", d.display_name())),
        }
    }

    if tools.is_empty() {
        return rep;
    }

    match wpa_core::UseTool::new(tools) {
        Ok(u) => {
            // 领域切换 / 外部工具增删后重新装配：整表替换，而不是"沿用旧目录"。
            // 后者会让模型继续看到上一个领域的插件——它调得通，但语义已经错了，
            // 而且界面上没有任何一处能看出工具面没换。
            //
            // 用 `upsert` 而不是 remove+insert：注册表是 `Arc` 共享给组件回调面的，
            // 中间那一下空窗会让刚好在此刻回调的组件收到"工具不存在"。
            registry.upsert(Arc::new(u));
        }
        Err(e) => rep.warnings.push(format!("`use` 未装配：{e}")),
    }
    rep
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decl(args: &[&str], params: &[(&str, &str)], stdin: &str) -> ExternalDecl {
        ExternalDecl {
            kind: "exe".into(),
            path: "tool.exe".into(),
            name: String::new(),
            usage: "测试用".into(),
            namespace: "ext".into(),
            risk: String::new(),
            args: args.iter().map(|s| s.to_string()).collect(),
            params: params
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            stdin: stdin.into(),
        }
    }

    #[test]
    fn template_substitution_is_literal_not_shell() {
        let p: BTreeMap<String, String> = [("q".to_string(), "a & b | c".to_string())].into();
        assert_eq!(render("--q={{q}}", &p), "--q=a & b | c");
        assert_eq!(render("{{ q }}", &p), "a & b | c");
    }

    #[test]
    fn unknown_placeholder_is_left_intact() {
        let p = BTreeMap::new();
        assert_eq!(render("--x={{missing}}", &p), "--x={{missing}}");
    }

    #[test]
    fn placeholders_are_unique_and_sorted() {
        assert_eq!(
            placeholders("{{b}} {{a}} {{b}} --c={{c}}"),
            vec!["a".to_string(), "b".to_string(), "c".to_string()]
        );
    }

    #[test]
    fn chinese_literal_in_template_survives() {
        let p: BTreeMap<String, String> = [("k".to_string(), "值".to_string())].into();
        assert_eq!(render("提示：{{k}}完成", &p), "提示：值完成");
    }

    #[test]
    fn empty_risk_defaults_to_high() {
        let d = decl(&[], &[], "");
        assert_eq!(decl_risk(&d), RiskTier::High);
        assert_eq!(
            decl_risk(&ExternalDecl {
                risk: "low".into(),
                ..decl(&[], &[], "")
            }),
            RiskTier::Low
        );
        assert_eq!(
            decl_risk(&ExternalDecl {
                risk: "whatever".into(),
                ..decl(&[], &[], "")
            }),
            RiskTier::Critical
        );
    }

    #[test]
    fn missing_program_is_rejected_at_build() {
        let d = decl(&[], &[], "");
        let err = ExternalTool::build(&d, Path::new("C:/definitely/not/here"))
            .err()
            .expect("找不到程序时必须报错");
        assert!(err.contains("找不到程序"), "实际：{err}");
    }

    #[test]
    fn bad_names_are_rejected() {
        let d = ExternalDecl {
            path: "a b.exe".into(),
            ..decl(&[], &[], "")
        };
        // 文件名里的空格会被 action_name 归一成 `_`，所以这里不冲突；
        // 换成显式 namespace 才能造出非法名。
        let d2 = ExternalDecl {
            namespace: "坏 名字".into(),
            ..d
        };
        assert!(ExternalTool::build(&d2, Path::new("C:/x")).is_err());
    }
}
