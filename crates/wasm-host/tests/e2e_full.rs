//! 端到端验收：full world 的六个能力闸门 + 两条边界（钩子内回调、组件崩溃）。
//!
//! 夹具 `fixtures/full.wasm` 由 `fixtures/full-component/` 编译而来（命令见该 crate 头注释）。
//!
//! 这里断言的核心不是"功能能用"，而是**权限边界**：
//! 同一个组件，注入服务与不注入服务，拿到的能力必须完全不同；
//! 钩子里回调工具必须被拒（否则重入同一 Store 死锁）；
//! 组件 panic 必须被当作 pass，主循环照常。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use wasm_host::{
    AuditEvent, AuditKind, AuditSink, Capability, CapabilitySet, ComponentHost, ComponentReply,
    ComponentRequest, ComponentServices, ExecRequest, ExecResult, EventKind, FsPolicy, HostConfig,
    HttpRequest, HttpResponse, InvokeCtx, NullAudit, PluginEvent, ServiceError, ToolSpec,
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
    // abi 跟着宿主走：写死会在每次升 minor 时让整个 full world 用例集体失效。
    format!(
        r#"{{"id":"full.probe","name":"全能力探针","version":"0.1.0","abi":"{}",
        "sandbox":"full","description":"验收 full world","capabilities":[],
        "depends-on":[],"phases":[],"hook-priority":20}}"#,
        wasm_host::ABI_VERSION
    )
}

fn tmp(tag: &str) -> PathBuf {
    let base = std::env::var("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target"));
    let dir = base.join("test-tmp").join(tag);
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    // 策略明确拒绝 `..`，而默认 base 路径里可能带 `..`：这里先规范化再交给组件。
    dir.canonicalize().unwrap()
}

/// 装好组件，返回（宿主，组件 id，审计收集器，工作目录）。
fn setup(
    tag: &str,
    cfg: HostConfig,
    services: Arc<dyn ComponentServices>,
    audit: Arc<dyn AuditSink>,
) -> (ComponentHost, String, PathBuf) {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/full.wasm");
    let wasm = std::fs::read(&src).expect("夹具 full.wasm 缺失，先按 crate 头注释重新编译");

    let dir = tmp(tag);
    let path = dir.join("full.wasm");
    std::fs::write(&path, inject_manifest(wasm, &manifest())).unwrap();

    let host = ComponentHost::with_services(cfg, audit, services).expect("宿主应能启动");
    let id = host.load(&path).expect("full world 组件应能加载");
    (host, id, dir)
}

/// 只提供 http / exec / tools 的假实现：用来证明"注入什么就只拿到什么"。
struct MockServices;

impl ComponentServices for MockServices {
    fn http(&self, _component: &str, req: HttpRequest) -> Result<HttpResponse, ServiceError> {
        // 断言组件确实把请求原样递了过来，而不是宿主替它编造。
        assert_eq!(req.method, "GET");
        Ok(HttpResponse {
            status: 204,
            headers: vec![],
            body: String::new(),
            truncated: false,
        })
    }

    fn exec(&self, _component: &str, req: ExecRequest) -> Result<ExecResult, ServiceError> {
        assert_eq!(req.program, "cmd");
        Ok(ExecResult {
            status: 0,
            stdout: "ok\n".into(),
            stderr: String::new(),
            truncated: false,
        })
    }

    fn invoke(&self, cx: InvokeCtx) -> Result<ComponentReply, ServiceError> {
        assert_eq!(cx.tool, "echo.echo");
        Ok(ComponentReply {
            ok: true,
            summary: "echo:hi".into(),
            detail: None,
            duration_ms: 0,
        })
    }

    fn tools(&self, _component: &str) -> Vec<ToolSpec> {
        vec![ToolSpec {
            name: "echo.echo".into(),
            brief: "回声".into(),
            description: "把文本原样返回".into(),
            input_schema: r#"{"type":"object"}"#.into(),
            capabilities: vec!["text_echo".into()],
            risk: "low".into(),
        }]
    }
}

struct Collect(Arc<Mutex<Vec<AuditEvent>>>);

impl AuditSink for Collect {
    fn record(&self, ev: &AuditEvent) {
        self.0.lock().unwrap().push(ev.clone());
    }
}

#[test]
fn full_component_uses_injected_services() {
    let dir = tmp("e2e-full-inject");
    let work = dir.join("work");
    std::fs::create_dir_all(&work).unwrap();
    let target = work.join("probe.txt");

    let cfg = HostConfig {
        fs: FsPolicy::rooted(vec![work.clone()], true),
        kv_dir: Some(dir.join("kv")),
        ..Default::default()
    };
    let (host, id, _dir) = setup(
        "e2e-full-inject-run",
        cfg,
        Arc::new(MockServices),
        Arc::new(NullAudit),
    );

    let reply = host
        .call(
            &id,
            ComponentRequest {
                tool: "full.probe".into(),
                args: target.to_string_lossy().into_owned(),
            },
        )
        .expect("full 组件调用应成功");

    let s = &reply.summary;
    assert!(s.contains("kv=ok"), "kv 应可用：{s}");
    assert!(s.contains("fs=ok"), "文件读写应可用：{s}");
    assert!(s.contains("http=204"), "http 应走注入的实现：{s}");
    assert!(s.contains("proc=0"), "process 应走注入的实现：{s}");
    assert!(s.contains("tools=echo:hi"), "工具回调应走注入的实现：{s}");
    assert!(s.contains("self=hidden"), "组件不得在工具列表里看到自己：{s}");
    assert_eq!(std::fs::read(&target).unwrap(), b"hello");

    // kv 必须真的落盘：重开宿主（新实例）仍能读到同一个组件命名空间。
    drop(host);
    assert!(
        dir.join("kv").join("full.probe.json").exists(),
        "kv 未落盘到 <kv_dir>/<id>.json"
    );
}

#[test]
fn full_component_without_services_is_denied() {
    let dir = tmp("e2e-full-deny");
    let work = dir.join("work");
    std::fs::create_dir_all(&work).unwrap();
    let target = work.join("probe.txt");

    // 关键：不注入服务，且 fs 不给授权根。
    let (host, id, _dir) = setup(
        "e2e-full-deny-run",
        HostConfig::default(),
        Arc::new(wasm_host::NoServices),
        Arc::new(NullAudit),
    );

    let reply = host
        .call(
            &id,
            ComponentRequest {
                tool: "full.probe".into(),
                args: target.to_string_lossy().into_owned(),
            },
        )
        .expect("缺能力不等于组件崩，调用本身应成功");

    let s = &reply.summary;
    assert!(s.contains("fs=denied"), "没有授权根必须拒绝文件访问：{s}");
    assert!(s.contains("http=denied"), "没有提供者必须拒绝 http：{s}");
    assert!(s.contains("proc=denied"), "没有提供者必须拒绝进程：{s}");
    assert!(s.contains("tools=denied"), "没有提供者必须拒绝工具回调：{s}");
    assert!(s.contains("list=0"), "没有提供者时工具列表必须为空：{s}");
    assert!(
        !target.exists(),
        "被拒绝的写入不能在磁盘上留下痕迹"
    );
}

#[test]
fn hook_cannot_invoke_tools() {
    let (host, id, _dir) = setup(
        "e2e-full-hook-invoke",
        HostConfig::default(),
        Arc::new(MockServices),
        Arc::new(NullAudit),
    );

    let d = host.emit(&PluginEvent::new(EventKind::TurnStart, 1));
    assert!(d.is_inert(), "钩子不该产生裁决");

    let notes = host.take_notes(&id);
    assert_eq!(notes.len(), 1, "应拿到一条注记：{notes:?}");
    assert!(
        notes[0].contains("钩子内回调已被拒绝"),
        "钩子内 tools.invoke 必须被拒（否则重入死锁）：{}",
        notes[0]
    );
}

#[test]
fn hook_trap_is_treated_as_pass() {
    let audit = Arc::new(Mutex::new(Vec::new()));
    let (host, _id, _dir) = setup(
        "e2e-full-hook-trap",
        HostConfig::default(),
        Arc::new(MockServices),
        Arc::new(Collect(audit.clone())),
    );

    // 载荷带 boom：组件在 before-tool 里 panic → trap。
    let d = host.emit(
        &PluginEvent::new(EventKind::BeforeTool, 1)
            .with_tool("bash", "high")
            .with_payload(r#"{"cmd":"boom"}"#),
    );
    assert!(d.is_inert(), "组件崩了必须按 pass 处理，不能阻断主循环");

    let events = audit.lock().unwrap();
    assert!(
        events
            .iter()
            .any(|e| e.kind == AuditKind::Trap && e.detail.contains("before-tool")),
        "必须留下 trap 审计：{events:?}"
    );

    // 崩过一次之后，钩子仍能正常投递（熔断未触发，状态未污染）。
    drop(events);
    let d = host.emit(&PluginEvent::new(EventKind::TurnEnd, 1));
    assert!(d.is_inert());
}

#[test]
fn full_component_exposes_its_tool() {    let (host, id, _dir) = setup(
        "e2e-full-tools",
        HostConfig::default(),
        Arc::new(wasm_host::NoServices),
        Arc::new(NullAudit),
    );
    let tools = host.tools(&id).unwrap();
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0].name, "full.probe");
    assert_eq!(tools[0].risk, "low");

    let h = host.health();
    assert_eq!(h[0].world, "full");
    assert!(h[0].detail.contains("kv"), "能力集应包含 kv：{}", h[0].detail);
}

/// 覆盖式语义的端到端证明：**装 full，但只开 http**。
///
/// 这条用例与 `full_component_without_services_is_denied` 的区别在于——
/// 服务全都注入了、fs 授权根也给了，唯一挡路的是能力配置本身。
/// 如果这里仍然全通，说明"配置"只是审计上的装饰，没有真的落到调用路径上。
#[test]
fn capability_config_narrows_full_world() {
    let dir = tmp("e2e-full-narrow");
    let work = dir.join("work");
    std::fs::create_dir_all(&work).unwrap();
    let target = work.join("blocked.txt");

    let mut grants = BTreeMap::new();
    grants.insert("full.probe".to_string(), vec!["http".to_string()]);

    let cfg = HostConfig {
        fs: FsPolicy::rooted(vec![work.clone()], true),
        kv_dir: Some(dir.join("kv")),
        grants,
        ..Default::default()
    };
    let (host, id, _dir) = setup(
        "e2e-full-narrow-run",
        cfg,
        Arc::new(MockServices),
        Arc::new(NullAudit),
    );

    // 生效集必须被裁剪：只剩结构件 session 与显式列出的 http。
    let caps = host.capabilities(&id).expect("组件应已装载");
    assert!(caps.contains(Capability::Session), "结构件必须保留：{caps}");
    assert!(caps.contains(Capability::Http));
    for c in [
        Capability::Log,
        Capability::Kv,
        Capability::Fs,
        Capability::Process,
        Capability::Tools,
    ] {
        assert!(!caps.contains(c), "{} 未配置却出现在生效集：{caps}", c.as_str());
    }
    // 同一份集合可以直接反推"可配置清单"，UI 据此渲染开关。
    let optional = CapabilitySet::optional_ceiling(wasm_host::World::Full);
    assert!(optional.contains(Capability::Http));
    // Health 要能直接给出开关状态，别让 UI 去解析字符串。
    let h = host.health();
    let me = h.iter().find(|x| x.id == "full.probe").expect("应能查到组件");
    assert_eq!(me.caps, vec!["session".to_string(), "http".to_string()]);

    let reply = host
        .call(
            &id,
            ComponentRequest {
                tool: "full.probe".into(),
                args: target.to_string_lossy().into_owned(),
            },
        )
        .expect("能力被裁不等于组件崩，调用本身应成功");

    let s = &reply.summary;
    assert!(s.contains("http=204"), "唯一开着的 http 必须照常可用：{s}");
    assert!(s.contains("fs=denied"), "没配置的 fs 必须被拦：{s}");
    assert!(s.contains("kv=denied"), "没配置的 kv 必须被拦：{s}");
    assert!(s.contains("proc=denied"), "没配置的 process 必须被拦：{s}");
    assert!(s.contains("tools=denied"), "没配置的 tools 必须被拦：{s}");
    assert!(s.contains("list=0"), "tools 关闭时工具列表必须为空：{s}");
    assert!(!target.exists(), "被拦下的写入不能在磁盘上留下痕迹");
}
