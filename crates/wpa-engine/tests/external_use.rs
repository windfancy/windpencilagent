//! 外部工具（`[[external]]` exe）走 `use` 的端到端行为。
//!
//! 这组用例只跑 Windows：被测对象是"本机程序 + argv 模板"，Linux 上等价的
//! 程序与输出文案都不同，硬造一个跨平台夹具只会让断言变成"两个平台各说各话"。
//!
//! 盯的是三件在单测里看不到的事：
//!
//! 1. **参数是独立 argv，不是一条命令串**——用 PowerShell 的 `$args[0]` 做探针：
//!    若实现改成拼 shell，`&` 会变成 PowerShell 的语句分隔符，值根本到不了 `$args`；
//! 2. **cwd 是领域目录**——插件把配置放在自己旁边，用进程 cwd 会找不到；
//! 3. **`use` 转调后仍保留目标名**——审计里只有 `use` 一条等于把"谁干的"抹掉了。

#![cfg(windows)]

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::json;
use wpa_api::{Tool, ToolCtx};
use wpa_engine::domain::ExternalDecl;
use wpa_engine::ExternalTool;

fn system32() -> PathBuf {
    let root = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
    PathBuf::from(root).join("System32")
}

/// 测试工作目录统一放 `target/tmp`：系统 TEMP 在沙箱里可能不可写。
///
/// 必须 `canonicalize`：`CARGO_MANIFEST_DIR/../../target` 带 `..`，
/// 而程序回显的实际路径是消解过的，直接比字符串会假失败。
fn workdir(name: &str) -> PathBuf {
    let base = std::env::var("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target"));
    let dir = base.join("tmp").join("ext-use").join(name);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::canonicalize(&dir).unwrap()
}

fn decl(exe: &Path, argv: &[&str], params: &[(&str, &str)]) -> ExternalDecl {
    ExternalDecl {
        kind: "exe".into(),
        path: exe.to_string_lossy().to_string(),
        name: String::new(),
        usage: "测试用外部程序".into(),
        namespace: "ext".into(),
        risk: "low".into(),
        args: argv.iter().map(|s| s.to_string()).collect(),
        params: params
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect::<BTreeMap<_, _>>(),
        stdin: String::new(),
    }
}

fn ctx(read_only: bool) -> ToolCtx {
    ToolCtx::new("s")
        .with_root(workdir("ws"))
        .read_only(read_only)
}

#[tokio::test]
async fn cwd_is_the_domain_dir_not_the_caller_cwd() {
    let dir = workdir("cwd");
    let d = decl(&system32().join("cmd.exe"), &["/C", "cd"], &[]);
    let (t, warns) = ExternalTool::build(&d, &dir).unwrap();
    assert!(warns.is_empty(), "{warns:?}");

    let r = t.call(&ctx(false), json!({})).await;
    assert!(r.ok, "{}", r.content);
    let got = r.content.to_lowercase();
    // canonicalize 会带 `\\?\` 前缀，而程序回显的是普通路径。
    let want = dir.to_string_lossy().to_lowercase().replace(r"\\?\", "");
    assert!(got.contains(&want), "当前目录应为 {}，实际输出：{}", dir.display(), r.content);
}

#[tokio::test]
async fn template_argument_reaches_the_program() {
    let dir = workdir("echo");
    let d = decl(&system32().join("cmd.exe"), &["/C", "echo", "{{msg}}"], &[("msg", "要回显的值")]);
    let (t, _) = ExternalTool::build(&d, &dir).unwrap();

    let r = t.call(&ctx(false), json!({"msg": "hello from plugin"})).await;
    assert!(r.ok, "{}", r.content);
    assert!(r.content.contains("hello from plugin"), "实际：{}", r.content);
}

/// 核心用例：`&` 是 shell 元字符。
///
/// 探针必须是一个**普通程序**，不能是 `cmd`/`powershell`（它们本身就是 shell，
/// 无论收几个 argv 都会重新解析命令行，测不出实现是否拼过 shell）。
/// `tar.exe` 会把参数原样写进错误消息，正好可以比对：拼接实现会把
/// `tar -tf a & b.zip` 拆成两条命令，输出里不会出现完整的 `a & b.zip`。
#[tokio::test]
async fn meta_characters_are_not_interpreted_by_a_shell() {
    let tar = system32().join("tar.exe");
    if !tar.is_file() {
        eprintln!("跳过：本机没有 tar.exe");
        return;
    }
    let dir = workdir("argv");
    let d = decl(&tar, &["-tf", "{{v}}"], &[("v", "要打开的包名")]);
    let (t, _) = ExternalTool::build(&d, &dir).unwrap();

    let payload = "a & b.zip";
    let r = t.call(&ctx(false), json!({"v": payload})).await;
    assert!(
        r.content.contains(payload),
        "参数被解析掉了一部分（很可能拼接了 shell）：{}",
        r.content
    );
    // 走 shell 时 `b.zip` 会被当成第二条命令，Windows 会报"不是内部或外部命令"。
    assert!(
        !r.content.contains("不是内部或外部命令") && !r.content.contains("not recognized"),
        "`&` 被当成语句分隔符执行了：{}",
        r.content
    );
}

#[tokio::test]
async fn missing_param_is_rejected_before_starting_the_process() {
    let dir = workdir("missing");
    let d = decl(&system32().join("cmd.exe"), &["/C", "echo", "{{msg}}"], &[("msg", "必填")]);
    let (t, _) = ExternalTool::build(&d, &dir).unwrap();

    let r = t.call(&ctx(false), json!({})).await;
    assert!(!r.ok);
    assert!(r.content.contains("msg"), "实际：{}", r.content);
    // 没传参时不该启动进程：detail 里不会有 exit_code。
    assert!(r.detail.is_none(), "缺参时不应产生执行明细");
}

#[tokio::test]
async fn read_only_session_refuses_to_run_external_programs() {
    let dir = workdir("ro");
    let d = decl(&system32().join("cmd.exe"), &["/C", "echo", "hi"], &[]);
    let (t, _) = ExternalTool::build(&d, &dir).unwrap();

    let r = t.call(&ctx(true), json!({})).await;
    assert!(!r.ok);
    assert!(r.content.contains("只读"), "实际：{}", r.content);
}

/// 整条链路：`use` → 外部工具 → 进程，且 `detail.via` 指向真实目标名。
#[tokio::test]
async fn use_forwards_to_external_tool_and_keeps_provenance() {
    let dir = workdir("via");
    let d = decl(&system32().join("cmd.exe"), &["/C", "echo", "{{msg}}"], &[("msg", "回显")]);
    let (t, _) = ExternalTool::build(&d, &dir).unwrap();
    let target = t.name().to_string();
    let u = wpa_core::UseTool::new(vec![Arc::new(t) as Arc<dyn Tool>]).unwrap();

    let r = u
        .call(&ctx(false), json!({"target": target, "args": {"msg": "through use"}}))
        .await;
    assert!(r.ok, "{}", r.content);
    assert!(r.content.contains("through use"), "实际：{}", r.content);
    assert_eq!(r.detail.unwrap()["via"], target);
}

/// 声明一条程序不存在的记录：装载期就该拒绝，而不是让模型调一次拿"找不到程序"。
#[tokio::test]
async fn missing_executable_is_rejected_at_build_time() {
    let dir = workdir("gone");
    let d = decl(Path::new(r"C:\no\such\plugin.exe"), &[], &[]);
    let err = ExternalTool::build(&d, &dir).err().expect("必须报错");
    assert!(err.contains("找不到程序"), "实际：{err}");
}

// ---------------------------------------------------------------------------
// 工具面：外部工具只能经 `use` 出现
// ---------------------------------------------------------------------------

/// 只回答脚本里排好的两种回合：先调 `use`，再收尾。
struct Script {
    steps: std::sync::Mutex<std::collections::VecDeque<base_llm::Completion>>,
    seen: std::sync::Mutex<Vec<Vec<String>>>,
}

impl Script {
    fn new(steps: Vec<base_llm::Completion>) -> Arc<Self> {
        Arc::new(Self {
            steps: std::sync::Mutex::new(steps.into()),
            seen: std::sync::Mutex::new(Vec::new()),
        })
    }
}

#[async_trait::async_trait]
impl base_llm::LlmProvider for Script {
    fn provider_name(&self) -> &str {
        "script"
    }
    fn model(&self) -> &str {
        "script"
    }
    async fn complete(
        &self,
        _messages: &[base_llm::ChatMessage],
        tools: &[base_llm::ToolSchema],
    ) -> Result<base_llm::Completion, base_llm::LlmError> {
        self.seen
            .lock()
            .unwrap()
            .push(tools.iter().map(|t| t.name.clone()).collect());
        self.steps
            .lock()
            .unwrap()
            .pop_front()
            .ok_or_else(|| base_llm::LlmError::Config("脚本用尽".into()))
    }
}

fn completion(text: Option<&str>, calls: Vec<(&str, serde_json::Value)>) -> base_llm::Completion {
    base_llm::Completion {
        content: text.map(str::to_string),
        tool_calls: calls
            .into_iter()
            .enumerate()
            .map(|(i, (name, args))| base_llm::ToolCall {
                id: format!("call-{i}"),
                name: name.to_string(),
                arguments: args.to_string(),
            })
            .collect(),
        usage: Default::default(),
        reasoning: None,
    }
}

/// 设计约束的验收：插件**不在**直接工具面里，只能经 `use` 调到；
/// 而且经 `use` 调到的那一次，真的把进程跑起来了。
#[tokio::test]
async fn external_tools_are_reachable_only_through_use() {
    let dir = workdir("surface");
    let d = decl(
        &system32().join("cmd.exe"),
        &["/C", "echo", "{{msg}}"],
        &[("msg", "回显")],
    );
    let target = ExternalTool::build(&d, &dir).unwrap().0.name().to_string();
    assert_eq!(target, "ext.cmd");

    let script = Script::new(vec![
        completion(
            None,
            vec![(
                "use",
                json!({"target": target, "args": {"msg": "via agent"}}),
            )],
        ),
        completion(Some("完成"), vec![]),
    ]);

    let mut agent = wpa_core::Agent::new(script.clone())
        .with_root(dir.clone())
        .with_builtin_tools()
        .expect("内置工具注册失败");
    let rep = wpa_engine::install_external_use(&mut agent, &dir, std::slice::from_ref(&d));
    assert_eq!(rep.targets, vec![target.clone()]);
    assert!(rep.warnings.is_empty(), "{:?}", rep.warnings);

    // 1) 工具面：有 `use`，没有裸的 `ext.cmd`
    let names = agent.tools().names();
    assert!(names.contains(&"use".to_string()), "工具面缺 use：{names:?}");
    assert!(
        !names.contains(&target),
        "外部工具不得直接出现在工具面里：{names:?}"
    );
    // 2) `use` 的说明里必须带目录，否则模型不知道能调什么
    let u = agent.tools().get("use").expect("use 已注册");
    assert!(u.description().contains(&target), "目录里没有 {target}");

    // 3) 真的跑到了进程
    agent.turn("跑一下插件").await.expect("回合失败");
    let tool_msg = agent
        .history()
        .iter()
        .find(|m| m.role == base_llm::ChatRole::Tool)
        .expect("应有工具结果回合");
    assert!(
        tool_msg.content.contains("via agent"),
        "外部程序没有真的执行：{}",
        tool_msg.content
    );
    // 模型看到的工具面里确实没有 ext.cmd（复核脚本记录，防止上面断的是"注册表"而请求里另有一份）
    let seen = script.seen.lock().unwrap();
    assert!(!seen[0].contains(&target), "请求里的工具面含裸插件：{:?}", seen[0]);
}
