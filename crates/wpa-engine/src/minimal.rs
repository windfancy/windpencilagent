//! 极简内核的**薄 façade**：只做装配，不含任何业务判断。
//!
//! 存在理由（§10.4 E1）：`wpa-desktop` / `wpa-cli` 依赖本 crate 的公开面。
//! 若直接删掉引擎，P1–P4 全程都在红构建上推进。这里把 `AppConfig` 翻译成
//! `wpa_core::Agent`，其余旧模块维持原状，直到各自外移为组件。
//!
//! 刻意**不**在这里做的事：注册旧工具、装载领域包、注入记忆/计划/技能。
//! 那些能力要么已外移，要么还没有对应组件——装配层堆回去就等于白改。

use std::path::{Path, PathBuf};
use std::sync::Arc;

use wasm_host::{ComponentHost, HostConfig, NullAudit};
use wpa_api::Tool;
use wpa_core::{Agent, AgentConfig, AllowAll, DenyAll, ToolRegistry};

use crate::config::AppConfig;

pub use wpa_core::{
    AgentError, AgentEvent, Approval, ApprovalOutcome, ApprovalRequest, BashTool, EditTool,
    EventSink, ReadTool, TurnOutcome, WriteTool,
};

/// 装配参数。字段都显式，避免"默认值里藏着提权"。
#[derive(Default)]
pub struct MinimalOpts {
    /// 工作区根目录。`None` = 文件/命令类工具全部拒绝（fail-closed）。
    pub workspace_root: Option<PathBuf>,
    /// 只读会话。
    pub read_only: bool,
    /// 是否放行高危工具。`false` 时 `bash` 一律需要审批，而默认没有审批通道 ⇒ 不可用。
    pub auto_approve: bool,
    /// 显式审批通道（桌面端的 [`crate::ApprovalBridge`]）。
    ///
    /// 优先级高于 `auto_approve`：UI 明确给了桥，就以桥的判定为准，
    /// 不能再被配置里的"自动批准"覆盖过去。
    pub approval: Option<Arc<dyn Approval>>,
    /// 每轮可见工具面（空间/领域组/阶段）。
    pub tool_filter: Option<Arc<dyn wpa_core::ToolFilter>>,
    /// 每回合重解析工作区根（`ws.switch` 之后下一回合生效）。
    pub root_resolver: Option<Arc<dyn wpa_core::WorkspaceRoot>>,
    /// 取消令牌：界面线程置位即中断正在跑的回合。
    ///
    /// 必须由装配层注入而不是调用方事后 `set`：`Agent` 的令牌只在构造期可写，
    /// 事后换一个 Arc 会让界面按钮按的是"另一个旗子"——点了没反应，且不报错。
    pub cancel_token: Option<Arc<std::sync::atomic::AtomicBool>>,
}

/// 从应用配置装配一个极简 Agent。
///
/// 返回 `(agent, warnings)`：warnings 是"配置里写了但没能生效"的条目，
/// 例如模型档案初始化失败。调用方应展示它们，而不是静默吞掉。
///
/// 需要组件明细（组视图、每个组件带了哪些工具）时用
/// [`minimal_agent_report`]——它多返回一份 [`InstallReport`]。
pub fn minimal_agent(cfg: &AppConfig, opts: MinimalOpts) -> Result<(Agent, Vec<String>), String> {
    minimal_agent_report(cfg, opts).map(|(agent, report)| (agent, report.warnings))
}

/// 同 [`minimal_agent`]，但把装配报告一起返回。
///
/// **为什么不让调用方自己再调一次 `load_components`**：那会造出第二个宿主、
/// 把每个组件再实例化一遍。两个宿主各自持有 kv 的内存副本，谁后写谁覆盖，
/// 界面改一条待办会被对话里的那次调用抹掉——这是"看起来能用，偶尔丢数据"
/// 那类最难查的缺陷。宿主必须全进程唯一，所以决定权留在装配层。
pub fn minimal_agent_report(
    cfg: &AppConfig,
    opts: MinimalOpts,
) -> Result<(Agent, InstallReport), String> {
    let mut warnings = Vec::new();

    let chain = cfg.llm.resolve_chain(None);
    let (provider, w) = crate::llm::FallbackProvider::build(&chain);
    warnings.extend(w);
    let provider = provider.ok_or_else(|| "未配置可用模型：无法装配极简内核".to_string())?;

    let rounds = cfg.agent.max_tool_rounds;
    let max_steps = if rounds == 0 { 24 } else { rounds.clamp(1, 64) };

    let mut agent = Agent::new(provider)
        .with_config(AgentConfig {
            max_steps,
            ..Default::default()
        })
        .with_scope(cfg.scope.authorized.clone())
        .with_denylist(cfg.scope.denylist.clone())
        .with_read_only(opts.read_only);
    if let Some(token) = opts.cancel_token.clone() {
        agent = agent.with_cancel_token(token);
    }
    if let Some(ref root) = opts.workspace_root {
        agent = agent.with_root(root.clone());
    } else {
        warnings.push("未指定工作区根目录：read/write/edit/bash 将全部拒绝执行".into());
    }
    if let Some(resolver) = opts.root_resolver.clone() {
        agent = agent.with_root_resolver(resolver);
    }
    if let Some(filter) = opts.tool_filter.clone() {
        agent = agent.with_tool_filter(filter);
    }

    // 审批：显式桥 > 自动批准 > 全拒。
    //
    // 顺序不可颠倒：UI 给了桥说明"我要逐个确认"，此时配置里的 `auto_approve`
    // 若还能生效，用户点过一次"自动批准"就再也收不到卡片，而 UI 上也没有任何变化。
    if let Some(bridge) = opts.approval.clone() {
        agent = agent.with_approval(bridge);
    } else if opts.auto_approve || cfg.run.auto_approve {
        agent = agent.with_approval(std::sync::Arc::new(AllowAll));
        warnings.push("已启用自动批准：高危工具（bash）不会再询问".into());
    } else {
        agent = agent.with_approval(std::sync::Arc::new(DenyAll));
    }

    agent = agent
        .with_builtin_tools()
        .map_err(|e| format!("注册内置工具失败：{e}"))?;

    // 组件：先内置工具、后组件。顺序反了会让"组件回调 read"变成
    // "工具不存在"，那是装载顺序问题，却长得像组件缺陷。
    let mut report = install_components(
        &mut agent,
        cfg,
        opts.workspace_root.as_deref(),
        opts.read_only,
    )?;
    warnings.append(&mut report.warnings);
    match (&report.dir, report.loaded.is_empty()) {
        (Some(dir), false) => warnings.push(format!(
            "已装载 {} 个组件（{}），共 {} 个工具：{}",
            report.loaded.len(),
            dir.display(),
            report.tool_count,
            report
                .loaded
                .iter()
                .map(|c| c.id.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        )),
        (Some(dir), true) => {
            warnings.push(format!("组件目录为空或全部装载失败：{}", dir.display()))
        }
        // 未启用/目录不存在：静默。纯内置工具的形态是合法的，不该报警。
        (None, _) => {}
    }
    report.warnings = warnings;

    Ok((agent, report))
}

/// 把额外工具接进已装配好的 Agent（组件工具、外部实现都走这里）。
pub fn attach(agent: &mut Agent, tool: std::sync::Arc<dyn Tool>) -> Result<(), String> {
    agent.add_tool(tool).map_err(|e| e.to_string())
}

// ---------------------------------------------------------------------------
// WASM 组件：从目录到工具面
// ---------------------------------------------------------------------------

/// 一个已装好的组件。
#[derive(Debug, Clone)]
pub struct LoadedComponent {
    pub id: String,
    /// 组件显示名（清单里的 `name`；空则退回 id）。
    pub name: String,
    pub version: String,
    /// 自身声明的风险档（空 = 跟随组的 `default-risk`）。
    pub risk: String,
    /// 所属组（`None` = 未归组）。
    pub group: Option<wasm_host::GroupSpec>,
    /// 组件注册的工具名（已进注册表，模型可见）。
    pub tools: Vec<String>,
}

/// 一次组件装配的结果。
pub struct Components {
    /// 宿主句柄。必须交给 `Agent::with_host`，否则组件工具调用时找不到宿主。
    pub host: Arc<ComponentHost>,
    /// 实际扫描的目录。
    pub dir: PathBuf,
    /// 实际装载的组件（只含启用组的成员）。
    pub loaded: Vec<LoadedComponent>,
    /// 组视图（含被关闭的组，UI 要能显示"装了什么 + 哪些关了"）。
    pub groups: crate::components::GroupIndex,
    /// 装载期问题（坏组件被跳过、白名单为空等）。调用方应当展示，不要静默吞掉。
    pub warnings: Vec<String>,
}

impl Components {
    pub fn tool_count(&self) -> usize {
        self.loaded.iter().map(|c| c.tools.len()).sum()
    }
}

/// 从组件目录装配宿主与全部组件；**不碰 Agent**。
///
/// 拆出来的理由：这条路径被三处共用——`minimal_agent`、CLI 自检、
/// 以及不依赖模型的单测。若塞进 `minimal_agent`，任何验证都得先造一个
/// LLM provider，测试会因为"没配模型"而失败，掩盖真正的装载问题。
///
/// 返回 `None` 的两种情况：组件被配置关掉、目录不存在。两者都不是错误——
/// 纯内置工具的产品形态完全合法。
pub fn load_components(
    cfg: &AppConfig,
    registry: Arc<ToolRegistry>,
    workspace_root: Option<&Path>,
    read_only: bool,
) -> Result<Option<Components>, String> {
    if !cfg.components.enabled {
        return Ok(None);
    }
    let dir = cfg.components_root();
    if !dir.is_dir() {
        return Ok(None);
    }

    let mut warnings = Vec::new();

    // 文件根：配置项 + 会话工作区。空 = 组件文件能力全拒（`FsPolicy` 的零根语义）。
    //
    // 相对路径按 **exe 同级** 解析，不按 cwd：配置里写 `data/knowledge` 是"程序自己的
    // 数据目录"的意思，不是"我恰好在哪个目录启动了它"。按 cwd 解析会在快捷方式启动、
    // 计划任务、被别的程序拉起时全部落空，而症状是组件"读到了空知识库"——不报错。
    let app_root = crate::config::app_root();
    let mut roots: Vec<PathBuf> = Vec::new();
    for r in &cfg.components.fs_roots {
        let raw = PathBuf::from(r.trim());
        let p = if raw.is_absolute() {
            raw
        } else {
            app_root.join(raw)
        };
        if p.is_dir() {
            // 规范化后再比较：`data/knowledge` 与 `./data/knowledge` 是同一个根，
            // 各留一份会让 `ensure_within` 的前缀判定多绕一圈。
            roots.push(p.canonicalize().unwrap_or(p));
        } else {
            warnings.push(format!(
                "[components].fs_roots 里的目录不存在，已忽略：{}",
                p.display()
            ));
        }
    }
    if let Some(w) = workspace_root {
        if w.is_dir() {
            roots.push(w.to_path_buf());
        }
    }

    // 组件数据区的三个固定落点：记忆 / 知识 / 技能。
    //
    // 必须**无条件**授权，且装配时就建出来。理由：宿主给组件预置了
    // `app.data`（"你的内容目录在这"），却把它排除在文件授权根之外，
    // 结果是 `core.memory` 在默认配置下必然写失败——而用户看到的只是
    // "写入失败：<路径>"，根本猜不到是授权问题。
    //
    // 只给这三个子目录，不给整个 `<data>`：`sessions`（会话库）与
    // `components`（组件 kv）不在组件的能力范围内。
    let data_root = cfg.data_root();
    for sub in ["memory", "knowledge", "skills"] {
        let p = data_root.join(sub);
        if std::fs::create_dir_all(&p).is_ok() {
            roots.push(p.canonicalize().unwrap_or(p));
        } else {
            warnings.push(format!("组件数据目录创建失败，相关能力将不可用：{}", p.display()));
        }
    }

    roots.sort();
    roots.dedup();
    if roots.is_empty() {
        warnings.push(
            "组件文件访问根为空（未指定工作区，[components].fs_roots 也为空）：组件的文件能力全部拒绝"
                .into(),
        );
    }

    let mut http = crate::wasm_services::HttpPolicy::default();
    for h in &cfg.components.http_hosts {
        http = http.allow_host(h.trim());
    }
    // 覆盖式：配置里写什么就是什么。清空 = 一个方法都不许（不是"回落到默认"）。
    http.methods.clear();
    for m in &cfg.components.http_methods {
        let up = m.trim().to_ascii_uppercase();
        if !up.is_empty() {
            http = http.allow_method(up);
        }
    }
    if http.hosts.is_empty() {
        warnings.push("组件出站主机白名单为空：http 能力对所有组件都是拒绝的".into());
    }

    let mut exec = crate::wasm_services::ExecPolicy::default();
    for p in &cfg.components.exec_programs {
        if !p.trim().is_empty() {
            exec = exec.allow_program(p.trim());
        }
    }
    // cwd 只放在授权根内：否则组件能把工作目录设到任意路径，读到不该读的东西。
    for r in &roots {
        exec = exec.allow_cwd(r.clone());
    }
    if exec.programs.is_empty() {
        warnings.push("组件可执行程序白名单为空：process 能力对所有组件都是拒绝的".into());
    }

    let host_cfg = HostConfig {
        fs: wasm_host::FsPolicy::rooted(roots, !read_only),
        kv_dir: Some(cfg.components_kv_dir()),
        // 组件读不到 cwd / 环境变量，但要知道"自己装在哪"。两个键是稳定契约：
        // `app.root` = exe 同级目录，`app.data` = 数据目录（默认 `<app.root>/data`）。
        // 组件据此拼出自己的内容目录，不必猜、也不会因启动目录不同而读空。
        presets: [
            ("app.root".to_string(), app_root.display().to_string()),
            (
                "app.data".to_string(),
                cfg.data_root().display().to_string(),
            ),
            // 组件读不到系统时间（`no_std` + 无 clock 能力），但"今天"是记忆类
            // 组件的必需品。按装配时刻预置，跨零点不刷新——一次会话不会跨天，
            // 跨了也就是当日日志写到昨天，比"写进 unknown-date.md"好得多。
            ("app.today".to_string(), today_ymd()),
        ]
        .into_iter()
        .collect(),
        ..Default::default()
    };

    // 工具回流：允许清单为空 ⇒ 组件一个核心工具都调不动。
    let invoke =
        crate::core_services::InvokePolicy::new(cfg.components.invoke_allow.clone(), wpa_api::RiskTier::Low);
    if cfg.components.invoke_allow.is_empty() {
        warnings.push("组件可回调的核心工具清单为空：tools.invoke 对组件是拒绝的".into());
    }
    let services = crate::wasm_services::component_services(registry, invoke, http, exec)?;
    let host = ComponentHost::with_services(host_cfg, Arc::new(NullAudit), services)
        .map_err(|e| format!("组件宿主启动失败：{e}"))?;

    let items = host
        .discover(&dir)
        .map_err(|e| format!("扫描组件目录失败 {}：{e}", dir.display()))?;

    // 第一遍：只读清单，不装载。
    //
    // 必须先拿到**全部**清单才能算组启用状态：一个组的成员可能散落在多个文件里，
    // 边扫边装会导致"先装到的成员装了、后装到的成员因为组被禁用而跳过"——
    // 同一个组装了一半，这是最难查的一类不一致。
    let mut scanned: Vec<(PathBuf, wasm_host::PluginManifest)> = Vec::new();
    for item in items {
        // 清单坏的组件不阻断整轮装载：一个坏文件不该让 Agent 起不来。
        match item.outcome {
            Ok(m) => match wasm_host::validate(&m) {
                Ok(_) => scanned.push((item.path, m)),
                Err(e) => warnings.push(format!(
                    "跳过清单非法的组件 {}：{e}",
                    item.path.display()
                )),
            },
            Err(e) => warnings.push(format!("跳过无法解析的组件 {}：{e}", item.path.display())),
        }
    }

    // 第二遍：聚合组 → 算谁能装。
    let disabled: std::collections::BTreeSet<String> = cfg
        .components
        .disabled_groups
        .iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    let mut groups = {
        let members: Vec<crate::components::GroupMemberRow<'_>> = scanned
            .iter()
            .map(|(_, m)| {
                // 组件清单没有成员级风险字段：成员的风险就是组的 `default-risk`。
                // 传空串会让 UI 显示成"（）"，看起来像缺数据，实则是有值没读。
                (
                    m.id.as_str(),
                    m.name.as_str(),
                    m.version.as_str(),
                    m.group
                        .as_ref()
                        .map(|g| g.default_risk.as_str())
                        .unwrap_or(""),
                    &[][..],
                    m.group.as_ref(),
                )
            })
            .collect();
        crate::components::GroupIndex::build(members, &disabled)
    };
    warnings.extend(groups.problems.clone());
    let wanted = groups.enabled_component_ids();
    if !groups.is_empty() && wanted.is_empty() {
        warnings.push(format!(
            "组件组的成员全部被关闭（检查 [components].disabled_groups）：{}",
            groups
                .views()
                .iter()
                .map(|g| g.id.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }

    // 第三遍：装载启用组的成员。
    let mut loaded = Vec::new();
    let mut tools_by_component = std::collections::BTreeMap::new();
    for (path, manifest) in scanned {
        if !wanted.contains(&manifest.id) {
            continue;
        }
        match host.load(&path) {
            Ok(id) => {
                let tools = host
                    .tools(&id)
                    .map(|specs| specs.into_iter().map(|s| s.name).collect::<Vec<_>>())
                    .unwrap_or_else(|e| {
                        warnings.push(format!("组件 `{id}` 的工具面读取失败：{e}"));
                        Vec::new()
                    });
                tools_by_component.insert(id.clone(), tools.clone());
                loaded.push(LoadedComponent {
                    name: if manifest.name.trim().is_empty() {
                        manifest.id.clone()
                    } else {
                        manifest.name.clone()
                    },
                    id,
                    version: manifest.version.clone(),
                    risk: manifest.group.as_ref().map(|g| g.default_risk.clone()).unwrap_or_default(),
                    group: manifest.group.clone(),
                    tools,
                });
            }
            Err(e) => warnings.push(format!("组件 `{}` 装载失败（已跳过）：{e}", manifest.id)),
        }
    }

    loaded.sort_by(|a, b| a.id.cmp(&b.id));
    groups.fill_tools(&tools_by_component);
    Ok(Some(Components {
        host: Arc::new(host),
        dir,
        loaded,
        groups,
        warnings,
    }))
}

/// 今天的日期 `YYYY-MM-DD`（本地时区按 UTC 近似）。
///
/// 不引 `chrono`：只需要"年月日"三个数，20 行算术换掉一个依赖是划算的。
/// 时区按 UTC 处理——差了 8 小时最多让跨零点前后的一小时落到前一天，
/// 而这条数据只用于"记忆写在哪个文件"，不参与任何判定。
fn today_ymd() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let local = secs + 8 * 3600; // 东八区近似（判定不入库，只决定写进哪个文件）
    let days = local.div_euclid(86_400);
    // Howard Hinnant 的 civil_from_days：无闰年表、无查表、纯整数
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = y + if m <= 2 { 1 } else { 0 };
    format!("{y:04}-{m:02}-{d:02}")
}

/// 组件装配摘要（`minimal_agent` 的返回值之一）。
#[derive(Debug, Clone, Default)]
pub struct InstallReport {
    pub dir: Option<PathBuf>,
    pub components: Vec<String>,
    pub tool_count: usize,
    /// 组件注入的提示词段条数（技能目录、知识库指引等）。
    pub prompt_sections: usize,
    /// 组视图（UI 插件页读这个）。`None` = 组件系统未启用/目录不存在。
    pub groups: Option<crate::components::GroupIndex>,
    /// 已装载的组件明细（每个组件带了哪些工具）。界面靠它把工具名归到组件上。
    pub loaded: Vec<LoadedComponent>,
    pub warnings: Vec<String>,
}

/// 把组件装进**已注册内置工具**的 Agent：宿主、组件工具、能力服务一步到位。
///
/// 顺序很重要：先 `with_builtin_tools`，再装组件。否则组件回调 `read` 时
/// 注册表里还没有 `read`，`tools.invoke` 会以"工具不存在"拒绝——而这看起来
/// 像组件写错了。
pub fn install_components(
    agent: &mut Agent,
    cfg: &AppConfig,
    workspace_root: Option<&Path>,
    read_only: bool,
) -> Result<InstallReport, String> {
    let registry = agent.registry_handle();
    let Some(c) = load_components(cfg, registry, workspace_root, read_only)? else {
        return Ok(InstallReport::default());
    };

    let mut report = InstallReport {
        dir: Some(c.dir.clone()),
        warnings: c.warnings.clone(),
        groups: Some(c.groups.clone()),
        loaded: c.loaded.clone(),
        ..Default::default()
    };

    // 宿主必须在注册组件工具之前挂上：`install_component_tools` 要读宿主里的工具面。
    //
    // 提示词段在挂之前先收：`Arc` 会被 `hooks_of` 移走，之后再取要多绕一层。
    // 收的时机也合适——组件已全部装载、工具面已定，"技能目录"这类分段正好按
    // 当前真实内容生成。
    let sections = c.host.prompt_sections();
    let host = c.host.clone();
    agent.set_hooks(crate::hooks_bridge::hooks_of(c.host));
    for item in &c.loaded {
        let n = crate::component_tool::install_component_tools(agent, &host, &item.id)
            .map_err(|e| format!("接入组件 `{}` 的工具失败：{e}", item.id))?;
        report.tool_count += n;
        report.components.push(item.id.clone());
    }

    if !sections.is_empty() {
        report.prompt_sections = sections.len();
        agent.set_component_sections(sections.into_iter().map(|s| {
            // 标题进正文：内核只认"一段文字"，不认识 title/body 的结构。
            // 空标题就不加分隔行，避免出现一段以 `# ` 开头的空标题。
            let title = s.title.trim();
            if title.is_empty() {
                s.body
            } else {
                format!("## {title}\n{}", s.body.trim())
            }
        }));
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_provider_is_a_loud_error_not_a_silent_empty_agent() {
        let cfg = AppConfig::default();
        // Agent 没有 Debug（内部有 provider trait 对象），所以不能用 unwrap_err。
        match minimal_agent(&cfg, MinimalOpts::default()) {
            Ok(_) => panic!("未配置模型时必须报错，而不是给出一个没有模型的 agent"),
            Err(e) => assert!(e.contains("未配置可用模型"), "实际：{e}"),
        }
    }
}
