//! 组件组：**真组件**的聚合、启停与工具调用。
//!
//! 与 `components_wiring.rs` 的分工：那边证明"配置 → 装载 → 工具面"，
//! 这里证明"组"这一层——旧 dll 插件树里的组卡片/组开关，在 wasm 侧等价物是
//! 什么形状、关掉一个组之后成员是不是真的进不来、以及工具是不是真能跑。
//!
//! 用的就是仓库里 `components/file.tools.wasm`：它是 `cargo build --target
//! wasm32-wasip2` 的裸产物 + `wpa-cli pack` 烧的清单，与产品链路完全一致。
//! 不在测试里重编 wasm——那会让 `cargo test` 依赖工具链里装着 wasm target。

use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::json;
use wpa_api::ToolCtx;
use wpa_core::ToolRegistry;
use wpa_engine::components::UNASSIGNED_GROUP;
use wpa_engine::config::AppConfig;
use wpa_engine::minimal::load_components;

fn project_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .expect("项目根应存在")
}

fn component_dir() -> PathBuf {
    let d = project_root().join("components");
    assert!(
        d.join("file.tools.wasm").is_file(),
        "缺少 components/file.tools.wasm —— 先跑 components-src/file-tools 的 build + wpa-cli pack"
    );
    d
}

/// 只含 `file.tools.wasm` 的隔离目录。
///
/// **不能**直接指向仓库 `components/`：那里每新增一个组件产物就会变多，
/// 而本文件关心的是"组"这一层（聚合/启停/调用），不是"仓库里现在有几个组件"。
/// 以前这里指向仓库目录并把数量写成 1，结果加一个组件就红一片。
///
/// 只建一次（`OnceLock`）：同进程内多个 `#[test]` 并行跑，各自"先删再建"
/// 会互相踩——A 刚拷完，B 把它删了。目录内容只读，共享是安全的。
fn isolated_dir() -> PathBuf {
    static DIR: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    DIR.get_or_init(|| {
        let src = component_dir();
        let base = std::env::var("CARGO_TARGET_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|_| project_root().join("target"));
        let dir = base.join("test-tmp/components-file-only");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("建隔离组件目录");
        std::fs::copy(src.join("file.tools.wasm"), dir.join("file.tools.wasm"))
            .expect("拷贝 file.tools.wasm");
        // 宿主文件策略拒含 `..` 的路径，这里必须规范化。
        dir.canonicalize().expect("规范化隔离组件目录")
    })
    .clone()
}

/// 只指向组件目录，其余装配参数取默认值（零能力姿态）。
fn cfg_with(dir: &Path) -> AppConfig {
    let mut cfg = AppConfig::default();
    cfg.components.enabled = true;
    cfg.components.dir = Some(dir.display().to_string());
    cfg.components.kv_dir = Some(
        std::env::var("CARGO_TARGET_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|_| project_root().join("target"))
            .join("test-tmp/kv-groups")
            .display()
            .to_string(),
    );
    cfg
}

fn load(cfg: &AppConfig) -> wpa_engine::Components {
    let registry = Arc::new(ToolRegistry::new());
    load_components(cfg, registry, None, false)
        .expect("装配不应报错")
        .expect("组件目录存在时应返回 Some")
}

#[test]
fn group_is_aggregated_from_member_manifests() {
    let c = load(&cfg_with(&isolated_dir()));

    assert_eq!(c.loaded.len(), 1, "组件目录里只有一个真组件");
    assert_eq!(c.loaded[0].id, "file.tools");
    assert_eq!(c.loaded[0].tools.len(), 3);

    let g = c.groups.get("file").expect("应聚合出 file 组");
    assert_eq!(g.name, "文件");
    assert_eq!(g.priority, 10);
    assert!(g.enabled, "未写 default-enabled 时缺省启用");
    assert_eq!(g.members.len(), 1);
    assert_eq!(g.members[0].id, "file.tools");
    assert_eq!(
        g.members[0].tools,
        vec![
            "file.path_info".to_string(),
            "file.text_upper".to_string(),
            "file.demo".to_string()
        ],
        "成员工具名要在装载后回填"
    );
    assert_eq!(g.tool_count(), 3);
    assert!(c.groups.get(UNASSIGNED_GROUP).is_none(), "不该有未分配组");
}

#[test]
fn disabling_the_group_keeps_member_out_of_the_registry() {
    let dir = isolated_dir();
    let mut cfg = cfg_with(&dir);
    cfg.components.disabled_groups = vec!["file".into()];

    let c = load(&cfg);
    assert!(c.loaded.is_empty(), "组被关 ⇒ 成员不装载");
    // 组仍在视图里（UI 要能显示"装了什么、哪些关了"），只是 enabled=false。
    let g = c.groups.get("file").expect("关掉的组也要能看见");
    assert!(!g.enabled);
    assert_eq!(g.members.len(), 1, "成员关系不因关闭而消失");
    assert!(g.members[0].tools.is_empty(), "没装载就读不到工具面");
    assert!(
        c.warnings.iter().any(|w| w.contains("全部被关闭")),
        "全关时要有明确提示：{:?}",
        c.warnings
    );
}

#[test]
fn unknown_group_in_disabled_list_is_harmless() {
    let mut cfg = cfg_with(&isolated_dir());
    cfg.components.disabled_groups = vec!["不存在的组".into()];
    let c = load(&cfg);
    assert!(
        c.loaded.len() == 1,
        "禁用清单里写了个不存在的组，不该让正常组连带失效"
    );
}

/// 真调用：证明组件不只是"装载成功"，参数能进去、结果能出来。
///
/// 走 `ComponentHost::call` 而不是 `ComponentTool::call`，是为了不依赖 tokio
/// 运行时——工具适配层的 async 外壳在 `component_backflow.rs` 里已覆盖。
#[test]
fn real_component_tool_actually_runs() {
    let c = load(&cfg_with(&isolated_dir()));

    let out = c
        .host
        .call(
            "file.tools",
            wasm_host::ComponentRequest {
                tool: "file.path_info".into(),
                args: json!({"path": r"D:\work\notes\a.tar.gz"}).to_string(),
            },
        )
        .expect("调用应成功");

    assert!(out.ok, "{}", out.summary);
    assert!(out.summary.contains("a.tar.gz"), "摘要：{}", out.summary);
    assert!(out.summary.contains("目录 D:/work/notes"), "摘要：{}", out.summary);
    assert!(out.summary.contains("扩展名 gz"), "摘要：{}", out.summary);

    // 大写工具：验证非 ASCII 原样保留 + ASCII 转大写。
    let up = c
        .host
        .call(
            "file.tools",
            wasm_host::ComponentRequest {
                tool: "file.text_upper".into(),
                args: json!({"text": "abc中文"}).to_string(),
            },
        )
        .expect("调用应成功");
    assert_eq!(up.summary, "ABC中文");

    // 缺必填参数：必须是结构化错误，不能静默返回空串。
    let bad = c.host.call(
        "file.tools",
        wasm_host::ComponentRequest {
            tool: "file.path_info".into(),
            args: "{}".into(),
        },
    );
    assert!(bad.is_err(), "缺 path 应报错，而不是返回空结构");
}

/// 风险档来自组成员声明：装配层据此决定要不要审批。
#[test]
fn member_risk_comes_from_group_declaration() {
    let c = load(&cfg_with(&isolated_dir()));
    assert_eq!(c.loaded[0].risk, "low", "打包时写的 --risk low 要落到视图里");
}

/// `ToolCtx` 是内核填的；组件拿不到也伪造不了工作区根。
/// 这条守着"组件不能自己声明权限"这条边界。
#[test]
fn component_registry_is_isolated_from_caller_ctx() {
    let c = load(&cfg_with(&isolated_dir()));
    let _ = ToolCtx::new("s");
    // 组件的 base world 里根本没有 `session` import，所以它读不到 ctx。
    // 这里用"能装载并调用"反证：如果它试图 import session，空 linker 会实例化失败。
    let out = c.host.call(
        "file.tools",
        wasm_host::ComponentRequest {
            tool: "file.demo".into(),
            args: json!({"input": "hi"}).to_string(),
        },
    );
    assert!(out.expect("应能调用").ok);
}
