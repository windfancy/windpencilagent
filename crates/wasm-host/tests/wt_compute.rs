//! 新契约（`wt@1.0.0`）的端到端验收：装载一个**真实的**第三方组件并调它的工具。
//!
//! 夹具 `fixtures/wt.crypto.wasm` 来自 `windtoolkit-wit` 的发布产物——它按
//! `wt@1.0.0` 编译、带 `wasi:cli|clocks|io|random` 的 std 导入、只导出 `core`。
//! 用它当夹具的理由：这不是"我们自己编的组件"，能同时验证三件事——
//!
//! 1. 契约兼容：清单 `abi = wt@1.0.0` 能被读出来，工具面能列出来；
//! 2. WASI 兼容：组件 std 的时钟/随机/stdio 桩能撑住实例化；
//! 3. 能力出口：纯计算组件不碰 `host.call`，但 `host` 接口仍要正确注册。

use std::path::{Path, PathBuf};
use std::sync::Arc;

use wasm_host::wt::{HostCall, Limits, WtComponent};

/// 记录被调用过的方法：纯计算组件不该调用任何方法。
struct Recorder {
    calls: std::sync::Mutex<Vec<String>>,
}

impl HostCall for Recorder {
    fn call(&self, _component: &str, method: &str, _payload: &str) -> Result<String, String> {
        self.calls.lock().unwrap().push(method.to_string());
        Err(format!("测试桩拒绝 {method}"))
    }
}

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name)
}

#[test]
fn loads_third_party_compute_component_and_calls_a_tool() {
    let rec = Arc::new(Recorder {
        calls: std::sync::Mutex::new(Vec::new()),
    });
    let c = WtComponent::load(&fixture("wt.crypto.wasm"), rec.clone(), Limits::default())
        .expect("wt@1.0.0 组件应能装载");

    assert_eq!(c.manifest.id, "wt.crypto");
    assert_eq!(c.manifest.abi, "wt@1.0.0");
    assert_eq!(c.manifest.sandbox, "compute");
    assert!(!c.full, "纯工具组件应按 plugin 装载，不该被当成带页面的");

    let names: Vec<&str> = c.tools.iter().map(|t| t.name.as_str()).collect();
    assert!(names.contains(&"hash.identify"), "工具面：{names:?}");
    assert!(names.contains(&"enc.transform"), "工具面：{names:?}");
    // 风险档要从 WIT 枚举正确翻成字符串（翻错会让审批全放或全拦）
    let hash = c.tools.iter().find(|t| t.name == "hash.identify").unwrap();
    assert_eq!(hash.risk, "none");

    let reply = c
        .call("hash.identify", r#"{"hash":"5d41402abc4b2a76b9719d911017c592"}"#)
        .expect("调用应成功");
    assert!(reply.ok, "组件返回失败：{}", reply.summary);
    assert!(!reply.summary.is_empty(), "summary 不能为空（它进模型上下文）");

    assert!(
        rec.calls.lock().unwrap().is_empty(),
        "纯计算组件不该调用 host.call：{:?}",
        rec.calls.lock().unwrap()
    );
}

/// 网络类组件（`wt.web`）装载：它导出 9 个工具，全部经 `host.call` 触达外部。
///
/// 这条守的是"有网络能力的第三方组件也能装"——契约兼容不能只对纯计算组件成立。
/// 不真发请求（那要配置白名单 + 真目标），只验证装载、工具面与风险档。
#[test]
fn loads_a_network_component_with_its_tool_surface() {
    let rec = Arc::new(Recorder {
        calls: std::sync::Mutex::new(Vec::new()),
    });
    let c = WtComponent::load(&fixture("wt.web.wasm"), rec, Limits::default())
        .expect("网络类 wt 组件应能装载");
    assert_eq!(c.manifest.id, "wt.web");
    assert_eq!(c.manifest.abi, "wt@1.0.0");
    assert!(!c.full);

    let names: Vec<&str> = c.tools.iter().map(|t| t.name.as_str()).collect();
    for want in ["web.open", "web.get", "http.request", "web.cookies", "web.close"] {
        assert!(names.contains(&want), "缺工具 {want}：{names:?}");
    }
    // 会话类工具不是"无风险"：它们会带 cookie 发请求，审批要能看见。
    let open = c.tools.iter().find(|t| t.name == "web.open").unwrap();
    assert_ne!(open.risk, "none", "带网络副作用的不该标 none");
}

#[test]
fn unknown_tool_is_a_business_error_not_a_trap() {
    let c = WtComponent::load(&fixture("wt.crypto.wasm"), Arc::new(Recorder {
        calls: std::sync::Mutex::new(Vec::new()),
    }), Limits::default())
    .expect("装载");

    let err = c.call("nope.nope", "{}").unwrap_err();
    assert!(err.contains("参数不合法"), "未知工具应折成参数错误：{err}");
}

#[test]
fn missing_fixture_reports_a_clear_error() {
    let err = WtComponent::load(
        Path::new("definitely-not-here.wasm"),
        Arc::new(Recorder {
            calls: std::sync::Mutex::new(Vec::new()),
        }),
        Limits::default(),
    )
    .unwrap_err();
    assert!(err.contains("读组件失败"), "{err}");
}
