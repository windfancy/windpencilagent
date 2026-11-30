//! 端到端验收：死循环必须被掐断，且掐断不能把宿主或实例带坏。
//!
//! 夹具 `fixtures/loop.wasm` 由 `fixtures/loop-component/` 编译而来：
//! ```text
//! cd crates/wasm-host/tests/fixtures/loop-component
//! cargo build --target wasm32-wasip2 --release
//! cp target/wasm32-wasip2/release/loop_component.wasm ../loop.wasm
//! ```
//!
//! 这组用例只关心三件事：
//! 1. 工具调用跑飞 → `HostError::Timeout`，**耗时可预期**（不是干等默认 30s）；
//! 2. 钩子跑飞 → 按 `pass` 处理，主循环拿到 inert 裁决，审计里记 `Timeout`；
//! 3. 掐断之后同一实例还能继续用（epoch deadline 被重置，实例没被污染）。
//!
//! 为了让"超时"而不是"fuel 耗尽"先到，测试把 fuel 设得极大：这样断言到的
//! 是 epoch 中断这条路径，而不是"指令数用完"。

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use wasm_host::{
    AuditEvent, AuditKind, AuditSink, ComponentHost, ComponentReply, ComponentRequest, EventKind,
    HostConfig, HostError, Limits, PluginEvent,
};

const MANIFEST_SECTION: &str = "wpa.manifest";

fn inject_manifest(mut wasm: Vec<u8>, json: &str) -> Vec<u8> {
    let mut payload = Vec::new();
    payload.push(MANIFEST_SECTION.len() as u8);
    payload.extend_from_slice(MANIFEST_SECTION.as_bytes());
    payload.extend_from_slice(json.as_bytes());

    wasm.push(0x00);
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

fn manifest() -> String {
    r#"{"id":"loop.probe","name":"超时探针","version":"0.1.0","abi":"wpa@1.0.0",
        "sandbox":"standard","description":"按载荷死循环","capabilities":[],
        "depends-on":[],"phases":[],"hook-priority":30}"#
        .to_string()
}

/// 1e12 fuel：空循环跑不完，保证先撞 epoch 而不是先烧完 fuel。
const HUGE_FUEL: u64 = 1_000_000_000_000;
const TIMEOUT_MS: u64 = 150;

struct Collect(Arc<Mutex<Vec<AuditEvent>>>);

impl AuditSink for Collect {
    fn record(&self, ev: &AuditEvent) {
        self.0.lock().unwrap().push(ev.clone());
    }
}

fn tmp(tag: &str) -> PathBuf {
    let base = std::env::var("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target"));
    let dir = base.join("test-tmp").join(tag);
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn setup(
    tag: &str,
    limits: Limits,
    audit: Arc<dyn AuditSink>,
) -> (ComponentHost, String, PathBuf) {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/loop.wasm");
    let wasm = std::fs::read(&src).expect("夹具 loop.wasm 缺失，先按文件头注释重新编译");

    let dir = tmp(tag);
    let path = dir.join("loop.wasm");
    std::fs::write(&path, inject_manifest(wasm, &manifest())).unwrap();

    let cfg = HostConfig {
        limits,
        ..Default::default()
    };
    let host = ComponentHost::new(cfg, audit).expect("宿主应能启动");
    let id = host.load(&path).expect("standard world 组件应能加载");
    (host, id, dir)
}

fn quick_limits() -> Limits {
    Limits {
        fuel: HUGE_FUEL,
        call_timeout_ms: TIMEOUT_MS,
        hook_timeout_ms: TIMEOUT_MS,
        ..Default::default()
    }
}

fn call_spin(host: &ComponentHost, id: &str, args: &str) -> Result<ComponentReply, HostError> {
    host.call(
        id,
        ComponentRequest {
            tool: "loop.spin".into(),
            args: args.into(),
        },
    )
}

#[test]
fn tool_call_that_spins_times_out_quickly() {
    let audit = Arc::new(Mutex::new(Vec::new()));
    let (host, id, _dir) = setup("e2e-timeout-call", quick_limits(), Arc::new(Collect(audit.clone())));

    let t0 = Instant::now();
    let err = call_spin(&host, &id, "loop").expect_err("死循环必须被掐断");
    let elapsed = t0.elapsed();

    assert!(
        matches!(err, HostError::Timeout(_)),
        "应报超时而不是笼统失败，实际：{err:?}"
    );
    // 关键：证明是 epoch 掐断，而不是等完默认 30s 或烧完 fuel。
    assert!(
        elapsed.as_millis() < 3_000,
        "{TIMEOUT_MS}ms 的限额却花了 {elapsed:?}，epoch 中断没生效"
    );
    assert!(
        elapsed.as_millis() >= TIMEOUT_MS as u128,
        "不该在限额之前就结束（{elapsed:?}）"
    );

    let events = audit.lock().unwrap();
    assert!(
        events
            .iter()
            .any(|e| e.kind == AuditKind::Timeout && e.component == "loop.probe"),
        "超时必须单独记一类，不能和崩溃混为一谈：{events:?}"
    );
}

#[test]
fn hook_that_spins_is_treated_as_pass() {
    let audit = Arc::new(Mutex::new(Vec::new()));
    let (host, _id, _dir) = setup("e2e-timeout-hook", quick_limits(), Arc::new(Collect(audit.clone())));

    let t0 = Instant::now();
    let d = host.emit(
        &PluginEvent::new(EventKind::BeforeTool, 1)
            .with_tool("bash", "high")
            .with_payload(r#"{"cmd":"loop"}"#),
    );
    let elapsed = t0.elapsed();

    assert!(
        d.is_inert(),
        "钩子超时必须按 pass 处理，不能阻断主循环：{d:?}"
    );
    assert!(
        elapsed.as_millis() < 3_000,
        "钩子 {TIMEOUT_MS}ms 限额却花了 {elapsed:?}"
    );

    let events = audit.lock().unwrap();
    assert!(
        events
            .iter()
            .any(|e| e.kind == AuditKind::Timeout && e.detail.contains("before-tool")),
        "钩子超时要有可定位的审计：{events:?}"
    );
}

#[test]
fn instance_still_works_after_timeout() {
    let audit = Arc::new(Mutex::new(Vec::new()));
    let (host, id, _dir) = setup(
        "e2e-timeout-recover",
        quick_limits(),
        Arc::new(Collect(audit.clone())),
    );

    // 先把它烧到超时。
    let err = call_spin(&host, &id, "loop").expect_err("第一次必须超时");
    assert!(matches!(err, HostError::Timeout(_)), "实际：{err:?}");

    // 再调一次正常路径：trap 之后 wasmtime 拒绝再进入旧实例，
    // 宿主必须先重建实例，否则这里会拿到 `cannot enter component instance`。
    let reply = call_spin(&host, &id, "fast").expect("超时不应污染实例（宿主应重建）");
    assert_eq!(reply.summary, "fast");

    // 重建这件事本身必须留痕：否则"为什么这个组件重启了"无从解释。
    {
        let events = audit.lock().unwrap();
        assert!(
            events
                .iter()
                .any(|e| e.kind == AuditKind::Reload && e.component == "loop.probe"),
            "trap 后应重建实例并写审计：{events:?}"
        );
    }

    // 钩子同理：跑飞一次之后，正常事件仍然能被投递。
    let d = host.emit(&PluginEvent::new(EventKind::BeforeTool, 2).with_payload("{}"));
    assert!(d.is_inert());
}
