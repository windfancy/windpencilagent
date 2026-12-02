//! 能力**回流**：组件通过 `tools.invoke` 回调内核工具，真的调到了。
//!
//! 这条通道此前只有"注入什么假实现就回流什么"的验收（`e2e_full` 的 MockServices）。
//! 本轮接上真实提供者后，要证明的是：宿主的闸门（能力/钩子/自身工具/深度）
//! 之后，**内核工具表里的那个工具真的被执行了**，而且拿到的是内核的上下文。

use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use serde_json::{json, Value};
use wasm_host::{
    ComponentHost, ComponentRequest, ComponentServices, Composite, FsPolicy, HostConfig,
    NullAudit, ToolSpec,
};
use wpa_api::{RiskTier, Tool, ToolCtx, ToolResult};
use wpa_core::ToolRegistry;
use wpa_engine::{InvokePolicy, RegistryServices};

/// full 夹具的 abi 必须等于宿主当前版本（写死会在升 minor 时静默失效）。
fn manifest() -> String {
    format!(
        r#"{{"id":"full.probe","name":"全能力探针","version":"0.1.0",
    "abi":"{}","sandbox":"full","description":"验收 full world","capabilities":[],
    "depends-on":[],"phases":[],"hook-priority":20}}"#,
        wpa_engine::ABI_VERSION
    )
}

/// 组件会回调 `echo.echo`，这个替身把它真的执行一遍并回报上下文。
struct Echo;

#[async_trait]
impl Tool for Echo {
    fn name(&self) -> &str {
        "echo.echo"
    }
    fn brief(&self) -> String {
        "回声".into()
    }
    fn input_schema(&self) -> Value {
        json!({"type":"object","properties":{"text":{"type":"string"}}})
    }
    fn risk(&self) -> RiskTier {
        RiskTier::Low
    }
    async fn call(&self, ctx: &ToolCtx, args: Value) -> ToolResult {
        let text = args
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or_default();
        // 回合号与工作区根都必须来自内核：组件伪造不了，也不会为空。
        ToolResult::success(format!(
            "{text}@t{}@{}",
            ctx.turn,
            ctx.workspace_root
                .as_ref()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| "-".into())
        ))
    }
}

fn tmp(tag: &str) -> PathBuf {
    let base = std::env::var("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target"));
    let dir = base.join("test-tmp").join(tag);
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir.canonicalize().unwrap()
}

/// 在 wasm 末尾追加 `wpa.manifest` custom section（与 e2e_full 同法）。
fn inject_manifest(mut wasm: Vec<u8>, json: &str) -> Vec<u8> {
    const NAME: &str = "wpa.manifest";
    let mut payload = Vec::new();
    payload.push(NAME.len() as u8);
    payload.extend_from_slice(NAME.as_bytes());
    payload.extend_from_slice(json.as_bytes());

    wasm.push(0x00);
    let mut len = payload.len();
    loop {
        let byte = (len & 0x7f) as u8;
        len >>= 7;
        if len == 0 {
            wasm.push(byte);
            break;
        }
        wasm.push(byte | 0x80);
    }
    wasm.extend_from_slice(&payload);
    wasm
}

/// 装配：真实的工具表提供者 + 空白名单（HTTP/进程一律拒绝）。
fn setup(tag: &str, allow: &[&str]) -> (ComponentHost, String, PathBuf) {
    let registry = Arc::new(ToolRegistry::new());
    registry.insert(Arc::new(Echo)).unwrap();

    let services: Arc<dyn ComponentServices> = Arc::new(Composite::new(vec![Arc::new(
        RegistryServices::new(
            registry,
            InvokePolicy::new(allow.iter().map(|s| s.to_string()), RiskTier::Low),
        ),
    )]));

    let work = tmp(tag);
    let cfg = HostConfig {
        fs: FsPolicy::rooted(vec![work.clone()], true),
        ..HostConfig::default()
    };
    let host = ComponentHost::with_services(cfg, Arc::new(NullAudit), services)
        .expect("宿主应能启动");

    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("../wasm-host/tests/fixtures/full.wasm");
    let wasm = std::fs::read(&src).expect("夹具 full.wasm 缺失");
    let path = work.join("full.wasm");
    std::fs::write(&path, inject_manifest(wasm, &manifest())).unwrap();

    let id = host.load(&path).expect("full world 组件应能加载");
    (host, id, work)
}

/// 走**生产路径**：宿主 `call` 必须在阻塞线程上执行。
///
/// 组件工具的真实入口是 `ComponentTool::call` 里的 `spawn_blocking`；
/// 这里直接在主线程调用会拿不到 tokio 运行时，能力提供者会报"没有运行时"
/// ——这正是 `RegistryServices::drive` 的保护，测试不该绕过它。
async fn probe(host: Arc<ComponentHost>, id: String, file: PathBuf) -> String {
    // 回合号必须由内核给：这里是"组件工具被调用"的等价路径。
    host.begin_call(wasm_host::CallScope {
        turn: 3,
        session_id: "s".into(),
        workspace_root: Some(file.parent().unwrap().to_path_buf()),
        scope: vec![],
        denylist: vec![],
        read_only: false,
    });
    tokio::task::spawn_blocking(move || {
        host.call(
            &id,
            ComponentRequest {
                tool: "full.probe".into(),
                args: file.display().to_string(),
            },
        )
        .expect("调用不应在宿主层失败")
        .summary
    })
    .await
    .expect("阻塞任务不应 panic")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn component_reaches_a_real_registry_tool_through_the_host() {
    let (host, id, work) = setup("backflow-allow", &["echo.echo"]);
    let file = work.join("probe.txt");
    let summary = probe(Arc::new(host), id, file).await;

    assert!(
        summary.contains("tools=hi@t3@"),
        "组件应真的调到内核工具并拿到内核上下文：{summary}"
    );
    // 没注入 http/process 提供者 ⇒ 两道闸门仍是拒绝，且不是"崩溃"。
    assert!(summary.contains("http=denied"), "{summary}");
    assert!(summary.contains("proc=denied"), "{summary}");
    // 自己注册的工具不得出现在自己的可见面里。
    assert!(summary.contains("self=hidden"), "{summary}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn component_cannot_reach_a_tool_outside_its_invoke_list() {
    // 白名单为空：工具面必须是空的，回调必须被拒。
    let (host, id, work) = setup("backflow-deny", &[]);
    let summary = probe(Arc::new(host), id, work.join("probe.txt")).await;
    assert!(summary.contains("tools=denied"), "{summary}");
    assert!(
        summary.contains("list=0"),
        "看得见必须等于调得动：空清单时工具面也应为空：{summary}"
    );
}

/// 宿主交给提供者的工具面（`tools.list`）与回调清单是同一份过滤结果。
#[test]
fn visible_tool_list_matches_what_can_be_invoked() {
    let services = RegistryServices::new(
        {
            let r = Arc::new(ToolRegistry::new());
            r.insert(Arc::new(Echo)).unwrap();
            r
        },
        InvokePolicy::new(["echo.echo"], RiskTier::Low),
    );
    let listed: Vec<ToolSpec> = services.tools("full.probe");
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].name, "echo.echo");
}
