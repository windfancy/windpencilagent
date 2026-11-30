//! `bash`：执行一条 shell 命令。
//!
//! 三条硬约束：
//! 1. **必须有工作区根目录**——命令在当前目录跑意味着"整个磁盘可写"，没有根就没有边界；
//! 2. **超时必须真的杀进程**：用 `kill_on_drop` + `timeout`，不能只停止等待；
//! 3. **只读会话直接拒绝**：靠正则猜"这条命令会不会写"是不可靠的，宁可不可用也不猜。

use std::process::Stdio;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use serde_json::{json, Value};
use tokio::process::Command;
use wpa_api::{RiskTier, Tool, ToolCtx, ToolResult};

use crate::policy::Policy;
use crate::tools::{truncate, MAX_TOOL_OUTPUT};

const DEFAULT_TIMEOUT_MS: u64 = 120_000;
const MAX_TIMEOUT_MS: u64 = 600_000;

/// 明确灾难性的命令片段。命中即拒绝，不做"解析后判断"——
/// 完整的 shell 语义解析不可能做全，宁可误伤也不要漏放。
const FORBIDDEN: &[&str] = &[
    "rm -rf /",
    "rm -rf /*",
    "mkfs",
    "shutdown",
    "reboot",
    "dd if=",
    "> /dev/sda",
    "del /f /s /q c:\\",
    "format c:",
    "reg delete hklm",
    ":(){",
];

fn forbidden_reason(cmd: &str) -> Option<&'static str> {
    let lower = cmd.to_ascii_lowercase();
    FORBIDDEN.iter().find(|p| lower.contains(*p)).copied()
}

pub struct BashTool;

impl BashTool {
    fn timeout_ms(args: &Value) -> u64 {
        args.get("timeout_ms")
            .and_then(Value::as_u64)
            .unwrap_or(DEFAULT_TIMEOUT_MS)
            .clamp(1_000, MAX_TIMEOUT_MS)
    }
}

#[async_trait]
impl Tool for BashTool {
    fn name(&self) -> &str {
        "bash"
    }

    fn brief(&self) -> String {
        "在工作区内执行一条 shell 命令并返回输出（有超时上限）".into()
    }

    fn description(&self) -> String {
        "执行 shell 命令，工作目录固定为工作区根目录。返回退出码、stdout、stderr。\
         命令超时会被终止。需要交互输入的命令不可用。".into()
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "command": {"type": "string", "description": "要执行的命令"},
                "timeout_ms": {"type": "integer", "description": "超时毫秒数，默认 120000，上限 600000"}
            },
            "required": ["command"]
        })
    }

    fn risk(&self) -> RiskTier {
        RiskTier::High
    }

    /// 参数级判定：命令里出现灾难性片段时升到 Critical，
    /// 让审批环节能一眼看出"不是普通命令"。
    fn risk_for(&self, args: &Value) -> RiskTier {
        let cmd = args.get("command").and_then(Value::as_str).unwrap_or("");
        if forbidden_reason(cmd).is_some() {
            RiskTier::Critical
        } else {
            RiskTier::High
        }
    }

    async fn call(&self, ctx: &ToolCtx, args: Value) -> ToolResult {
        let start = Instant::now();
        let cmd = match args.get("command").and_then(Value::as_str) {
            Some(c) if !c.trim().is_empty() => c.to_string(),
            _ => return ToolResult::failure("缺少参数 `command`（非空字符串）"),
        };

        let policy = Policy::new(ctx);
        if policy.read_only() {
            return ToolResult::failure("只读会话禁止执行命令");
        }
        let cwd = match policy.root() {
            Some(r) => r.to_path_buf(),
            None => {
                return ToolResult::failure("未配置工作区根目录，拒绝执行命令（fail-closed）");
            }
        };
        if let Some(p) = forbidden_reason(&cmd) {
            return ToolResult::failure(format!("命令包含高危片段 `{p}`，已拒绝执行"));
        }

        let timeout = Duration::from_millis(Self::timeout_ms(&args));
        let mut command = if cfg!(windows) {
            let mut c = Command::new("cmd");
            c.arg("/C").arg(&cmd);
            c
        } else {
            let mut c = Command::new("sh");
            c.arg("-c").arg(&cmd);
            c
        };
        command
            .current_dir(&cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        let child = match command.spawn() {
            Ok(c) => c,
            Err(e) => return ToolResult::failure(format!("无法启动命令：{e}")),
        };

        let output = match tokio::time::timeout(timeout, child.wait_with_output()).await {
            Ok(Ok(o)) => o,
            Ok(Err(e)) => return ToolResult::failure(format!("命令执行失败：{e}")),
            Err(_) => {
                // child 已被 drop，kill_on_drop 会终止子进程。
                return ToolResult::failure(format!(
                    "命令超时（{} ms），已终止",
                    timeout.as_millis()
                ))
                .with_duration(start.elapsed().as_millis() as u64);
            }
        };

        let stdout = String::from_utf8_lossy(&output.stdout).to_string();
        let stderr = String::from_utf8_lossy(&output.stderr).to_string();
        let code = output.status.code();
        let ok = output.status.success();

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

        let mut r = if ok {
            ToolResult::success(body)
        } else {
            ToolResult::failure(body)
        };
        r.duration_ms = start.elapsed().as_millis() as u64;
        r = r.with_detail(json!({
            "exit_code": code,
            "stdout_bytes": output.stdout.len(),
            "stderr_bytes": output.stderr.len(),
            "command": cmd,
        }));
        r
    }
}
