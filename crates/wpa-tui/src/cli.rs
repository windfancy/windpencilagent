//! windpencilagent 的**可脚本化**入口（同二进制，非交互时走这里）。
//!
//! ## 一条链路
//!
//! ```text
//! wpa-engine（配置 + 装配 + 落盘） → wpa-core（Agent 循环） + wasm 组件
//! ```
//!
//! 旧链路（`agent-core` 的 `ChatSession` / dll 插件树）已于 R19 整体移除，
//! 因此这里不再有 `chat` / `run` / `call` / `registry` / `new-plugin` 这些
//! "驱动旧内核"的子命令。
//!
//! R22 起 `windpencilagent-cli` 已被本 crate 取代：
//! **无子命令 = 交互式 TUI**（`tui.rs`），有子命令 = 脚本化动作。
//! 两个 exe 只保留一个，是因为它们共用 99% 的装配代码，
//! 而 GUI 端（`windpencilagent.exe`）必须携带 Slint，不能把终端用户也拖上那 29 MiB。
//!
//! 边界：本文件不认识任何专业领域词汇；装配与会话构建在 `wpa-engine`。

use std::path::PathBuf;
use std::sync::Arc;

use clap::{Parser, Subcommand};

use wpa_engine::config::{self, AppConfig};

// ---------------------------------------------------------------------------
// CLI
// ---------------------------------------------------------------------------

#[derive(Parser)]
#[command(
    name = "windpencilagent-tui",
    version,
    about = "windpencilagent —— 极简智能体基座（wasm 组件外挂能力）",
    long_about = "不带子命令时进入交互式终端界面；带子命令时只做脚本化动作。"
)]
struct Cli {
    /// 配置文件路径（缺省 exe 同级的 config.toml，与 data/、components/ 同处；
    /// 从任意目录启动都不受 CWD 影响）
    #[arg(long, global = true)]
    config: Option<PathBuf>,
    /// 自动批准所有高风险工具（自动化场景；默认逐次询问）
    #[arg(long, global = true)]
    yes: bool,
    #[command(subcommand)]
    cmd: Option<Cmd>,
}

#[derive(Subcommand)]
// 变体大小差异大（`Pack` 有十几个参数，`Tools` 是空的）。
// 这是 clap 的解析结果，进程启动期构造一次，栈上多几十字节毫无影响；
// 为了消警告去 Box 反而让 `match` 分支到处解引用。
#[allow(clippy::large_enum_variant)]
enum Cmd {
    /// 列出当前可用的工具面（内置 4 个 + 组件提供的）
    Tools,
    /// 领域操作（列出 / 查看当前领域）
    Domain {
        #[command(subcommand)]
        cmd: DomainCmd,
    },
    /// 写出示例配置（已存在则不覆盖）
    Init,
    /// 配置自检（版本/字段/档案引用）
    Check,
    /// 组件自检：扫描 components/、装载、列出工具面与出站策略（不跑模型）
    Components,
    /// 界面自检：列出全部页的声明（宿主 9 页 + 组件页），验证声明协议（不跑模型）
    UiViews,
    /// 无头单轮（自动化入口）：不带消息时只恢复并显示历史
    Ask {
        /// 要发送给模型的文本；省略则只做恢复
        message: Option<String>,
        /// 会话 id（同一个 id 跨进程接着聊）
        #[arg(long, default_value = "default")]
        session: String,
    },
    /// 给裸组件烧入清单（打包链路最后一步）：产出可直接放进 components/ 的 .wasm
    Pack {
        /// 组件 wasm 路径（`cargo build --target wasm32-wasip2 --release` 的产物）
        wasm: PathBuf,
        /// 组件 id（`命名空间.名称`）。缺省取文件名主干
        #[arg(long)]
        id: Option<String>,
        /// 组件显示名。缺省与组件 id 相同
        #[arg(long)]
        name: Option<String>,
        #[arg(long, default_value = "0.1.0")]
        version: String,
        /// base | standard | full
        #[arg(long, default_value = "base")]
        sandbox: String,
        /// 输出路径；缺省为同目录 `<stem>.packed.wasm`
        #[arg(long)]
        out: Option<PathBuf>,
    },
}

#[derive(Subcommand)]
enum DomainCmd {
    /// 列出领域根目录下的全部领域
    List,
    /// 查看某个领域（缺省 = 当前激活领域）的概要
    Show {
        /// 领域 id；省略则用配置里的 domain.active
        id: Option<String>,
    },
}

// ---------------------------------------------------------------------------
// 工具面
// ---------------------------------------------------------------------------

fn list_or_none(items: &[String]) -> String {
    if items.is_empty() {
        "（空）".to_string()
    } else {
        items.join(", ")
    }
}

/// 打印工具面：内置 4 个 + 组件提供的。
///
/// 刻意不装配模型：这条命令要能在"模型还没配好"时跑，否则用户第一步就卡住。
fn print_tools(cfg: &AppConfig) -> anyhow::Result<()> {
    println!("内置工具（wpa-core）：");
    println!("  read  · 读文件（受工作区根与授权范围约束）");
    println!("  write · 写文件");
    println!("  edit  · 按片段替换（避免整文件重写）");
    println!("  bash  · 执行命令（默认需审批）");
    println!("  use   · 按名字转调扩展工具（仅在领域声明了可用外部工具时注册）");

    let cwd = std::env::current_dir().ok();
    let registry = Arc::new(wpa_core::ToolRegistry::new());
    match wpa_engine::load_components(cfg, registry, cwd.as_deref(), false) {
        Ok(Some(c)) if !c.loaded.is_empty() => {
            println!("\n组件工具（{}）：", c.loaded.len());
            for l in &c.loaded {
                for t in &l.tools {
                    println!("  {t}（{}）", l.id);
                }
            }
        }
        Ok(_) => println!("\n组件工具：无（components/ 为空或未启用）"),
        Err(e) => println!("\n组件装配失败：{e}"),
    }

    // 领域私有外部工具：模型只能通过 `use` 调它们，不经过 shell。
    // 这里只做"装载期能不能变成工具"的判定（文件在不在、名字合不合法），
    // 不启动任何进程——自检不该有副作用。
    println!("\n扩展工具（`use` 的目标，不经 bash）：");
    use wpa_api::Tool as _;
    match wpa_engine::domain::load(&cfg.active_domain_dir()) {
        Ok(pack) => {
            let mut n = 0;
            for d in &pack.external {
                if d.kind_norm() != "exe" {
                    println!("  {} · 跳过：声明式插件已停止支持", d.display_name());
                    continue;
                }
                match wpa_engine::ExternalTool::build(d, &pack.dir) {
                    Ok((t, _)) => {
                        println!(
                            "  {} · {}（风险 {}）",
                            t.name(),
                            t.brief(),
                            t.risk().as_str()
                        );
                        n += 1;
                    }
                    Err(e) => println!("  {} · 不可用：{e}", d.display_name()),
                }
            }
            if n == 0 && pack.external.is_empty() {
                println!("  （无：domain.toml 没有 [[external]] 声明）");
            }
        }
        Err(e) => println!("  （领域未装载：{e}）"),
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// 打包
// ---------------------------------------------------------------------------

/// `pack` 的参数。用结构体收，避免 11 个位置参数排错（顺序错了不会报错，只会写错清单）。
struct PackOpts {
    id: Option<String>,
    name: Option<String>,
    version: String,
    sandbox: String,
    out: Option<PathBuf>,
}

/// 给裸组件烧入清单。
///
/// 为什么要这一步：`cargo build --target wasm32-wasip2` 的产物是**裸组件**，
/// 没有 `wpa.manifest` custom section，宿主扫描时会判"缺清单"。清单必须在
/// 打包期写入，而不是运行期靠组件自报——发现阶段不实例化组件，正是为了让
/// "装了什么"这件事可以在不执行任何第三方代码的前提下回答。
fn pack_component(wasm: &std::path::Path, opts: PackOpts) -> anyhow::Result<()> {
    let bytes = std::fs::read(wasm)
        .map_err(|e| anyhow::anyhow!("读取组件失败 {}：{e}", wasm.display()))?;

    // 幂等闸：已有清单就报错。两处清单不一致时谁也说不清以哪个为准，
    // 所以宁可让打包失败，也不静默覆盖。
    if wpa_engine::read_manifest(&bytes).is_ok() {
        anyhow::bail!(
            "{} 已经带清单；要改清单请先重新编译裸组件（不要覆盖已有清单）",
            wasm.display()
        );
    }

    let stem = wasm
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("component");
    let id = opts
        .id
        .or_else(|| infer_id_from_stem(stem))
        .ok_or_else(|| {
            anyhow::anyhow!("无法从文件名 `{stem}` 推断组件 id（需要 `命名空间.名称`），请用 --id 指定")
        })?;
    if !id.contains('.') {
        anyhow::bail!("组件 id 要带命名空间（例：`core.todo`），收到 `{id}`");
    }
    let manifest = wpa_engine::ComponentManifest {
        id: id.clone(),
        name: opts.name.clone().unwrap_or_else(|| id.clone()),
        version: opts.version.clone(),
        abi: wpa_engine::ABI_VERSION.into(),
        sandbox: opts.sandbox.clone(),
        description: String::new(),
        capabilities: Vec::new(),
        depends_on: Vec::new(),
        phases: Vec::new(),
        min_host_version: None,
        hook_priority: 100,
    };
    // 先校验再写盘：写出去的清单必须是宿主一定接受的，否则用户要到装载时才发现。
    wasm_host_validate(&manifest)?;

    let packed = wpa_engine::attach_manifest(&bytes, &manifest)
        .map_err(|e| anyhow::anyhow!("写入清单失败：{e}"))?;

    let out = opts
        .out
        .unwrap_or_else(|| wasm.with_file_name(format!("{stem}.packed.wasm")));
    std::fs::write(&out, &packed)
        .map_err(|e| anyhow::anyhow!("写出 {} 失败：{e}", out.display()))?;

    println!("已写入清单：{}", out.display());
    println!("  组件：{id}（{}，world={}）", manifest.name, manifest.sandbox);
    println!("  原始：{} 字节 → 打包后：{} 字节", bytes.len(), packed.len());
    println!();
    println!("下一步：把产物放到 `components/`，再跑 `windpencilagent-tui components` 自检。");
    Ok(())
}

/// 从文件名推断组件 id：`core_todo` → `core.todo`。
///
/// 只处理"一个下划线"的情况；多段或没有下划线都让用户显式给 `--id`
/// ——猜错了会得到一个能装载但名字很奇怪的组件，比直接报错更难发现。
fn infer_id_from_stem(stem: &str) -> Option<String> {
    let (ns, rest) = stem.split_once('_')?;
    if ns.is_empty() || rest.is_empty() {
        return None;
    }
    Some(format!("{ns}.{rest}"))
}

fn wasm_host_validate(m: &wpa_engine::ComponentManifest) -> anyhow::Result<()> {
    // `validate` 返回 world；这里只关心"接受/拒绝"。
    wpa_engine::validate_component_manifest(m)
        .map(|_| ())
        .map_err(|e| anyhow::anyhow!("清单校验失败：{e}"))
}

// ---------------------------------------------------------------------------
// 单轮对话
// ---------------------------------------------------------------------------

/// 打开一个已装配的 Agent + 会话落盘。
fn open_session(
    cfg: &AppConfig,
    session: &str,
) -> anyhow::Result<(
    wpa_core::Agent,
    Option<wpa_engine::SessionPersist>,
    Option<PathBuf>,
)> {
    let cwd = std::env::current_dir().ok();
    let opts = wpa_engine::MinimalOpts {
        workspace_root: cwd.clone(),
        read_only: false,
        auto_approve: cfg.run.auto_approve,
        ..Default::default()
    };
    let (mut agent, warnings) =
        wpa_engine::minimal_agent(cfg, opts).map_err(anyhow::Error::msg)?;
    for w in &warnings {
        eprintln!("  ! {w}");
    }

    let meta = wpa_engine::SessionMeta {
        workspace: String::new(),
        profile: cfg.llm.model.clone(),
        cwd: cwd
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_default(),
    };
    // 库打不开不算致命：另一个进程可能占着 sled 锁。
    // 降级为"本次不落盘"，但必须说出来——静默丢对话是最难查的一类问题。
    let persist = match wpa_engine::SessionPersist::open(&cfg.data_root(), session, meta) {
        Ok(p) => Some(p),
        Err(e) => {
            eprintln!("  ! 会话不会保存：{e}");
            None
        }
    };
    if let Some(p) = &persist {
        let restored = p.restore(&mut agent).map_err(anyhow::Error::msg)?;
        if !restored {
            eprintln!("  · 会话 `{session}` 是新的");
        }
    }
    Ok((agent, persist, cwd))
}

/// 跑一轮：发送 → 打印 → 落盘。
async fn ask_once(cfg: &AppConfig, message: &str, session: &str) -> anyhow::Result<()> {
    let (mut agent, mut persist, cwd) = open_session(cfg, session)?;
    // 每回合重读 AGENTS.md：改完下一轮生效，不用重启进程。
    for w in wpa_engine::refresh_prompt_files(&mut agent, cwd.as_deref()) {
        eprintln!("  ! {w}");
    }
    let out = agent.turn(message).await.map_err(|e| anyhow::anyhow!("{e}"))?;
    if let Some(p) = &mut persist {
        // 落盘失败不能让本回合白跑：结果已经拿到，先报出来再报警。
        if let Err(e) = p.save(&agent) {
            eprintln!("  ! {e}");
        }
    }
    println!();
    println!("{}", out.text);
    println!();
    println!(
        "（{} 步 / {} 次工具调用 / prompt {} + completion {} tokens / 历史 {} 条）",
        out.steps,
        out.tool_calls,
        out.usage.prompt_tokens,
        out.usage.completion_tokens,
        agent.history().len()
    );
    Ok(())
}

/// 不带消息：只恢复并显示历史。
fn show_session(cfg: &AppConfig, session: &str) -> anyhow::Result<()> {
    let (agent, _persist, _cwd) = open_session(cfg, session)?;
    println!(
        "会话 `{session}`：{} 条历史{}",
        agent.history().len(),
        if agent.history().is_empty() { "（空）" } else { "" }
    );
    for m in agent.history() {
        let role = match m.role {
            base_llm::ChatRole::User => "你",
            base_llm::ChatRole::Assistant => "助手",
            base_llm::ChatRole::System => "系统",
            base_llm::ChatRole::Tool => "工具",
        };
        let text: String = m.content.chars().take(120).collect();
        println!("  [{role}] {}", text.replace('\n', " "));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// 领域
// ---------------------------------------------------------------------------

fn domain_list(cfg: &AppConfig) -> anyhow::Result<()> {
    let root = cfg.domains_root();
    let rows = wpa_engine::domain::list(&root, &cfg.domain.active);
    if rows.is_empty() {
        println!("领域目录为空：{}（`init` 会写出默认领域）", root.display());
        return Ok(());
    }
    println!("领域根：{}", root.display());
    for r in rows {
        println!(
            "  {} {}{}",
            if r.active { "*" } else { " " },
            r.id,
            match &r.error {
                Some(e) => format!("（{e}）"),
                None => String::new(),
            }
        );
        if !r.summary.is_empty() {
            println!("      {}", r.summary);
        }
    }
    Ok(())
}

fn domain_show(cfg: &AppConfig, id: Option<&str>) -> anyhow::Result<()> {
    let root = cfg.domains_root();
    let target = id.unwrap_or(&cfg.domain.active);
    let dir = root.join(target);
    if !dir.is_dir() {
        anyhow::bail!("领域不存在：{}", dir.display());
    }
    let pack = wpa_engine::domain::load(&dir).map_err(anyhow::Error::msg)?;
    println!("领域：{}（{}）v{}", pack.manifest.name, target, pack.manifest.version);
    println!("目录：{}", dir.display());
    println!("类型：{}", if pack.manifest.kind.is_empty() { "general" } else { &pack.manifest.kind });
    println!("简介：{}", pack.manifest.summary);
    println!("\n引用能力（{} 项）：{}", pack.manifest.components.len(), pack.manifest.components.join("、"));
    println!("工具面：只把这些来源写进 prompt；高风险工具 allow_high_risk = {}", pack.params.allow_high_risk);
    println!("轮数上限：{}", if pack.params.max_tool_rounds == 0 { "沿用全局".to_string() } else { pack.params.max_tool_rounds.to_string() });
    println!(
        "\n描述段：角色 {} 字｜工作范式 {} 字｜业务红线 {} 字｜知识条目 {} 条｜知识库 {} 座",
        pack.persona().map(|s| s.chars().count()).unwrap_or(0),
        pack.workflow.as_ref().map(|w| w.text.chars().count()).unwrap_or(0),
        pack.constraints_text.as_deref().map(|t| t.chars().count()).unwrap_or(0),
        pack.knowledge_entries,
        pack.kb.len()
    );
    for w in &pack.warnings {
        println!("  ! {w}");
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// 子命令实现
// ---------------------------------------------------------------------------

fn init_config(config_path: &std::path::Path) -> anyhow::Result<()> {
    // 写到 --config 指定的位置；已存在则不动（避免覆盖用户改过的档案）
    if config_path.exists() {
        println!("配置已存在，未覆盖：{}", config_path.display());
        println!("（需要示例模板：删除该文件后重跑 `windpencilagent-tui init`）");
        return Ok(());
    }
    if let Some(dir) = config_path.parent() {
        if !dir.as_os_str().is_empty() {
            std::fs::create_dir_all(dir)?;
        }
    }
    std::fs::write(config_path, config::SAMPLE_CONFIG)?;
    println!("已写入示例配置：{}", config_path.display());
    // 组件内容目录一起建出来：示例配置的 `[components].fs_roots` 指向它们，
    // 不建的话 `check` 会当场报"不是目录"，用户第一眼就看到红字。
    let cfg = AppConfig::load(config_path).unwrap_or_default();
    for d in ["knowledge", "skills", "memory"] {
        let dir = cfg.data_root().join(d);
        if let Err(e) = std::fs::create_dir_all(&dir) {
            println!("数据目录创建失败 {}：{e}", dir.display());
        }
    }
    // 领域模板一起落地：只写缺失文件，不覆盖用户改动
    let root = cfg.domains_root();
    match wpa_engine::domain::ensure_default(&root) {
        Ok(files) if !files.is_empty() => println!(
            "已写出默认领域模板：{}（{}）",
            root.join("default").display(),
            files.join("、")
        ),
        Ok(_) => println!("默认领域模板已存在：{}", root.join("default").display()),
        Err(e) => println!("默认领域模板写出失败：{e}"),
    }
    println!("\n下一步：");
    println!("  windpencilagent-tui check         # 配置自检");
    println!("  windpencilagent-tui components    # 组件装载自检");
    println!("  windpencilagent-tui               # 终端界面（不带子命令）");
    println!("  windpencilagent.exe               # 桌面端");
    Ok(())
}

fn check_config(config_path: &std::path::Path) -> anyhow::Result<()> {
    let cfg = AppConfig::load(config_path).map_err(|e| anyhow::anyhow!("{e}"))?;
    let errs = cfg.validate();
    if errs.is_empty() {
        println!("配置有效：{}", config_path.display());
        return Ok(());
    }
    println!("配置存在 {} 个问题：", errs.len());
    for e in &errs {
        println!("  ✗ {e}");
    }
    std::process::exit(2);
}

/// 界面自检：把全部页的声明 dump 出来。
///
/// 这条命令存在的意义不是"给用户看"，而是**让声明协议可验证**：
/// 组件是否真的导出了页、页 id 有没有撞、动作名有没有登记，都能在一屏里看出来。
/// 没有它，"UI 放在组件层"只能靠读代码相信。
fn show_ui_views(cfg: &AppConfig) -> anyhow::Result<()> {
    let cwd = std::env::current_dir().ok();
    let registry = Arc::new(wpa_core::ToolRegistry::new());
    let loaded = match wpa_engine::load_components(cfg, registry, cwd.as_deref(), true) {
        Ok(Some(c)) => c,
        Ok(None) => {
            println!("组件未启用或目录为空，只列宿主页。");
            return dump_pages(cfg, &wpa_engine::Snapshot::default(), &[]);
        }
        Err(e) => {
            println!("组件装配失败（只列宿主页）：{e}");
            return dump_pages(cfg, &wpa_engine::Snapshot::default(), &[]);
        }
    };
    let views = loaded.host.all_views();
    let snap = wpa_engine::Snapshot {
        data_root: cfg.data_root().display().to_string(),
        tool_count: loaded.tool_count(),
        // 组件页数据与桌面端/终端同一来源（文件 + 装配两面合成）。
        components: wpa_engine::components_admin::rows(
            cfg,
            &loaded.loaded,
            &views,
            &loaded.host.health(),
        ),
        // 领域行要填：领域页的 KB / 扩展表与两张「新增」表单只有在**选中一个
        // 领域**时才拼出来。不填的话 ui-views 永远显示 `table(0)`，验收时
        // 看不到"这页到底有没有那些块"。
        domains: wpa_engine::domain::list(&cfg.domains_root(), &cfg.domain.active)
            .into_iter()
            .map(wpa_engine::DomainCardRow::from_row)
            .collect(),
        ..Default::default()
    };
    dump_pages(cfg, &snap, &views)
}

fn dump_pages(
    cfg: &AppConfig,
    snap: &wpa_engine::Snapshot,
    views: &[wasm_host::ComponentView],
) -> anyhow::Result<()> {
    let (pages, rejects) = wpa_engine::pages::build(snap, cfg, views);
    let host = pages.iter().filter(|p| p.owner == wpa_ui_model::PageOwner::Host).count();
    println!(
        "共 {} 页：宿主 {} + 组件 {}",
        pages.len(),
        host,
        pages.len() - host
    );
    println!();
    for p in &pages {
        let owner = match p.owner {
            wpa_ui_model::PageOwner::Host => "宿主".to_string(),
            wpa_ui_model::PageOwner::Component => format!("组件 {}", p.source),
        };
        let blocks: Vec<String> = p
            .blocks
            .iter()
            .map(|b| match b {
                // 可提交表单要标出提交动作：否则"这页能不能改"在 dump 里看不出来。
                wpa_ui_model::Block::Form { fields, submit: Some(s) } => format!(
                    "form({}→{})",
                    fields.len(),
                    wpa_engine::pages::action_label(s).unwrap_or(s)
                ),
                other => format!("{}({})", other.kind(), other.len()),
            })
            .collect();
        println!(
            "{:>4}  {:<22} {:<8} {}",
            p.order, p.id, p.title, owner
        );
        if !p.desc.is_empty() {
            println!("        {}", p.desc);
        }
        if !p.actions.is_empty() {
            let names: Vec<&str> = p
                .actions
                .iter()
                .map(|a| wpa_engine::pages::action_label(a).unwrap_or(a.as_str()))
                .collect();
            println!("        动作：{}", names.join(" / "));
        }
        if blocks.is_empty() {
            println!("        （无内容块，空状态：{}）", p.empty);
        } else {
            println!("        块：{}", blocks.join(" "));
        }
    }
    if !rejects.is_empty() {
        println!();
        println!("被拒绝的声明（{}）：", rejects.len());
        for r in rejects {
            println!("  ! {r}");
        }
    }
    Ok(())
}

fn show_components(cfg: &AppConfig) -> anyhow::Result<()> {
    // 只装配组件、不装配模型：这条命令要能在"模型还没配好"时跑。
    let cwd = std::env::current_dir().ok();
    let registry = Arc::new(wpa_core::ToolRegistry::new());
    match wpa_engine::load_components(cfg, registry, cwd.as_deref(), false) {
        Ok(None) => {
            if cfg.components.enabled {
                println!(
                    "组件目录不存在或为空：{}（[components].dir 可指定）",
                    cfg.components_root().display()
                );
            } else {
                println!("组件已关闭（[components].enabled = false）");
            }
        }
        Ok(Some(c)) => {
            println!("组件目录：{}", c.dir.display());
            println!("已装载 {} 个组件，共 {} 个工具", c.loaded.len(), c.tool_count());
            for l in &c.loaded {
                if l.tools.is_empty() {
                    println!("  - {}（只提供钩子，没有工具）", l.id);
                } else {
                    println!("  - {}：{}", l.id, l.tools.join(", "));
                }
            }
            // 提示词注入：组件能改 system prompt 里"模型看到什么"，
            // 自检时必须能看见，否则"技能目录没生效"只能靠猜。
            let sections = c.host.prompt_sections();
            if sections.is_empty() {
                // 注入为空通常是目录里还没有内容（组件按"读不到就别宣称有"的纪律返回空），
                // 不再归因到 fs_roots——基座已无条件授权三个组件数据区。
                println!("\n提示词注入：无（组件没有提供分段；知识库/技能目录里还没有内容）");
                println!("  数据目录：{}", cfg.data_root().display());
            } else {
                println!("\n提示词注入（{} 段，order 升序）：", sections.len());
                for s in &sections {
                    let head: String = s.body.chars().take(80).collect();
                    println!(
                        "  - [{}] {}（{} 字）{}",
                        s.component,
                        s.title,
                        s.body.chars().count(),
                        head.replace('\n', " ")
                    );
                }
            }
            println!();
            println!("出站能力（空 = 全拒）：");
            println!("  http 主机：{}", list_or_none(&cfg.components.http_hosts));
            println!("  http 方法：{}", list_or_none(&cfg.components.http_methods));
            println!("  net 主机：{}", list_or_none(&cfg.components.net_hosts));
            println!("  net 端口：{}", list_or_none(&cfg.components.net_ports));
            println!("  DNS 解析器：{}", list_or_none(&cfg.components.dns_resolvers));
            println!(
                "  允许私网：{}",
                if cfg.components.net_allow_private { "是" } else { "否" }
            );
            println!("  监听地址：{}", list_or_none(&cfg.components.listen_bind));
            if !c.warnings.is_empty() {
                println!("\n装载提示（{} 条）：", c.warnings.len());
                for w in &c.warnings {
                    println!("  ! {w}");
                }
            }
            // 显式 drop：宿主的 epoch 线程在 Drop 里 join，不 drop 会多停一个后台线程。
            drop(c);
        }
        Err(e) => {
            println!("组件装配失败：{e}");
            std::process::exit(2);
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// 入口
// ---------------------------------------------------------------------------

fn init_tracing() {
    use tracing_subscriber::EnvFilter;
    let env = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new("warn,windpencilagent=info"));
    let _ = tracing_subscriber::fmt().with_env_filter(env).try_init();
}

/// 同二进制入口（由 `main.rs` 调用）。
///
/// **TUI 分支不走 async 运行时**：终端要在自己的线程里同步收发按键，
/// 而「先起多线程 runtime 再 block_on 进 TUI」会让 TUI 里的 `block_on`
/// 变成"运行时套运行时"（直接 panic）。所以这里按子命令分叉：
/// 有子命令才建 runtime，没子命令直接同步进终端。
pub fn main() -> anyhow::Result<()> {
    init_tracing();
    let cli = Cli::parse();
    // 缺省落在 exe 同级：与 data/、components/、logs/ 同一处，
    // 「整体搬移目录即可迁移」对 CLI 同样成立，且不受启动时 CWD 影响。
    let config_path = cli
        .config
        .clone()
        .unwrap_or_else(|| config::app_root().join("config.toml"));

    match cli.cmd {
        Some(Cmd::Init) => init_config(&config_path),
        Some(Cmd::Check) => check_config(&config_path),
        None => {
            // 交互式：装配与渲染都在同步栈上，运行时只属于"后台回合线程"。
            let cfg = AppConfig::load(&config_path).map_err(|e| anyhow::anyhow!("{e}"))?;
            crate::tui::run(cfg, config_path)
        }
        Some(cmd) => {
            let cfg = AppConfig::load(&config_path).map_err(|e| anyhow::anyhow!("{e}"))?;
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()?;
            rt.block_on(run_cmd(cmd, cfg))
        }
    }
}

/// 脚本化子命令（需要 async 的那部分）。
async fn run_cmd(cmd: Cmd, cfg: AppConfig) -> anyhow::Result<()> {
    match cmd {
        Cmd::Init | Cmd::Check => unreachable!("已在 `main` 前置处理"),
        Cmd::Tools => print_tools(&cfg),
        Cmd::Components => show_components(&cfg),
        Cmd::UiViews => show_ui_views(&cfg),
        Cmd::Ask { message, session } => match message.as_deref() {
            Some(m) => ask_once(&cfg, m, &session).await,
            None => show_session(&cfg, &session),
        },
        Cmd::Domain { cmd } => match cmd {
            DomainCmd::List => domain_list(&cfg),
            DomainCmd::Show { id } => domain_show(&cfg, id.as_deref()),
        },
        Cmd::Pack { wasm, id, name, version, sandbox, out } => pack_component(
            &wasm,
            PackOpts { id, name, version, sandbox, out },
        ),
    }
}
