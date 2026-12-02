//! 端到端验收：真实 .wasm 组件的发现 → 加载 → 调用 → 卸载。
//!
//! 夹具 `fixtures/hello.wasm` 由 `fixtures/hello-component/` 编译而来：
//! ```text
//! cd crates/wasm-host/tests/fixtures/hello-component
//! cargo build --target wasm32-wasip2 --release
//! cp target/wasm32-wasip2/release/hello_component.wasm ../hello.wasm
//! ```
//! 清单在测试里注入（而不是编译期写死），这样夹具不必依赖额外构建步骤，
//! 也顺便验证了"清单可以被外部追加/替换"这个部署形态。

use std::path::Path;
use std::sync::Arc;

use wasm_host::{
    AuditEvent, AuditKind, AuditSink, ComponentHost, ComponentRequest, DetailBody, HostConfig,
    NullAudit, World,
};

const MANIFEST_SECTION: &str = "wpa.manifest";

/// 把 custom section 追加到组件末尾。wasm 允许 custom section 出现在任意位置。
fn inject_manifest(mut wasm: Vec<u8>, json: &str) -> Vec<u8> {
    let mut payload = Vec::new();
    assert!(MANIFEST_SECTION.len() < 128);
    payload.push(MANIFEST_SECTION.len() as u8);
    payload.extend_from_slice(MANIFEST_SECTION.as_bytes());
    payload.extend_from_slice(json.as_bytes());

    wasm.push(0x00); // custom section id
    let mut len = payload.len();
    loop {
        let mut b = (len & 0x7f) as u8;
        len >>= 7;
        if len != 0 {
            b |= 0x80;
        }
        wasm.push(b);
        if len == 0 {
            break;
        }
    }
    wasm.extend_from_slice(&payload);
    wasm
}

fn fixture(tag: &str) -> (std::path::PathBuf, Vec<u8>) {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/hello.wasm");
    let bytes = std::fs::read(&src).expect("夹具 hello.wasm 缺失，先按文件头注释重新编译");
    let base = std::env::var("CARGO_TARGET_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|_| {
            std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target")
        });
    let dir = base.join("test-tmp").join(tag);
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    (dir, bytes)
}

fn manifest(sandbox: &str) -> String {
    // abi 取宿主的当前版本：写死会在每次升 minor 时让"world 不符"的用例
    // 提前死在 ABI 闸上，验不到它本意要验的那件事。
    format!(
        r#"{{"id":"hello.echo","name":"回声","version":"0.1.0","abi":"{}",
            "sandbox":"{sandbox}","description":"夹具","capabilities":["text_echo"],
            "depends-on":[],"phases":[],"hook-priority":100}}"#,
        wasm_host::ABI_VERSION
    )
}

struct Collect(Arc<std::sync::Mutex<Vec<AuditEvent>>>);

impl AuditSink for Collect {
    fn record(&self, ev: &AuditEvent) {
        self.0.lock().unwrap().push(ev.clone());
    }
}

#[test]
fn real_component_loads_calls_and_reports() {
    let (dir, wasm) = fixture("e2e-hello");
    let path = dir.join("hello.wasm");
    std::fs::write(&path, inject_manifest(wasm, &manifest("base"))).unwrap();

    let audit = Arc::new(std::sync::Mutex::new(Vec::new()));
    let host = ComponentHost::new(
        HostConfig::default(),
        Arc::new(Collect(audit.clone())),
    )
    .expect("宿主应能启动");

    // 1) 发现：只读清单，不实例化
    let items = host.discover(&dir).unwrap();
    assert_eq!(items.len(), 1);
    let m = items[0].outcome.as_ref().expect("清单应可解析");
    assert_eq!(m.id, "hello.echo");
    assert_eq!(wasm_host::validate(m).unwrap(), World::Base);

    // 2) 加载：实例化 + 注册
    let id = host.load(&path).expect("组件应能加载");
    assert_eq!(id, "hello.echo");

    // 3) 工具面
    let tools = host.tools(&id).unwrap();
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0].name, "hello.echo");
    assert_eq!(tools[0].risk, "none");
    assert!(tools[0].input_schema.contains("properties"));

    // 4) 调用：中文往返 + JSON detail
    let reply = host
        .call(
            &id,
            ComponentRequest {
                tool: "hello.echo".into(),
                args: r#"{"text":"你好，组件"}"#.into(),
            },
        )
        .expect("调用应成功");
    assert!(reply.ok);
    assert_eq!(reply.summary, "你好，组件");
    match reply.detail {
        Some(DetailBody::Json(s)) => assert!(s.contains("你好")),
        other => panic!("detail 应是 json，实际：{other:?}"),
    }
    // 耗时以宿主实测为准，组件返回 0 也必须被覆盖成真实值
    assert!(reply.duration_ms < 60_000);

    // 5) 业务错误要变成 Err，而不是 ok=false 的静默失败
    let err = host
        .call(
            &id,
            ComponentRequest {
                tool: "hello.echo".into(),
                args: r#"{"no_text":1}"#.into(),
            },
        )
        .expect_err("缺参数必须报错");
    // 回传给人/模型的是"哪里错了"，不是 Rust 变体名：`InvalidArgs(...)` 这种
    // 内部形式对模型没有增量信息，对用户更是噪音。
    let text = format!("{err}");
    assert!(text.contains("参数错误"), "实际：{text}");
    assert!(text.contains("缺少 text 字段"), "实际：{text}");
    assert!(!text.contains("InvalidArgs"), "不得泄露内部变体名：{text}");

    // 6) 健康度与审计
    let health = host.health();
    assert_eq!(health.len(), 1);
    assert_eq!(health[0].id, "hello.echo");
    assert_eq!(health[0].breaker, "closed");
    assert!(health[0].calls >= 2);

    let events = audit.lock().unwrap();
    assert!(events.iter().any(|e| e.kind == AuditKind::Load));
    assert!(events.iter().any(|e| e.kind == AuditKind::Call));

    // 7) 卸载后调用必须失败
    drop(events);
    host.unload(&id);
    assert!(host.call(&id, ComponentRequest::default()).is_err());
    assert!(host.health().is_empty());

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn world_mismatch_between_manifest_and_component_is_rejected() {
    // 组件是 base（只导出 core），清单却声称 full：full 要求导出 hooks，
    // 静态对账就该拦住，而不是等 wasmtime 在实例化时报一句
    // "no exported instance named windpencil:wpa/hooks"——用户看不出是清单写宽了。
    //
    // 注意与本用例改造前的区别：以前要求 full 必须 import 全部六个能力接口，
    // 那条规则把"只读组件"也判成非法；现在只约束上限（不许越权 import）
    // 加导出面（必须有 hooks）。
    let (dir, wasm) = fixture("e2e-mismatch");
    let path = dir.join("hello.wasm");
    std::fs::write(&path, inject_manifest(wasm, &manifest("full"))).unwrap();

    let host = ComponentHost::new(HostConfig::default(), Arc::new(NullAudit)).unwrap();
    let err = host.load(&path).expect_err("world 与二进制不符必须拒绝");
    let msg = format!("{err}");
    assert!(msg.contains("world=full"), "实际：{msg}");
    assert!(msg.contains("hooks"), "应指明缺的导出：{msg}");
    let _ = std::fs::remove_dir_all(&dir);
}
