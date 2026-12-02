//! windpencilagent 基座入口（CLI）。
//!
//! ## 一条链路
//!
//! ```text
//! wpa-engine（配置 + 装配 + 落盘） → wpa-core（Agent 循环） + wasm 组件
//! ```
//!
//! 旧链路（`agent-core` 的 `ChatSession` / dll 插件树）已于 R19 整体移除，
//! 因此这里不再有 `chat` / `run` / `call` / `registry` / `new-plugin` 这些
//! "驱动旧内核"的子命令。交互式对话在桌面端（`windpencilagent.exe`）；
//! CLI 只保留**可脚本化**的动作：建配置、自检、看组件、跑一轮、打组件包。
//!
//! 边界：本 crate 不认识任何专业领域词汇；装配与会话构建在 `wpa-engine`。

use std::io::Write as _;
use std::path::PathBuf;
use std::sync::Arc;

use clap::{Parser, Subcommand};

use wpa_engine::config::{self, AppConfig};

// ---------------------------------------------------------------------------
// CLI
// ---------------------------------------------------------------------------

#[derive(Parser)]
#[command(
    name = "windpencilagent",
    version,
    about = "windpencilagent —— 极简智能体基座（wasm 组件外挂能力）",
    long_about = None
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
    /// 交互对话（默认）：在终端里跑一个多轮会话
    Chat {
        /// 会话 id（同一个 id 跨进程接着聊）
        #[arg(long, default_value = "default")]
        session: String,
    },
    /// 列出当前可用的工具面（内置 4 个 + 组件提供的）
    Tools,
    /// 直接调用一个工具（冒烟测试 / 调试组件用，不经过 LLM）
    Call {
        /// 工具名（`tools` 可见）
        tool: String,
        /// JSON 参数，省略为 `{}`
        #[arg(default_value = "{}")]
        args: String,
    },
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
    /// 用内核跑一轮对话（组件 + 会话落盘）：不带消息时只恢复并显示历史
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
        /// 组 id。缺省取组件 id 的命名空间部分（`file.tools` → `file`）
        #[arg(long)]
        group: Option<String>,
        /// 组显示名。缺省与组 id 相同
        #[arg(long)]
        group_name: Option<String>,
        /// 组件显示名。缺省与组件 id 相同
        #[arg(long)]
        name: Option<String>,
        #[arg(long, default_value = "0.1.0")]
        version: String,
        /// base | standard | full
        #[arg(long, default_value = "base")]
        sandbox: String,
        /// 组内成员缺省风险档：none|low|medium|high|critical
        #[arg(long, default_value = "low")]
        risk: String,
        /// 组优先级（小者先）
        #[arg(long, default_value_t = 100)]
        priority: i32,
        /// 依赖的其它组（逗号分隔）
        #[arg(long)]
        requires: Option<String>,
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
    Ok(())
}

// ---------------------------------------------------------------------------
// 打包
// ---------------------------------------------------------------------------

/// `pack` 的参数。用结构体收，避免 11 个位置参数排错（顺序错了不会报错，只会写错清单）。
struct PackOpts {
    id: Option<String>,
    group: Option<String>,
    group_name: Option<String>,
    name: Option<String>,
    version: String,
    sandbox: String,
    risk: String,
    priority: i32,
    requires: Option<String>,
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
        anyhow::bail!("组件 id 要带命名空间（例：`file.tools`），收到 `{id}`");
    }
    let group = opts
        .group
        .unwrap_or_else(|| id.split('.').next().unwrap_or("unassigned").to_string());
    if group.trim().is_empty() {
        anyhow::bail!("组 id 不能为空");
    }

    let requires: Vec<String> = opts
        .requires
        .map(|s| {
            s.split(',')
                .map(|x| x.trim().to_string())
                .filter(|x| !x.is_empty())
                .collect()
        })
        .unwrap_or_default();

    let risk = opts.risk.to_ascii_lowercase();
    if !["none", "low", "medium", "high", "critical"].contains(&risk.as_str()) {
        anyhow::bail!("--risk 只能是 none/low/medium/high/critical，收到 {risk}");
    }

    let manifest = wpa_engine::ComponentManifest {
        id: id.clone(),
        name: opts.name.clone().unwrap_or_else(|| id.clone()),
        version: opts.version.clone(),
        abi: "wpa@1.0.0".into(),
        sandbox: opts.sandbox.clone(),
        description: String::new(),
        capabilities: Vec::new(),
        depends_on: Vec::new(),
        phases: Vec::new(),
        min_host_version: None,
        hook_priority: 100,
        group: Some(wpa_engine::ComponentGroupSpec {
            id: group.clone(),
            name: opts.group_name.clone().unwrap_or_else(|| group.clone()),
            priority: opts.priority,
            description: String::new(),
            default_risk: risk,
            default_enabled: None,
            requires,
            tags: Vec::new(),
        }),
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
    println!(
        "  组：{group}（{}，priority={}，risk={}）",
        manifest.group.as_ref().map(|g| g.name.as_str()).unwrap_or(""),
        opts.priority,
        manifest.group.as_ref().map(|g| g.default_risk.as_str()).unwrap_or("")
    );
    println!("  原始：{} 字节 → 打包后：{} 字节", bytes.len(), packed.len());
    println!();
    println!("下一步：把产物放到 `components/`，再跑 `windpencilagent-cli components` 自检。");
    Ok(())
}

/// 从文件名推断组件 id：`file_tools` → `file.tools`。
///
/// 只处理"一个下划线"的情况；多段或没有下划线都让用户显式给 `--id`
/// ——猜错了会得到一个能装载但组名很奇怪的组件，比直接报错更难发现。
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
async fn ask_once(
    cfg: &AppConfig,
    message: &str,
    session: &str,
) -> anyhow::Result<()> {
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

/// 终端多轮：一行一条消息，空行退出，`/exit` 也可。
async fn chat_loop(cfg: &AppConfig, session: &str) -> anyhow::Result<()> {
    let (mut agent, mut persist, cwd) = open_session(cfg, session)?;
    println!(
        "会话 `{session}`（{} 条历史）。输入消息回车发送；空行或 /exit 退出。",
        agent.history().len()
    );
    loop {
        print!("\n> ");
        std::io::stdout().flush().ok();
        let mut line = String::new();
        if std::io::stdin().read_line(&mut line)? == 0 {
            break;
        }
        let text = line.trim();
        if text.is_empty() || text == "/exit" {
            break;
        }
        for w in wpa_engine::refresh_prompt_files(&mut agent, cwd.as_deref()) {
            eprintln!("  ! {w}");
        }
        match agent.turn(text).await {
            Ok(out) => {
                println!("\n{}", out.text);
                if let Some(p) = &mut persist {
                    if let Err(e) = p.save(&agent) {
                        eprintln!("  ! {e}");
                    }
                }
            }
            Err(e) => eprintln!("  ✗ {e}"),
        }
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
    println!("\n引用组（{} 个）：{}", pack.manifest.groups.len(), pack.manifest.groups.join("、"));
    println!("工具面：禁止高风险的组外工具一律不可见；本领域 allow_high_risk = {}", pack.params.allow_high_risk);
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
// main
// ---------------------------------------------------------------------------

fn init_tracing() {
    use tracing_subscriber::EnvFilter;
    let env = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new("warn,windpencilagent=info"));
    let _ = tracing_subscriber::fmt().with_env_filter(env).try_init();
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    init_tracing();
    let cli = Cli::parse();
    // 缺省落在 exe 同级：与 data/、components/、logs/ 同一处，
    // 「整体搬移目录即可迁移」对 CLI 同样成立，且不受启动时 CWD 影响。
    let config_path = cli
        .config
        .clone()
        .unwrap_or_else(|| config::app_root().join("config.toml"));

    match cli.cmd {
        Some(Cmd::Init) => return init_config(&config_path),
        Some(Cmd::Check) => return check_config(&config_path),
        _ => {}
    }

    let cfg = AppConfig::load(&config_path).map_err(|e| anyhow::anyhow!("{e}"))?;

    match cli.cmd {
        Some(Cmd::Init) | Some(Cmd::Check) => unreachable!("已前置处理"),
        Some(Cmd::Tools) => print_tools(&cfg),
        Some(Cmd::Components) => show_components(&cfg),
        Some(Cmd::Ask { message, session }) => match message.as_deref() {
            Some(m) => ask_once(&cfg, m, &session).await,
            None => show_session(&cfg, &session),
        },
        Some(Cmd::Chat { session }) => chat_loop(&cfg, &session).await,
        Some(Cmd::Call { tool, args }) => call_tool(&cfg, &tool, &args).await,
        Some(Cmd::Domain { cmd }) => match cmd {
            DomainCmd::List => domain_list(&cfg),
            DomainCmd::Show { id } => domain_show(&cfg, id.as_deref()),
        },
        Some(Cmd::Pack {
            wasm,
            id,
            group,
            group_name,
            name,
            version,
            sandbox,
            risk,
            priority,
            requires,
            out,
        }) => pack_component(
            &wasm,
            PackOpts {
                id,
                group,
                group_name,
                name,
                version,
                sandbox,
                risk,
                priority,
                requires,
                out,
            },
        ),
        None => chat_loop(&cfg, "default").await,
    }
}

// ---------------------------------------------------------------------------
// 子命令实现
// ---------------------------------------------------------------------------

fn init_config(config_path: &std::path::Path) -> anyhow::Result<()> {
    // 写到 --config 指定的位置；已存在则不动（避免覆盖用户改过的档案）
    if config_path.exists() {
        println!("配置已存在，未覆盖：{}", config_path.display());
        println!("（需要示例模板：删除该文件后重跑 `windpencilagent-cli init`）");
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
    println!("  windpencilagent-cli check         # 配置自检");
    println!("  windpencilagent-cli components    # 组件装载自检");
    println!("  windpencilagent.exe               # 桌面端（对话在这里）");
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
            // 组视图：等价于旧 dll 插件树的"组卡片"。
            if !c.groups.is_empty() {
                println!();
                println!("组件组（{}）：", c.groups.len());
                for g in c.groups.views() {
                    println!(
                        "  [{}] {}（priority={}，{}个组件/{}个工具）{}",
                        if g.enabled { "启用" } else { "关闭" },
                        g.name,
                        g.priority,
                        g.members.len(),
                        g.tool_count(),
                        if g.requires.is_empty() {
                            String::new()
                        } else {
                            format!(" requires={}", g.requires.join(","))
                        }
                    );
                    for m in &g.members {
                        println!("      · {} {}（{}）", m.id, m.version, m.risk);
                    }
                }
            }
            // 提示词注入：组件能改 system prompt 里"模型看到什么"，
            // 自检时必须能看见，否则"技能目录没生效"只能靠猜。
            let sections = c.host.prompt_sections();
            if sections.is_empty() {
                // 空有两种完全不同的原因，混成一句会让人以为"组件不支持注入"：
                // 1) 组件确实没导出分段；2) 组件读了数据目录但被拒（fs_roots 为空），
                //    于是按"读不到就别宣称有"的纪律返回空。
                if cfg.components.fs_roots.is_empty() {
                    println!(
                        "\n提示词注入：无（`[components].fs_roots` 为空，组件读不到数据，\
                         按设计不宣称有知识库/技能；配好授权根后重开生效）"
                    );
                    println!("  数据目录：{}", cfg.data_root().display());
                } else {
                    println!("\n提示词注入：无（组件没有提供分段）");
                }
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
            println!("  可执行程序：{}", list_or_none(&cfg.components.exec_programs));
            println!("  可回调核心工具：{}", list_or_none(&cfg.components.invoke_allow));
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

/// 直接调一个工具：冒烟测试用，不经过模型。
///
/// 只走组件回调面（内置 4 个文件/命令工具需要工作区上下文，留给桌面端）。
async fn call_tool(cfg: &AppConfig, tool: &str, args: &str) -> anyhow::Result<()> {
    let cwd = std::env::current_dir().ok();
    let registry = Arc::new(wpa_core::ToolRegistry::new());
    let Some(c) = wpa_engine::load_components(cfg, registry, cwd.as_deref(), false)
        .map_err(anyhow::Error::msg)?
    else {
        anyhow::bail!("没有装载到任何组件");
    };
    let names: Vec<String> = c.loaded.iter().flat_map(|l| l.tools.clone()).collect();
    if !names.iter().any(|n| n == tool) {
        anyhow::bail!(
            "没有工具 `{tool}`。可用：{}",
            if names.is_empty() { "（空）".to_string() } else { names.join(", ") }
        );
    }
    // 组件 id 从前缀反推：工具名形如 `kb.search` / `todo.write`，
    // 但同一个组件可以有多个工具，所以按装载结果逐个试。
    let owner = c
        .loaded
        .iter()
        .find(|l| l.tools.iter().any(|n| n == tool))
        .map(|l| l.id.clone())
        .ok_or_else(|| anyhow::anyhow!("找不到工具 `{tool}` 所属的组件"))?;
    let reply = c
        .host
        .call(
            &owner,
            wasm_host::ComponentRequest {
                tool: tool.to_string(),
                args: args.to_string(),
            },
        )
        .map_err(|e| anyhow::anyhow!("调用失败：{e}"))?;
    println!("{reply:?}");
    drop(c);
    Ok(())
}
