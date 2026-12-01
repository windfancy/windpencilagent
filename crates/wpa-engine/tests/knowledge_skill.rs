//! 知识库 / 技能两个组件的真实链路：**装 wasm → 调工具 → 看提示词注入**。
//!
//! 用仓库里 `components/*.wasm` 的产物，不是 mock：这两个组件的价值全在
//! "能不能读到磁盘上的真实文件"，用假实现测等于没测。
//!
//! 覆盖的是三条容易静默失败的路径：
//! 1. `app.data` 预置没送到组件 → 组件不知道该读哪个目录；
//! 2. `[components].fs_roots` 没配 → 组件读文件被拒（要报得清楚，不能"读到空库"）；
//! 3. 提示词注入没接上 → 工具在、但模型不知道有技能/知识库。

use std::path::{Path, PathBuf};
use std::sync::Arc;

use wpa_engine::config::AppConfig;
use wpa_engine::minimal::load_components;
use wasm_host::{ComponentHost, ComponentRequest};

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
    let dir = base.join("test-tmp").join(format!("knowledge-skill-{tag}"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("建临时目录");
    // 必须规范化：宿主文件策略直接拒绝任何含 `..` 的路径（防目录穿越），
    // 而 `CARGO_MANIFEST_DIR/../../target` 恰好带 `..`。
    dir.canonicalize().expect("规范化临时目录")
}

fn write(path: &Path, text: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

/// 造一个"装了应用"的目录：components/ + data/knowledge + data/skills。
///
/// `with_roots=false` 模拟"用户没配 fs_roots"——组件必须**报错**而不是返回空结果。
fn app(tag: &str, with_roots: bool) -> AppConfig {
    let root = scratch(tag);
    let comps = root.join("components");
    std::fs::create_dir_all(&comps).unwrap();
    for name in ["knowledge.tools.wasm", "skill.tools.wasm"] {
        let from = repo_components().join(name);
        std::fs::copy(&from, comps.join(name))
            .unwrap_or_else(|e| panic!("拷贝 {} 失败：{e}（先跑 wpa-cli pack 生成产物）", from.display()));
    }

    let data = root.join("data");
    write(
        &data.join("knowledge/demo/knowledge.md"),
        "# 攻击面速查\n\n## SMB 空会话枚举\n空会话可列出共享与用户。\n适用于匿名访问未关闭的主机。\n\n## Log4Shell\nCVE-2021-44228：Log4j2 JNDI 注入，可 RCE。\n",
    );
    write(
        &data.join("knowledge/demo/learn.jsonl"),
        "{\"id\":\"exp-00001\",\"title\":\"445 端口经验\",\"body\":\"对 445 开放的主机优先试空会话\"}\n",
    );
    write(
        &data.join("skills/pdf/SKILL.md"),
        "---\nname: pdf\ntrigger: 需要读写 PDF 时\n---\n第一步：用 pdftotext 抽文本。\n第二步：按页处理。\n",
    );
    // 单文件式 + 无 front-matter：名字取文件名，触发场景取正文首行。
    write(
        &data.join("skills/quick.md"),
        "# 快速复盘\n每次线上变更后写三行复盘。\n",
    );

    let mut cfg = AppConfig::default();
    cfg.components.enabled = true;
    cfg.components.dir = Some(comps.display().to_string());
    // 数据目录绝对化：测试进程的 app_root 是 target/debug/deps，
    // 相对路径会落到那里去，与本用例造的数据无关。
    cfg.run.data_dir = Some(data.display().to_string());
    if with_roots {
        cfg.components.fs_roots = vec![
            data.join("knowledge").display().to_string(),
            data.join("skills").display().to_string(),
        ];
    }
    cfg
}

fn host_of(cfg: &AppConfig) -> Arc<ComponentHost> {
    let registry = Arc::new(wpa_core::ToolRegistry::new());
    let c = load_components(cfg, registry, None, false)
        .expect("装载组件")
        .expect("组件目录应存在");
    assert!(
        !c.loaded.is_empty(),
        "一个组件都没装起来，装载告警：{:?}",
        c.warnings
    );
    c.host
}

fn call(host: &ComponentHost, id: &str, tool: &str, args: &str) -> Result<String, String> {
    let r = host
        .call(
            id,
            ComponentRequest {
                tool: tool.to_string(),
                args: args.to_string(),
            },
        )
        .map_err(|e| e.to_string())?;
    assert!(r.ok, "{tool} 返回 not-ok：{}", r.summary);
    Ok(r.summary)
}

#[test]
fn knowledge_search_hits_markdown_and_learn_entries() {
    let host = host_of(&app("search", true));

    // 正文关键词
    let s = call(&host, "knowledge.tools", "kb.search", r#"{"query":"smb"}"#).unwrap();
    assert!(s.contains("SMB 空会话枚举"), "{s}");

    // 条目名精确命中
    let s = call(&host, "knowledge.tools", "kb.search", r#"{"query":"log4shell"}"#).unwrap();
    assert!(s.contains("Log4Shell") && s.contains("CVE-2021-44228"), "{s}");

    // learn.jsonl 的条目与手写条目同场检索
    let s = call(&host, "knowledge.tools", "kb.search", r#"{"query":"exp-00001"}"#).unwrap();
    assert!(s.contains("445 端口经验"), "{s}");

    // 查不到时要说"没查到"，而不是给一条无关条目凑数
    let s = call(
        &host,
        "knowledge.tools",
        "kb.search",
        r#"{"query":"完全不存在的关键词xyz"}"#,
    )
    .unwrap();
    assert!(s.contains("没有匹配"), "{s}");
}

#[test]
fn knowledge_list_reports_bases_and_counts() {
    let host = host_of(&app("list", true));
    let s = call(&host, "knowledge.tools", "kb.list", "{}").unwrap();
    // 2 条手写 + 1 条学习沉淀
    assert!(s.contains("demo（3 条）"), "{s}");
}

#[test]
fn skill_load_returns_body_without_front_matter() {
    let host = host_of(&app("skill", true));

    let s = call(&host, "skill.tools", "skill.load", r#"{"name":"pdf"}"#).unwrap();
    assert!(s.contains("pdftotext"), "正文应回传：{s}");
    assert!(!s.contains("trigger:"), "front-matter 不该漏进正文：{s}");
    assert!(!s.contains("name: pdf"), "front-matter 不该漏进正文：{s}");

    // 单文件式 + 无 front-matter：名字与触发场景都要能推出来
    let s = call(&host, "skill.tools", "skill.load", r#"{"name":"quick"}"#).unwrap();
    assert!(s.contains("三行复盘"), "{s}");
    assert!(s.contains("快速复盘"), "触发场景取正文首行：{s}");

    // 名字写错要列出可选项，否则模型只能反复猜
    let err = host
        .call(
            "skill.tools",
            ComponentRequest {
                tool: "skill.load".into(),
                args: r#"{"name":"不存在"}"#.into(),
            },
        )
        .unwrap_err()
        .to_string();
    assert!(err.contains("pdf") && err.contains("quick"), "{err}");
}

#[test]
fn components_inject_prompt_sections() {
    let host = host_of(&app("prompt", true));
    let sections = host.prompt_sections();

    let skill = sections
        .iter()
        .find(|s| s.title == "可用技能")
        .unwrap_or_else(|| panic!("应有技能目录段：{sections:?}"));
    assert!(skill.body.contains("pdf"), "{}", skill.body);
    assert!(skill.body.contains("quick"), "{}", skill.body);
    assert!(skill.body.contains("skill.load"), "要告诉模型怎么取正文");

    let kb = sections
        .iter()
        .find(|s| s.title == "知识库")
        .unwrap_or_else(|| panic!("应有知识库段：{sections:?}"));
    assert!(kb.body.contains("demo（3 条）"), "{}", kb.body);
    assert!(kb.body.contains("kb.search"), "{}", kb.body);

    // 技能目录排在知识库之前：order 30 < 40，且排序由宿主统一做。
    let i_skill = sections.iter().position(|s| s.title == "可用技能").unwrap();
    let i_kb = sections.iter().position(|s| s.title == "知识库").unwrap();
    assert!(i_skill < i_kb, "order 未生效：{sections:?}");
}

#[test]
fn without_fs_roots_file_access_is_denied_loudly() {
    let host = host_of(&app("denied", false));
    let err = host
        .call(
            "knowledge.tools",
            ComponentRequest {
                tool: "kb.search".into(),
                args: r#"{"query":"smb"}"#.into(),
            },
        )
        .unwrap_err()
        .to_string();
    // 关键不是"失败"，而是**失败原因可读**：用户得知道是 fs_roots 没配。
    // 两种拒绝文案都算合格：能力没授予（未授予 …）、授权根为空（未配置授权根）。
    assert!(
        err.contains("未授予") || err.contains("授权根"),
        "应给出权限原因：{err}"
    );

    // 读不到就不该注入提示词：写着"有知识库"却调不动，模型会反复尝试。
    let sections = host.prompt_sections();
    assert!(
        sections.iter().all(|s| s.title != "知识库"),
        "读不到知识库时不该注入目录段：{sections:?}"
    );
}

#[test]
fn groups_are_registered_for_both_components() {
    let cfg = app("groups", true);
    let registry = Arc::new(wpa_core::ToolRegistry::new());
    let c = load_components(&cfg, registry, None, false).unwrap().unwrap();
    let names: Vec<&str> = c.groups.views().iter().map(|g| g.id.as_str()).collect();
    assert!(names.contains(&"knowledge"), "{names:?}");
    assert!(names.contains(&"skill"), "{names:?}");
    assert_eq!(c.loaded.len(), 2, "两个组件都要装起来");
    assert_eq!(c.tool_count(), 4, "2+2 个工具");
}
