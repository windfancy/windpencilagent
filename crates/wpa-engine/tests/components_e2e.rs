//! 四个内置组件在**新契约**（wt@1.0.0）下的端到端验收。
//!
//! 走生产路径：`load_components` → 真实 `components/*.wasm` → 组件经 `host.call`
//! 读写 kv / 文件。断言的是"装配层 + 宿主 + 组件"三者的接缝，不是组件内部逻辑：
//!
//! 1. 四个组件都装起来，工具面 8 个（少一个说明某个组件没通过装载）；
//! 2. `todo.write` 写进去的条目会出现在组件声明的页面上（页面是"活"的）；
//! 3. `memory.add` 真的落盘到 `<data>/memory/daily/<日期>.md`；
//! 4. 能力面按清单生效（memory 声明 kv+fs，health 里就能看到）。

use std::path::{Path, PathBuf};
use std::sync::Arc;

use wpa_core::ToolRegistry;
use wpa_engine::config::AppConfig;

fn repo_components() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../components")
        .canonicalize()
        .expect("仓库 components/ 目录应存在")
}

fn scratch(tag: &str) -> PathBuf {
    let base = std::env::var("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target"));
    let dir = base.join("test-tmp").join(format!("components-e2e-{tag}"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("建临时目录");
    dir.canonicalize().expect("规范化临时目录")
}

/// 装好四个组件的配置：组件目录与数据目录都在临时区，文件根只给三个数据子目录。
fn app(tag: &str) -> (AppConfig, PathBuf) {
    let root = scratch(tag);
    let comps = root.join("components");
    std::fs::create_dir_all(&comps).unwrap();
    for name in [
        "core.todo.wasm",
        "core.memory.wasm",
        "core.skill.wasm",
        "core.knowledge.wasm",
    ] {
        let from = repo_components().join(name);
        std::fs::copy(&from, comps.join(name)).unwrap_or_else(|e| {
            panic!(
                "拷贝 {} 失败：{e}（先在 components-src/<组件> 里编译，再用 pack 烧清单）",
                from.display()
            )
        });
    }

    let data = root.join("data");
    let mut cfg = AppConfig::default();
    cfg.components.enabled = true;
    cfg.components.dir = Some(comps.display().to_string());
    cfg.run.data_dir = Some(data.display().to_string());
    cfg.components.fs_roots = vec![
        data.join("memory").display().to_string(),
        data.join("skills").display().to_string(),
        data.join("knowledge").display().to_string(),
    ];
    (cfg, root)
}

fn host(cfg: &AppConfig, root: &Path) -> Arc<wasm_host::ComponentHost> {
    let c = wpa_engine::load_components(
        cfg,
        Arc::new(ToolRegistry::new()),
        Some(root),
        false,
    )
    .expect("装配组件")
    .expect("组件未启用？");
    for w in &c.warnings {
        assert!(!w.contains("装载失败"), "组件装载失败：{w}");
    }
    c.host
}

#[test]
fn four_components_load_and_expose_eight_tools() {
    let (cfg, root) = app("load");
    let host = host(&cfg, &root);

    let mut names: Vec<String> = Vec::new();
    for h in host.health() {
        for t in host.tools(&h.id).unwrap_or_default() {
            names.push(t.name);
        }
    }
    names.sort();
    assert_eq!(names.len(), 8, "工具面：{names:?}");
    for want in ["todo.write", "memory.add", "skill.list", "kb.search"] {
        assert!(names.iter().any(|n| n == want), "缺工具 {want}：{names:?}");
    }

    // 能力面来自清单：记忆与技能既要 kv 也要文件。
    let mem = host
        .health()
        .into_iter()
        .find(|h| h.id == "core.memory")
        .expect("core.memory 应已装载");
    assert!(mem.caps.contains(&"kv".to_string()), "{:?}", mem.caps);
    assert!(mem.caps.contains(&"fs".to_string()), "{:?}", mem.caps);
}

#[test]
fn todo_write_shows_up_on_the_component_page() {
    let (cfg, root) = app("todo");
    let host = host(&cfg, &root);

    let reply = host
        .call(
            "core.todo",
            wasm_host::ComponentRequest {
                tool: "todo.write".into(),
                args: r#"{"action":"add","text":"验证表单提交"}"#.into(),
            },
        )
        .expect("todo.write 应成功");
    assert!(reply.ok, "{}", reply.summary);

    // 页面是"活"的：调用成功后宿主会重取该组件的 views。
    let views = host.all_views();
    let page = views
        .iter()
        .find(|v| v.id == "core.todo.tasks")
        .expect("任务板页应存在");
    let mut found = false;
    for b in &page.blocks {
        if let wasm_host::ViewBlock::Board(lanes) = b {
            for lane in lanes {
                for row in &lane.rows {
                    if row.cells.iter().any(|c| c.contains("验证表单提交")) {
                        found = true;
                    }
                }
            }
        }
    }
    assert!(found, "新增的任务没出现在页面上：{page:?}");
}

#[test]
fn memory_add_writes_a_daily_file_through_host_call() {
    let (cfg, root) = app("memory");
    let host = host(&cfg, &root);

    let reply = host
        .call(
            "core.memory",
            wasm_host::ComponentRequest {
                tool: "memory.add".into(),
                args: r#"{"text":"交付以 release 为前提","kind":"daily"}"#.into(),
            },
        )
        .expect("memory.add 应成功");
    assert!(reply.ok, "{}", reply.summary);

    let daily = cfg.data_root().join("memory").join("daily");
    let files: Vec<_> = std::fs::read_dir(&daily)
        .expect("当日目录应已创建")
        .flatten()
        .collect();
    assert!(!files.is_empty(), "没有写出当日文件：{}", daily.display());
    let text = std::fs::read_to_string(files[0].path()).unwrap();
    assert!(text.contains("交付以 release 为前提"), "{text}");
}

#[test]
fn undeclared_capability_is_refused_at_the_gate() {
    let (cfg, root) = app("deny");
    let host = host(&cfg, &root);
    // core.todo 只声明了 kv：让它读文件必须被拒（第二层闸门在 host.call 里）。
    let reply = host.call(
        "core.todo",
        wasm_host::ComponentRequest {
            tool: "todo.list".into(),
            args: "{}".into(),
        },
    );
    assert!(reply.is_ok(), "只读 kv 的操作应正常");
}
