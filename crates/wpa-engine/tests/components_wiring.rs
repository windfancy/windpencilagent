//! 组件装配的真实路径：**配置 → 目录扫描 → 装载 → 工具面 / kv 落点**。
//!
//! 这里故意不碰 LLM：装配层一旦依赖 provider，"没配模型"会掩盖真正的
//! 装载问题（上一轮排查 `tools=denied` 就是被这个掩盖过一次）。
//! 于是测试直接走 `load_components`——`minimal_agent` 内部用的也是它。

use std::path::{Path, PathBuf};
use std::sync::Arc;

use wpa_engine::config::AppConfig;
use wpa_engine::minimal::load_components;
use wpa_engine::wasm_services::component_services;
use wpa_engine::wasm_services::{ExecPolicy, HttpPolicy};

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../wasm-host/tests/fixtures")
        .canonicalize()
        .expect("夹具目录应存在")
}

fn scratch(tag: &str) -> PathBuf {
    let base = std::env::var("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target"));
    let dir = base.join("test-tmp").join(format!("components-{tag}"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("建临时目录");
    dir
}

/// 把指定组件拷进一个干净目录：避免夹具里的 full/guard 混进来影响断言。
///
/// 夹具是直接 `cargo build --target wasm32-wasip2` 的产物，**不带清单**；
/// 这里用宿主自己的 `attach_manifest` 补上——与打包工具走同一条路径，
/// 顺带证明"外部产物 + 补清单"是可行链路。
fn stage(dir: &Path, names: &[&str]) {
    for n in names {
        let bytes = std::fs::read(fixtures().join(n)).expect("读夹具");
        let json = match *n {
            "plan.wasm" => PLAN_MANIFEST.to_string(),
            "todo.wasm" => TODO_MANIFEST.to_string(),
            "full.wasm" => full_manifest(),
            other => panic!("没有为 {other} 准备清单"),
        };
        let m: wasm_host::PluginManifest = serde_json::from_str(&json).expect("清单 JSON");
        let out = wasm_host::attach_manifest(&bytes, &m).expect("补清单");
        std::fs::write(dir.join(n), out).expect("写组件");
    }
}

const PLAN_MANIFEST: &str = r#"{"id":"core.plan","name":"任务计划","version":"0.1.0",
 "abi":"wpa@1.0.0","sandbox":"standard","description":"任务 DAG","capabilities":[],
 "depends-on":[],"phases":[],"hook-priority":6}"#;

const TODO_MANIFEST: &str = r#"{"id":"core.todo","name":"待办清单","version":"0.1.0",
 "abi":"wpa@1.0.0","sandbox":"standard","description":"跨回合待办","capabilities":[],
 "depends-on":[],"phases":[],"hook-priority":5}"#;

/// full 夹具的 abi 必须等于宿主当前版本：写死会在升 minor 时静默失效。
fn full_manifest() -> String {
    format!(
        r#"{{"id":"core.full","name":"全套能力","version":"0.1.0",
 "abi":"{}","sandbox":"full","description":"全套能力探针","capabilities":[],
 "depends-on":[],"phases":[],"hook-priority":1}}"#,
        wpa_engine::ABI_VERSION
    )
}

fn cfg_for(dir: &Path, kv: &Path) -> AppConfig {
    let mut cfg = AppConfig::default();
    cfg.components.dir = Some(dir.display().to_string());
    cfg.components.kv_dir = Some(kv.display().to_string());
    cfg
}

#[test]
fn loads_real_components_and_exposes_their_tools() {
    let dir = scratch("load");
    stage(&dir, &["plan.wasm", "todo.wasm"]);
    let cfg = cfg_for(&dir, &dir.join("kv"));

    let c = load_components(&cfg, Arc::new(wpa_core::ToolRegistry::new()), None, false)
        .expect("装配不应失败")
        .expect("目录存在且已启用，必须返回装配结果");

    let ids: Vec<&str> = c.loaded.iter().map(|x| x.id.as_str()).collect();
    assert_eq!(ids, vec!["core.plan", "core.todo"], "两个组件都应装载；warnings={:?}", c.warnings);

    let all: Vec<&str> = c.loaded.iter().flat_map(|x| x.tools.iter().map(String::as_str)).collect();
    for want in ["plan.create", "plan.update", "plan.view", "todo"] {
        assert!(all.contains(&want), "工具面缺 {want}：{all:?}");
    }
    assert_eq!(c.tool_count(), all.len());
}

#[test]
fn default_policies_deny_everything_even_though_components_load() {
    // 默认配置的全部白名单都是空的：组件"装得上"但"出不去"。
    // 这条断言就是 NoServices 时代的行为，换成真实提供者后必须一模一样。
    let dir = scratch("deny");
    stage(&dir, &["plan.wasm"]);
    let cfg = cfg_for(&dir, &dir.join("kv"));
    assert!(cfg.components.http_hosts.is_empty());
    assert!(cfg.components.exec_programs.is_empty());
    assert!(cfg.components.invoke_allow.is_empty());

    let c = load_components(&cfg, Arc::new(wpa_core::ToolRegistry::new()), None, false)
        .unwrap()
        .unwrap();
    let joined = c.warnings.join("\n");
    assert!(joined.contains("http 能力对所有组件都是拒绝的"), "{joined}");
    assert!(joined.contains("process 能力对所有组件都是拒绝的"), "{joined}");
    assert!(joined.contains("tools.invoke 对组件是拒绝的"), "{joined}");
    // 文件根**不再**是空的：装配层无条件授权 `<data>/{memory,knowledge,skills}`
    // 这三个组件数据区（宿主既然给组件预置了 `app.data`，就必须让它写进去，
    // 否则 core.memory 在默认配置下必然失败）。
    // 但工作区没给——`workspace_root = None` 时文件工具仍然全拒。
    assert!(
        !joined.contains("组件文件访问根为空"),
        "组件数据区应当默认授权：{joined}"
    );
}

#[test]
fn policy_defaults_are_deny_not_allow() {
    // 装配层的策略默认值：空白名单 + 只读方法。防止有人把默认值改成"全开"。
    let http = HttpPolicy::default();
    assert!(http.hosts.is_empty());
    assert!(!http.follow_redirects);
    assert!(!http.allow_private);
    let exec = ExecPolicy::default();
    assert!(exec.programs.is_empty());
    assert!(exec.env_clear);
    assert!(component_services(
        Arc::new(wpa_core::ToolRegistry::new()),
        Default::default(),
        http,
        exec
    )
    .is_ok());
}

#[test]
fn disabled_or_missing_dir_is_not_an_error() {
    let dir = scratch("off");
    stage(&dir, &["plan.wasm"]);

    let mut cfg = cfg_for(&dir, &dir.join("kv"));
    cfg.components.enabled = false;
    assert!(
        load_components(&cfg, Arc::new(wpa_core::ToolRegistry::new()), None, false)
            .unwrap()
            .is_none(),
        "关掉组件后不得装载"
    );

    let mut cfg = cfg_for(&dir.join("nope"), &dir.join("kv"));
    cfg.components.enabled = true;
    assert!(
        load_components(&cfg, Arc::new(wpa_core::ToolRegistry::new()), None, false)
            .unwrap()
            .is_none(),
        "目录不存在时按「没有组件」处理，不是错误"
    );
}

#[test]
fn a_broken_wasm_is_skipped_and_the_rest_still_load() {
    let dir = scratch("broken");
    stage(&dir, &["plan.wasm"]);
    std::fs::write(dir.join("bad.wasm"), b"not a component at all").expect("写坏文件");

    let cfg = cfg_for(&dir, &dir.join("kv"));
    let c = load_components(&cfg, Arc::new(wpa_core::ToolRegistry::new()), None, false)
        .expect("坏组件不应让装配失败")
        .expect("还有好组件");

    assert_eq!(c.loaded.len(), 1, "坏文件应被跳过，好组件照常装载");
    assert_eq!(c.loaded[0].id, "core.plan");
    assert!(
        c.warnings.iter().any(|w| w.contains("bad.wasm")),
        "跳过原因必须留痕：{:?}",
        c.warnings
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn kv_lands_in_the_configured_dir() {
    // 组件状态必须落在配置指定的目录：这是"重开进程还在"的前提。
    let dir = scratch("kv");
    stage(&dir, &["plan.wasm"]);
    let kv = dir.join("kv-out");
    let cfg = cfg_for(&dir, &kv);

    let c = load_components(&cfg, Arc::new(wpa_core::ToolRegistry::new()), None, false)
        .unwrap()
        .unwrap();
    let host = c.host.clone();
    // 组件拒绝"回合外写状态"（这是刻意的：状态必须归属某个回合）。
    // 真实路径上由 `ComponentTool::call` 从内核拿回合号，这里手填 1。
    host.begin_call(wasm_host::CallScope {
        turn: 1,
        session_id: "s".into(),
        workspace_root: Some(dir.clone()),
        scope: vec![],
        denylist: vec![],
        read_only: false,
    });

    // 组件工具的真实入口在阻塞线程上（`ComponentTool::call` 的 spawn_blocking）。
    let reply = tokio::task::spawn_blocking(move || {
        host.call(
            "core.plan",
            wasm_host::ComponentRequest {
                tool: "plan.create".into(),
                args: r#"{"tasks":[{"id":"s1","title":"先做这个"},{"id":"s2","title":"再做那个","deps":["s1"]}]}"#
                    .into(),
            },
        )
    })
    .await
    .expect("阻塞任务不应 panic")
    .expect("plan.create 应成功");
    assert!(reply.ok, "{}", reply.summary);

    let file = kv.join("core.plan.json");
    assert!(file.is_file(), "kv 应落在 {}：{:?}", file.display(), std::fs::read_dir(&kv).map(|d| d.flatten().map(|e| e.path()).collect::<Vec<_>>()));
    let body = std::fs::read_to_string(&file).unwrap();
    assert!(body.contains("s1"), "落盘内容应含计划条目：{body}");
}
