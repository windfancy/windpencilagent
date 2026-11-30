//! 内置工具的行为断言：越界、只读、唯一匹配、超时。
//!
//! 这些用例刻意只依赖公开契约（`Tool::call`），不测内部函数——
//! 内置工具将来被换实现时，只要行为不变，测试就不该改。

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::json;
use wpa_api::{Tool, ToolCtx};
use wpa_core::tools::{truncate, MAX_TOOL_OUTPUT};
use wpa_core::{BashTool, EditTool, ReadTool, WriteTool};

static SEQ: AtomicU64 = AtomicU64::new(0);

fn workspace(tag: &str) -> PathBuf {
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    // target/ 而非 %TEMP%：沙箱里的系统临时目录可能不可写。
    let base = std::env::var("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target"));
    let dir = base.join("test-tmp").join(format!("wpa-core-{tag}-{n}"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::canonicalize(&dir).unwrap()
}

fn ctx(root: &std::path::Path) -> ToolCtx {
    ToolCtx::new("s").with_root(root.to_path_buf())
}

#[tokio::test]
async fn read_returns_numbered_lines_and_respects_range() {
    let root = workspace("read");
    std::fs::write(root.join("a.txt"), "l1\nl2\nl3\nl4\nl5\n").unwrap();

    let out = ReadTool
        .call(
            &ctx(&root),
            json!({"path": "a.txt", "offset": 2, "limit": 2}),
        )
        .await;
    assert!(out.ok, "{}", out.content);
    assert!(out.content.contains("共 5 行"), "{}", out.content);
    assert!(out.content.contains("2\tl2"), "{}", out.content);
    assert!(out.content.contains("3\tl3"), "{}", out.content);
    assert!(!out.content.contains("4\tl4"), "{}", out.content);
}

#[tokio::test]
async fn read_rejects_path_escaping_workspace() {
    let root = workspace("escape");
    let out = ReadTool
        .call(&ctx(&root), json!({"path": "../../../etc/passwd"}))
        .await;
    assert!(!out.ok);
    assert!(out.content.contains("越界"), "{}", out.content);
}

#[tokio::test]
async fn read_rejects_binary() {
    let root = workspace("bin");
    std::fs::write(root.join("b.bin"), [0x00, 0x01, 0x02, 0x00]).unwrap();
    let out = ReadTool.call(&ctx(&root), json!({"path": "b.bin"})).await;
    assert!(!out.ok);
    assert!(out.content.contains("二进制"), "{}", out.content);
}

#[tokio::test]
async fn tools_without_root_fail_closed() {
    let c = ToolCtx::new("s");
    let out = ReadTool.call(&c, json!({"path": "a.txt"})).await;
    assert!(!out.ok);
    assert!(out.content.contains("未配置工作区根目录"), "{}", out.content);
}

#[tokio::test]
async fn write_creates_parent_dirs() {
    let root = workspace("write");
    let out = WriteTool
        .call(&ctx(&root), json!({"path": "a/b/c.txt", "content": "hi"}))
        .await;
    assert!(out.ok, "{}", out.content);
    let got = std::fs::read_to_string(root.join("a/b/c.txt")).unwrap();
    assert_eq!(got, "hi");
}

#[tokio::test]
async fn read_only_session_cannot_write() {
    let root = workspace("ro");
    let mut c = ctx(&root);
    c.read_only = true;
    let out = WriteTool
        .call(&c, json!({"path": "x.txt", "content": "no"}))
        .await;
    assert!(!out.ok);
    assert!(out.content.contains("只读"), "{}", out.content);
    assert!(!root.join("x.txt").exists(), "被拒的写入不得落盘");
}

#[tokio::test]
async fn edit_requires_unique_match_unless_replace_all() {
    let root = workspace("edit");
    std::fs::write(root.join("e.txt"), "fn a() {}\nfn a() {}\n").unwrap();

    let out = EditTool
        .call(&ctx(&root), json!({"path": "e.txt", "old": "fn a() {}", "new": "fn b() {}"}))
        .await;
    assert!(!out.ok);
    assert!(out.content.contains("2 处"), "{}", out.content);

    let out = EditTool
        .call(
            &ctx(&root),
            json!({"path": "e.txt", "old": "fn a() {}", "new": "fn b() {}", "replace_all": true}),
        )
        .await;
    assert!(out.ok, "{}", out.content);
    assert_eq!(
        std::fs::read_to_string(root.join("e.txt")).unwrap(),
        "fn b() {}\nfn b() {}\n"
    );
}

#[tokio::test]
async fn edit_reports_missing_needle_instead_of_silently_succeeding() {
    let root = workspace("edit-miss");
    std::fs::write(root.join("e.txt"), "hello\n").unwrap();
    let out = EditTool
        .call(&ctx(&root), json!({"path": "e.txt", "old": "nope", "new": "x"}))
        .await;
    assert!(!out.ok);
    assert!(out.content.contains("未找到"), "{}", out.content);
}

#[tokio::test]
async fn bash_runs_in_workspace_and_reports_exit_code() {
    let root = workspace("bash");
    let out = BashTool.call(&ctx(&root), json!({"command": "echo hi"})).await;
    assert!(out.ok, "{}", out.content);
    assert!(out.content.contains("exit=0"), "{}", out.content);
    assert!(out.content.contains("hi"), "{}", out.content);
}

#[tokio::test]
async fn bash_reports_nonzero_exit_as_failure() {
    let root = workspace("bash-fail");
    let out = BashTool
        .call(&ctx(&root), json!({"command": "exit 3"}))
        .await;
    assert!(!out.ok, "非零退出必须算失败：{}", out.content);
    assert!(out.content.contains("exit=3"), "{}", out.content);
}

#[tokio::test]
async fn bash_timeout_actually_terminates() {
    let root = workspace("bash-timeout");
    let cmd = if cfg!(windows) {
        "ping -n 20 127.0.0.1 >nul"
    } else {
        "sleep 5"
    };
    let started = std::time::Instant::now();
    let out = BashTool
        .call(&ctx(&root), json!({"command": cmd, "timeout_ms": 1000}))
        .await;
    assert!(!out.ok);
    assert!(out.content.contains("超时"), "{}", out.content);
    assert!(
        started.elapsed() < std::time::Duration::from_secs(4),
        "必须真的杀掉进程，而不是等它自己结束：{:?}",
        started.elapsed()
    );
}

#[tokio::test]
async fn bash_rejects_catastrophic_command() {
    let root = workspace("bash-forbidden");
    let out = BashTool
        .call(&ctx(&root), json!({"command": "rm -rf /"}))
        .await;
    assert!(!out.ok);
    assert!(out.content.contains("高危片段"), "{}", out.content);
}

#[tokio::test]
async fn bash_read_only_is_refused_outright() {
    let root = workspace("bash-ro");
    let mut c = ctx(&root);
    c.read_only = true;
    let out = BashTool.call(&c, json!({"command": "echo hi"})).await;
    assert!(!out.ok);
    assert!(out.content.contains("只读"), "{}", out.content);
}

#[test]
fn truncate_is_explicit_about_what_was_cut() {
    let long = "x".repeat(MAX_TOOL_OUTPUT + 10);
    let out = truncate(&long, MAX_TOOL_OUTPUT);
    assert!(out.contains("已截断"));
    assert!(out.contains(&format!("{} 字符", MAX_TOOL_OUTPUT + 10)));
}
