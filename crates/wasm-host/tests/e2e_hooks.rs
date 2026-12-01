//! 端到端验收：standard world 组件的钩子裁决路径。
//!
//! 夹具 `fixtures/guard.wasm` 由 `fixtures/guard-component/` 编译而来：
//! ```text
//! cd crates/wasm-host/tests/fixtures/guard-component
//! cargo build --target wasm32-wasip2 --release
//! cp target/wasm32-wasip2/release/guard_component.wasm ../guard.wasm
//! ```
//!
//! 这个用例覆盖的是"扩展能改变流程"这条主线：deny / ask / modify / follow-up
//! 四条通道，加上 `session` 资源的 turn 与 scope 快照能真正读到宿主给的值。

use std::path::Path;
use std::sync::Arc;

use wasm_host::{
    AuditEvent, AuditKind, AuditSink, ComponentHost, ComponentRequest, EventKind, HostConfig,
    NullAudit, PluginEvent, World,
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

fn manifest(sandbox: &str) -> String {
    format!(
        r#"{{"id":"guard.destructive","name":"拦截","version":"0.1.0","abi":"wpa@1.0.0",
            "sandbox":"{sandbox}","description":"纯钩子组件","capabilities":[],
            "depends-on":[],"phases":[],"hook-priority":10}}"#
    )
}

struct Collect(Arc<std::sync::Mutex<Vec<AuditEvent>>>);

impl AuditSink for Collect {
    fn record(&self, ev: &AuditEvent) {
        self.0.lock().unwrap().push(ev.clone());
    }
}

/// 装好一个 standard world 的 guard 组件，返回宿主与组件 id。
fn setup(tag: &str) -> (ComponentHost, String, Arc<std::sync::Mutex<Vec<AuditEvent>>>) {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/guard.wasm");
    let wasm = std::fs::read(&src).expect("夹具 guard.wasm 缺失，先按文件头注释重新编译");

    let base = std::env::var("CARGO_TARGET_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|_| {
            std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target")
        });
    let dir = base.join("test-tmp").join(tag);
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("guard.wasm");
    std::fs::write(&path, inject_manifest(wasm, &manifest("standard"))).unwrap();

    let audit = Arc::new(std::sync::Mutex::new(Vec::new()));
    let host = ComponentHost::new(HostConfig::default(), Arc::new(Collect(audit.clone()))).unwrap();
    let id = host.load(&path).expect("standard world 组件应能加载");
    (host, id, audit)
}

#[test]
fn standard_world_component_loads_without_tools() {
    let (host, id, _) = setup("e2e-guard-load");
    assert_eq!(id, "guard.destructive");

    // 纯钩子组件：工具面必须为空，否则会被塞进 LLM 工具列表。
    assert!(host.tools(&id).unwrap().is_empty(), "钩子组件不应注册工具");

    let health = host.health();
    assert_eq!(health.len(), 1);
    assert_eq!(health[0].world, "standard");
}

#[test]
fn hooks_deny_ask_modify_and_follow_up() {
    let (host, _id, audit) = setup("e2e-guard-hooks");
    host.set_scope(vec!["fs:read".into()], vec!["fs:write".into()]);

    // 1) before-tool 命中破坏性命令 → deny，且必须短路后续处理
    let ev = PluginEvent::new(EventKind::BeforeTool, 1)
        .with_tool("bash", "critical")
        .with_payload(r#"{"cmd":"rm -rf /"}"#);
    let d = host.emit(&ev);
    assert!(d.is_blocked(), "破坏性命令必须被拦截");
    assert!(
        d.deny.as_ref().unwrap().contains("破坏性"),
        "原因来自组件：{:?}",
        d.deny
    );
    assert!(!d.requires_approval(), "已被 deny 时不应该再要求审批");

    // 2) before-tool 改文件 → ask，交人工审批
    let ev = PluginEvent::new(EventKind::BeforeTool, 1)
        .with_tool("write", "medium")
        .with_payload(r#"{"path":"a.txt"}"#);
    let d = host.emit(&ev);
    assert!(!d.is_blocked());
    assert!(d.requires_approval(), "写文件必须转人工审批");
    assert!(d.ask.as_ref().unwrap().contains("write"));

    // 3) 普通工具 → pass，裁决必须完全无副作用
    let ev = PluginEvent::new(EventKind::BeforeTool, 1)
        .with_tool("read", "low")
        .with_payload(r#"{"path":"a.txt"}"#);
    assert!(host.emit(&ev).is_inert(), "只读工具不该被干扰");

    // 4) context → modify
    let d = host.emit(&PluginEvent::new(EventKind::Context, 1));
    assert_eq!(d.modifies.len(), 1);
    assert!(d.modifies[0].contains("guard"), "改写载荷应来自组件");

    // 5) turn-end → follow-up
    let d = host.emit(&PluginEvent::new(EventKind::TurnEnd, 1));
    assert_eq!(d.follow_ups.len(), 1);
    assert!(d.follow_ups[0].contains("复核"));

    // 审计要能解释"哪一步被谁改写了"
    let events = audit.lock().unwrap();
    assert!(
        events
            .iter()
            .any(|e| e.kind == AuditKind::Hook && e.detail.contains("deny")),
        "deny 必须进审计"
    );
}

#[test]
fn session_resource_exposes_turn_and_scope() {
    let (host, id, _) = setup("e2e-guard-session");
    host.set_scope(vec!["fs:read".into(), "net:http".into()], vec![]);

    // 组件在 turn-start 里读 current()，把 turn 与 scope 长度写成注记。
    let d = host.emit(&PluginEvent::new(EventKind::TurnStart, 3));
    assert!(d.is_inert(), "turn-start 不该产生裁决");

    let notes = host.take_notes(&id);
    assert_eq!(notes.len(), 1, "应拿到一条注记，实际：{notes:?}");
    assert!(notes[0].contains("第 3 回合"), "turn 未贯通：{}", notes[0]);
    assert!(notes[0].contains("授权 2 项"), "scope 快照未贯通：{}", notes[0]);

    // 取走即清空：重复读不会把同一句话堆进上下文。
    assert!(host.take_notes(&id).is_empty());
}

#[test]
fn standard_component_claiming_full_gets_narrowed_not_promoted() {
    // 组件实际是 standard（只 import session），清单却声称 full。
    //
    // 这类"清单比二进制宽"不再当非法：full 只约束**上限**，组件没 import 的
    // 接口本来就调不动。关键是把它生效的能力面收窄到"实际 import 的接口"，
    // 否则 UI 与审计会按 full 展示一份它根本拿不到的能力（撒谎）。
    //
    // 真正的越权（清单说 base/standard 却 import 了能力接口）仍然在
    // `world_mismatch_between_manifest_and_component_is_rejected` 里拒绝。
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/guard.wasm");
    let wasm = std::fs::read(&src).unwrap();
    let base = std::env::var("CARGO_TARGET_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|_| {
            std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target")
        });
    let dir = base.join("test-tmp").join("e2e-guard-full");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("guard.wasm");
    std::fs::write(&path, inject_manifest(wasm, &manifest("full"))).unwrap();

    let host = ComponentHost::new(HostConfig::default(), Arc::new(NullAudit)).unwrap();
    let id = host.load(&path).expect("full 上限允许组件少 import，不该拒绝装载");

    let caps = host.capabilities(&id).expect("已装载就该有能力面");
    // guard.wasm 只 import session：能力面只能是它。
    assert_eq!(caps.to_string(), "session", "能力面必须按实际 import 收窄");
    assert!(!caps.contains(wasm_host::Capability::Fs));
    assert!(!caps.contains(wasm_host::Capability::Http));
}

#[test]
fn base_component_never_receives_hook_events() {
    // base 组件没有 hooks 导出：即使已加载，也不能被投递事件，
    // 否则会对没有该导出的实例调用不存在的函数。
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/hello.wasm");
    let wasm = std::fs::read(&src).unwrap();
    let base = std::env::var("CARGO_TARGET_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|_| {
            std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target")
        });
    let dir = base.join("test-tmp").join("e2e-base-no-hooks");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("hello.wasm");
    std::fs::write(
        &path,
        inject_manifest(
            wasm,
            r#"{"id":"hello.echo","name":"回声","version":"0.1.0","abi":"wpa@1.0.0",
                "sandbox":"base","capabilities":["text_echo"],"hook-priority":1}"#,
        ),
    )
    .unwrap();

    let host = ComponentHost::new(HostConfig::default(), Arc::new(NullAudit)).unwrap();
    host.load(&path).unwrap();

    // 事件不该被投递给 base；同时 base 的工具仍然可用。
    assert!(host.emit(&PluginEvent::new(EventKind::TurnStart, 1)).is_inert());
    let reply = host
        .call(
            "hello.echo",
            ComponentRequest {
                tool: "hello.echo".into(),
                args: r#"{"text":"ok"}"#.into(),
            },
        )
        .unwrap();
    assert!(reply.ok);
    assert_eq!(World::Base.as_str(), "base");
}
