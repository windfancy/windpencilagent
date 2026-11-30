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
use wpa_core::{Agent, AgentConfig, AllowAll, DenyAll, InvokePolicy, ToolRegistry};

use crate::config::AppConfig;

pub use wpa_core::{
    AgentError, AgentEvent, Approval, ApprovalOutcome, ApprovalRequest, BashTool, EditTool,
    EventSink, ReadTool, TurnOutcome, WriteTool,
};

/// 装配参数。字段都显式，避免"默认值里藏着提权"。
#[derive(Debug, Clone, Default)]
pub struct MinimalOpts {
    /// 工作区根目录。`None` = 文件/命令类工具全部拒绝（fail-closed）。
    pub workspace_root: Option<PathBuf>,
    /// 只读会话。
    pub read_only: bool,
    /// 是否放行高危工具。`false` 时 `bash` 一律需要审批，而默认没有审批通道 ⇒ 不可用。
    pub auto_approve: bool,
}

/// 从应用配置装配一个极简 Agent。
///
/// 返回 `(agent, warnings)`：warnings 是"配置里写了但没能生效"的条目，
/// 例如模型档案初始化失败。调用方应展示它们，而不是静默吞掉。
pub fn minimal_agent(cfg: &AppConfig, opts: MinimalOpts) -> Result<(Agent, Vec<String>), String> {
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
    if let Some(ref root) = opts.workspace_root {
        agent = agent.with_root(root.clone());
    } else {
        warnings.push("未指定工作区根目录：read/write/edit/bash 将全部拒绝执行".into());
    }

    // 审批：只有显式开启才放行。`auto_approve` 是"我知道自己在做什么"的开关，
    // 不能因为某个默认值恰好是 true 就悄悄生效。
    if opts.auto_approve || cfg.run.auto_approve {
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
    let report = install_components(
        &mut agent,
        cfg,
        opts.workspace_root.as_deref(),
        opts.read_only,
    )?;
    warnings.extend(report.warnings);
    match (&report.dir, report.components.is_empty()) {
        (Some(dir), false) => warnings.push(format!(
            "已装载 {} 个组件（{}），共 {} 个工具：{}",
            report.components.len(),
            dir.display(),
            report.tool_count,
            report.components.join(", ")
        )),
        (Some(dir), true) => {
            warnings.push(format!("组件目录为空或全部装载失败：{}", dir.display()))
        }
        // 未启用/目录不存在：静默。纯内置工具的形态是合法的，不该报警。
        (None, _) => {}
    }

    Ok((agent, warnings))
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
    /// 组件注册的工具名（已进注册表，模型可见）。
    pub tools: Vec<String>,
}

/// 一次组件装配的结果。
pub struct Components {
    /// 宿主句柄。必须交给 `Agent::with_host`，否则组件工具调用时找不到宿主。
    pub host: Arc<ComponentHost>,
    /// 实际扫描的目录。
    pub dir: PathBuf,
    pub loaded: Vec<LoadedComponent>,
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
    let mut roots: Vec<PathBuf> = Vec::new();
    for r in &cfg.components.fs_roots {
        let p = PathBuf::from(r.trim());
        if p.is_dir() {
            roots.push(p);
        } else {
            warnings.push(format!("[components].fs_roots 里的目录不存在，已忽略：{r}"));
        }
    }
    if let Some(w) = workspace_root {
        if w.is_dir() {
            roots.push(w.to_path_buf());
        }
    }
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
        ..Default::default()
    };

    // 工具回流：允许清单为空 ⇒ 组件一个核心工具都调不动。
    let invoke = InvokePolicy::new(cfg.components.invoke_allow.clone(), wpa_api::RiskTier::Low);
    if cfg.components.invoke_allow.is_empty() {
        warnings.push("组件可回调的核心工具清单为空：tools.invoke 对组件是拒绝的".into());
    }
    let services = crate::wasm_services::component_services(registry, invoke, http, exec)?;
    let host = ComponentHost::with_services(host_cfg, Arc::new(NullAudit), services)
        .map_err(|e| format!("组件宿主启动失败：{e}"))?;

    let items = host
        .discover(&dir)
        .map_err(|e| format!("扫描组件目录失败 {}：{e}", dir.display()))?;

    let mut loaded = Vec::new();
    for item in items {
        // 清单坏的组件不阻断整轮装载：一个坏文件不该让 Agent 起不来。
        let manifest = match item.outcome {
            Ok(m) => m,
            Err(e) => {
                warnings.push(format!("跳过无法解析的组件 {}：{e}", item.path.display()));
                continue;
            }
        };
        match host.load(&item.path) {
            Ok(id) => {
                let tools = host
                    .tools(&id)
                    .map(|specs| specs.into_iter().map(|s| s.name).collect::<Vec<_>>())
                    .unwrap_or_else(|e| {
                        warnings.push(format!("组件 `{id}` 的工具面读取失败：{e}"));
                        Vec::new()
                    });
                loaded.push(LoadedComponent { id, tools });
            }
            Err(e) => warnings.push(format!(
                "组件 `{}` 装载失败（已跳过）：{e}",
                manifest.id
            )),
        }
    }

    loaded.sort_by(|a, b| a.id.cmp(&b.id));
    Ok(Some(Components {
        host: Arc::new(host),
        dir,
        loaded,
        warnings,
    }))
}

/// 组件装配摘要（`minimal_agent` 的返回值之一）。
#[derive(Debug, Clone, Default)]
pub struct InstallReport {
    pub dir: Option<PathBuf>,
    pub components: Vec<String>,
    pub tool_count: usize,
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
        ..Default::default()
    };

    // 宿主必须在注册组件工具之前挂上：`add_component_tools` 会读 `self.host`。
    agent.set_host(c.host);
    for item in &c.loaded {
        let n = agent
            .add_component_tools(&item.id)
            .map_err(|e| format!("接入组件 `{}` 的工具失败：{e}", item.id))?;
        report.tool_count += n;
        report.components.push(item.id.clone());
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
