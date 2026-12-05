//! 组件宿主：装载 / 权限 / 限额 / 熔断 / 调用 / 钩子。
//!
//! ## 契约
//!
//! 只认 `wt@1.0.0`（见 `wit-wt/`）：组件导出 `core`，需要页面再导出 `ui`，
//! 需要介入流程再导出 `hooks`；能力一律经 `host.call(method, payload)` 申请。
//!
//! ## 边界（依赖方向铁律）
//!
//! 本模块**不认识任何业务词汇**：不懂"任务""记忆""技能"，只懂"组件声明了什么
//! 工具、要什么能力、该在什么限额下被调用"。真正的 http / 文件 / 进程实现由
//! 上层（`wpa-engine`）注入 [`HostCall`]，宿主只做三件事：
//!
//! 1. **是不是声明过这个能力**（清单 ∩ 用户授权）；
//! 2. **调用是否越界**（熔断、限额、工具名归属）；
//! 3. **审计一行**。
//!
//! ## 为什么每次调用新建 Store
//!
//! 组件状态全部落在 kv / 文件里（"近乎无状态"），所以每次调用新建
//! `Store + Instance` 是安全的，也省掉"trap 后实例报废要重建"那一整套状态机。
//! 代价是每次调用多一次实例化（毫秒级），换来的是**没有毒化实例**这类故障。

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Instant;

use crate::breaker::{Breaker, BreakerConfig, BreakerState};
use crate::hook::{Decision, PluginEvent, Verdict};
use crate::manifest::{self, PluginManifest, ScanItem, World};
use crate::wt::{HostCall, Limits as WtLimits, NoHostCall, WtComponent};

/// sandbox 档位对应的能力下限。
///
/// - 所有组件：`audit`（写审计）与 `sysinfo`（OS/架构常量）——无外部副作用；
/// - `network`：一次性出站（http / tcp / udp / dns / tls）；
/// - `stateful`：再加上有状态句柄（tcp_stream / session / job / wordlist /
///   listen / tls_identity）。
///
/// 不含 `kv` / `fs` / `store` / `kb`：那几项碰用户数据，必须显式声明。
fn baseline_caps(sandbox: &str) -> &'static [&'static str] {
    const BASE: &[&str] = &["audit", "sysinfo"];
    const NET: &[&str] = &["audit", "sysinfo", "http", "tcp", "udp", "dns", "tls"];
    const STATEFUL: &[&str] = &[
        "audit", "sysinfo", "http", "tcp", "udp", "dns", "tls", "tcp_stream", "session", "job",
        "wordlist", "listen", "tls_identity",
    ];
    match sandbox {
        "network" => NET,
        "stateful" => STATEFUL,
        _ => BASE,
    }
}

// ---------------------------------------------------------------------------
// 对外 DTO：刻意不依赖 wpa-api，保持"宿主不认识业务词汇"
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ComponentRequest {
    pub tool: String,
    pub args: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileRef {
    pub path: String,
    pub mime: String,
    pub bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DetailBody {
    Text(String),
    Json(String),
    FileRef(FileRef),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ComponentReply {
    pub ok: bool,
    pub summary: String,
    pub detail: Option<DetailBody>,
    pub duration_ms: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ToolSpec {
    pub name: String,
    pub brief: String,
    pub description: String,
    pub input_schema: String,
    pub capabilities: Vec<String>,
    pub risk: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ComponentView {
    pub id: String,
    pub title: String,
    pub desc: String,
    pub icon: String,
    pub order: u32,
    pub actions: Vec<String>,
    pub blocks: Vec<ViewBlock>,
    /// 声明它的组件 id（宿主填，组件自己拿不到也改不了）。
    pub component: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ViewBlock {
    Stats(Vec<ViewStat>),
    Entries(Vec<ViewRow>),
    Table {
        columns: Vec<ViewColumn>,
        rows: Vec<ViewRow>,
    },
    Form {
        fields: Vec<ViewField>,
        submit: Option<String>,
    },
    Board(Vec<ViewLane>),
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ViewStat {
    pub label: String,
    pub value: String,
    pub hint: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ViewColumn {
    pub key: String,
    pub label: String,
    pub weight: u32,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ViewRow {
    pub key: String,
    pub cells: Vec<String>,
    pub tone: String,
    pub actions: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ViewLane {
    pub id: String,
    pub title: String,
    pub rows: Vec<ViewRow>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ViewField {
    pub key: String,
    pub label: String,
    pub help: String,
    pub kind: String,
    pub options: Vec<String>,
    pub section: String,
    pub restart: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ComponentPromptSection {
    /// 来源组件 id。同一组件产出多段时靠它归并；装配层也用它做排查。
    pub component: String,
    pub title: String,
    pub body: String,
    pub order: u32,
}

#[derive(Debug, Clone, Default)]
pub struct Health {
    pub id: String,
    pub world: String,
    pub caps: Vec<String>,
    pub calls: u64,
    pub failures: u64,
    pub breaker: &'static str,
    pub detail: String,
}

// ---------------------------------------------------------------------------
// 审计
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuditKind {
    Load,
    Unload,
    Call,
    Hook,
    Timeout,
    Trap,
    Denied,
    BreakerOpen,
    /// 组件通过 `host.log` 打的日志。
    Log,
    /// 组件通过 `host.call` 回调外部能力。
    Invoke,
    /// 实例重建（每次调用都新建，保留该档位以兼容既有事件流）。
    Reload,
}

#[derive(Debug, Clone)]
pub struct AuditEvent {
    pub component: String,
    pub kind: AuditKind,
    pub detail: String,
}

pub trait AuditSink: Send + Sync + 'static {
    fn record(&self, ev: &AuditEvent);
}

/// 默认丢弃。生产环境由装配层注入写到统一事件总线。
pub struct NullAudit;

impl AuditSink for NullAudit {
    fn record(&self, _ev: &AuditEvent) {}
}

// ---------------------------------------------------------------------------
// 配置与错误
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy)]
pub struct Limits {
    pub fuel: u64,
    pub max_memory_bytes: usize,
    pub call_timeout_ms: u64,
    pub hook_timeout_ms: u64,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            fuel: 1_000_000_000,
            max_memory_bytes: 128 * 1024 * 1024,
            call_timeout_ms: 30_000,
            hook_timeout_ms: 2_000,
        }
    }
}

#[derive(Clone, Default)]
pub struct HostConfig {
    pub limits: Limits,
    pub breaker: BreakerConfig,
    /// 用户侧能力**裁剪**（组件 id → 保留的能力名）。
    ///
    /// 语义是覆盖式：键不存在 → 用清单声明的全部；键存在 → 生效集 = 该列表 ∩
    /// 清单声明，**没列出的就是关闭**。写清单没有的能力不会提权。
    pub grants: BTreeMap<String, Vec<String>>,
}


#[derive(Debug, thiserror::Error)]
pub enum HostError {
    #[error("组件未安装或未启用：{0}")]
    NotLoaded(String),
    #[error("清单非法：{0}")]
    Manifest(#[from] manifest::ManifestError),
    #[error("组件实例化失败：{0}")]
    Instantiate(String),
    #[error("组件调用失败：{0}")]
    Call(String),
    #[error("组件超时（{0} ms）")]
    Timeout(u64),
    #[error("能力越权：{0}")]
    PermissionDenied(String),
    #[error("熔断中，请 {0:?} 后重试")]
    CircuitOpen(std::time::Duration),
    #[error("IO 错误：{0}")]
    Io(#[from] std::io::Error),
}

/// 一次调用的上下文快照（回合号 / 会话 / 工作区 / 授权面）。
///
/// 宿主不解析它，只是把它交给能力提供者——组件回调时，上层需要知道"这是哪个
/// 会话、哪个工作区、只读与否"。
#[derive(Debug, Clone, Default)]
pub struct CallScope {
    pub turn: u64,
    pub session_id: String,
    pub workspace_root: Option<PathBuf>,
    pub scope: Vec<String>,
    pub denylist: Vec<String>,
    pub read_only: bool,
}

// ---------------------------------------------------------------------------
// 宿主
// ---------------------------------------------------------------------------

struct Loaded {
    manifest: PluginManifest,
    world: World,
    /// 生效能力（清单 ∩ 用户授权）。
    caps: Vec<String>,
    tools: Vec<ToolSpec>,
    /// 组件声明的页面：每次工具调用成功后刷新，页面才是"活"的。
    views: RwLock<Vec<ComponentView>>,
    prompts: Vec<ComponentPromptSection>,
    component: WtComponent,
    hook_priority: i32,
    calls: AtomicU64,
    failures: AtomicU64,
    last_used: AtomicU64,
}

impl Loaded {
    fn caps(&self) -> Vec<String> {
        self.caps.clone()
    }
}

pub struct ComponentHost {
    cfg: HostConfig,
    loaded: RwLock<BTreeMap<String, Arc<Loaded>>>,
    breakers: Mutex<BTreeMap<String, Breaker>>,
    audit: Arc<dyn AuditSink>,
    host_call: Arc<dyn HostCall>,
    call: RwLock<CallScope>,
    started: Instant,
}

impl std::fmt::Debug for ComponentHost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let ids: Vec<String> = self
            .loaded
            .read()
            .map(|m| m.keys().cloned().collect())
            .unwrap_or_default();
        f.debug_struct("ComponentHost")
            .field("components", &ids)
            .field("uptime_ms", &self.started.elapsed().as_millis())
            .finish_non_exhaustive()
    }
}

impl ComponentHost {
    /// 不注入能力提供者的宿主：组件能装载、能跑纯逻辑，任何 `host.call` 都拒绝。
    pub fn new(cfg: HostConfig, audit: Arc<dyn AuditSink>) -> Result<Self, HostError> {
        Self::with_host_call(cfg, audit, Arc::new(NoHostCall))
    }

    pub fn with_host_call(
        cfg: HostConfig,
        audit: Arc<dyn AuditSink>,
        host_call: Arc<dyn HostCall>,
    ) -> Result<Self, HostError> {
        Ok(Self {
            cfg,
            loaded: RwLock::new(BTreeMap::new()),
            breakers: Mutex::new(BTreeMap::new()),
            audit,
            host_call,
            call: RwLock::new(CallScope::default()),
            started: Instant::now(),
        })
    }

    /// 设置本回合的授权范围与拒绝清单快照。
    ///
    /// 方向是**宿主告知组件**"你已经拿到什么范围"，不是组件申请。
    pub fn set_scope(&self, scope: Vec<String>, denied: Vec<String>) {
        let mut cur = self.call.write().unwrap();
        cur.scope = scope;
        cur.denylist = denied;
    }

    /// 进入新回合：刷新回合号与授权面。
    pub fn begin_turn(&self, turn: u64, scope: Vec<String>, denied: Vec<String>) {
        let mut cur = self.call.write().unwrap();
        cur.turn = turn;
        cur.scope = scope;
        cur.denylist = denied;
    }

    /// 进入一次调用：额外带工作区根 / 只读 / 会话 id。
    pub fn begin_call(&self, call: CallScope) {
        *self.call.write().unwrap() = call;
    }

    pub fn call_scope(&self) -> CallScope {
        self.call.read().unwrap().clone()
    }

    pub fn limits(&self) -> Limits {
        self.cfg.limits
    }

    /// 静态扫描：只读 custom section，不实例化组件。
    pub fn discover(&self, dir: &Path) -> std::io::Result<Vec<ScanItem>> {
        manifest::scan_dir(dir)
    }

    /// 装载一个组件：读清单 → 校验 → 裁剪能力 → 读工具/页面/提示词。
    pub fn load(&self, path: &Path) -> Result<String, HostError> {
        let wt_limits = WtLimits {
            fuel: self.cfg.limits.fuel,
            max_memory_bytes: self.cfg.limits.max_memory_bytes,
            timeout_ms: self.cfg.limits.call_timeout_ms,
        };
        let component = WtComponent::load(path, self.host_call.clone(), wt_limits)
            .map_err(HostError::Instantiate)?;

        let mut m = component.manifest.clone();
        if m.id.trim().is_empty() {
            m.id = path
                .file_stem()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_else(|| "component".into());
        }
        let world = manifest::validate(&m)?;

        // 能力裁剪：清单声明 ∩ 用户授权（覆盖式）。
        let declared = m.capabilities.clone();
        let caps: Vec<String> = match self.cfg.grants.get(&m.id) {
            Some(allow) => declared
                .iter()
                .filter(|c| allow.iter().any(|a| a == *c))
                .cloned()
                .collect(),
            None => declared.clone(),
        };
        if caps.len() != declared.len() {
            self.audit.record(&AuditEvent {
                component: m.id.clone(),
                kind: AuditKind::Load,
                detail: format!(
                    "能力被配置裁剪：{} → {}",
                    declared.join(","),
                    caps.join(",")
                ),
            });
        }

        // sandbox 档位是"能力下限"：`network` / `stateful` 表达"这个组件要出站"，
        // 网络类能力因此默认可用（真正的护栏是 net_hosts / net_ports / http_hosts，
        // 空 = 全拒）。`compute` 与 `full` 不给网络：本仓的 `full` 只表示
        // "带 ui/hooks 的内置组件"，不该因为带页面就顺带拿到出站能力。
        //
        // 为什么需要这条：windtoolkit 的组件按"主功能"声明能力，共享库
        // （`wt-core::net` / `auth` / `oob`）里的调用不会出现在 capabilities 里
        // —— 实测 14 个组件里有 3 个声明缺项。不补下限，用户会遇到
        // "装上了、工具在、一调就报越权"。
        //
        // `kv` / `fs` / `store` / `kb` 仍然只认声明：它们碰的是用户数据，
        // 不能靠档位默认给。
        let mut caps = caps;
        for cap in baseline_caps(&m.sandbox) {
            if !caps.iter().any(|c| c == cap) {
                caps.push((*cap).to_string());
            }
        }

        // 能力交给能力提供者登记：没登记的方法它一律拒（双层闸门）。
        self.host_call.grant(&m.id, &caps);

        let tools = component.tools.clone();
        let views = component.views();
        let prompts = component
            .prompt_sections()
            .into_iter()
            .map(|mut p| {
                p.component = m.id.clone();
                p
            })
            .collect::<Vec<_>>();
        for log in &component.logs {
            self.audit.record(&AuditEvent {
                component: m.id.clone(),
                kind: AuditKind::Log,
                detail: log.clone(),
            });
        }

        let id = m.id.clone();
        let tool_count = tools.len();
        let loaded = Arc::new(Loaded {
            world,
            caps,
            tools,
            views: RwLock::new(
                views
                    .into_iter()
                    .map(|mut v| {
                        v.component = id.clone();
                        v
                    })
                    .collect(),
            ),
            prompts,
            hook_priority: m.hook_priority,
            manifest: m,
            component,
            calls: AtomicU64::new(0),
            failures: AtomicU64::new(0),
            last_used: AtomicU64::new(0),
        });
        self.loaded.write().unwrap().insert(id.clone(), loaded);
        self.audit.record(&AuditEvent {
            component: id.clone(),
            kind: AuditKind::Load,
            detail: format!("{tool_count} 个工具"),
        });
        Ok(id)
    }

    /// 调一次组件工具。
    pub fn call(&self, id: &str, req: ComponentRequest) -> Result<ComponentReply, HostError> {
        let loaded = self
            .loaded
            .read()
            .unwrap()
            .get(id)
            .cloned()
            .ok_or_else(|| HostError::NotLoaded(id.to_string()))?;

        let now = Instant::now();
        {
            let mut bs = self.breakers.lock().unwrap();
            let b = bs
                .entry(id.to_string())
                .or_insert_with(|| Breaker::new(self.cfg.breaker.clone()));
            if !b.allows(now) {
                let left = b.retry_after(now).unwrap_or_default();
                self.audit.record(&AuditEvent {
                    component: id.to_string(),
                    kind: AuditKind::BreakerOpen,
                    detail: format!("剩余冷却 {left:?}"),
                });
                return Err(HostError::CircuitOpen(left));
            }
        }

        loaded.calls.fetch_add(1, Ordering::Relaxed);
        loaded
            .last_used
            .store(self.started.elapsed().as_millis() as u64, Ordering::Relaxed);

        let out = loaded.component.call(&req.tool, &req.args);
        match out {
            Ok(reply) => {
                self.breakers
                    .lock()
                    .unwrap()
                    .entry(id.to_string())
                    .and_modify(|b| b.record_ok());
                self.audit.record(&AuditEvent {
                    component: id.to_string(),
                    kind: AuditKind::Call,
                    detail: format!("{} -> ok ({} ms)", req.tool, reply.duration_ms),
                });
                // 工具改了自己的状态 → 页面要跟着变。只刷被调用的那个组件。
                self.refresh_views(&loaded);
                Ok(reply)
            }
            Err(e) => {
                loaded.failures.fetch_add(1, Ordering::Relaxed);
                self.breakers
                    .lock()
                    .unwrap()
                    .entry(id.to_string())
                    .and_modify(|b| b.record_failure(Instant::now()));
                self.audit.record(&AuditEvent {
                    component: id.to_string(),
                    kind: AuditKind::Call,
                    detail: format!("{} -> err: {e}", req.tool),
                });
                Err(HostError::Call(e))
            }
        }
    }

    fn refresh_views(&self, loaded: &Arc<Loaded>) {
        let fresh = loaded.component.views();
        if fresh.is_empty() {
            // 空表可能是"组件坏了"，也可能是"本来就没有页面"。
            // 已有页面的组件不该因为一次读失败就整页消失。
            return;
        }
        let id = loaded.manifest.id.clone();
        if let Ok(mut guard) = loaded.views.write() {
            *guard = fresh
                .into_iter()
                .map(|mut v| {
                    v.component = id.clone();
                    v
                })
                .collect();
        }
    }

    /// 投递检查点事件，返回聚合裁决。
    ///
    /// 顺序：`hook-priority` 升序（越小越先看到，deny 越早生效）。
    /// 熔断中 / trap / 超时一律按 `pass` 处理并写审计——**插件故障绝不能阻断
    /// 主循环**。只有带 `hooks` 导出的组件参与。
    pub fn emit(&self, ev: &PluginEvent) -> Decision {
        let mut targets: Vec<Arc<Loaded>> = self
            .loaded
            .read()
            .unwrap()
            .values()
            .filter(|l| l.component.full)
            .cloned()
            .collect();
        targets.sort_by_key(|l| (l.hook_priority, l.manifest.id.clone()));

        let mut decision = Decision::default();
        for l in targets {
            let id = l.manifest.id.clone();
            let now = Instant::now();
            let cooling = {
                let mut bs = self.breakers.lock().unwrap();
                let b = bs
                    .entry(id.clone())
                    .or_insert_with(|| Breaker::new(self.cfg.breaker.clone()));
                if b.allows(now) {
                    None
                } else {
                    b.retry_after(now)
                }
            };
            if let Some(left) = cooling {
                self.audit.record(&AuditEvent {
                    component: id.clone(),
                    kind: AuditKind::BreakerOpen,
                    detail: format!("钩子跳过，剩余冷却 {left:?}"),
                });
                continue;
            }

            match l.component.on_event(ev) {
                Ok(v) => {
                    let stop = matches!(v, Verdict::Deny(_));
                    if !matches!(v, Verdict::Pass) {
                        self.audit.record(&AuditEvent {
                            component: id.clone(),
                            kind: AuditKind::Hook,
                            detail: format!("{} -> {}", ev.kind.as_str(), v.label()),
                        });
                    }
                    self.breakers
                        .lock()
                        .unwrap()
                        .entry(id.clone())
                        .and_modify(|b| b.record_ok());
                    decision.apply(v);
                    if stop {
                        break;
                    }
                }
                Err(e) => {
                    l.failures.fetch_add(1, Ordering::Relaxed);
                    self.breakers
                        .lock()
                        .unwrap()
                        .entry(id.clone())
                        .and_modify(|b| b.record_failure(Instant::now()));
                    self.audit.record(&AuditEvent {
                        component: id.clone(),
                        kind: AuditKind::Hook,
                        detail: format!("钩子 {} 失败（按 pass 处理）：{e}", ev.kind.as_str()),
                    });
                }
            }
        }
        if decision.dropped > 0 {
            self.audit.record(&AuditEvent {
                component: "*".into(),
                kind: AuditKind::Hook,
                detail: format!("{} 条裁决因超出上限被丢弃", decision.dropped),
            });
        }
        decision
    }

    /// 组件的清单（装配层要 id/name/version 时用）。
    pub fn manifest(&self, id: &str) -> Option<PluginManifest> {
        self.loaded.read().unwrap().get(id).map(|l| l.manifest.clone())
    }

    pub fn tools(&self, id: &str) -> Result<Vec<ToolSpec>, HostError> {
        self.loaded
            .read()
            .unwrap()
            .get(id)
            .map(|l| l.tools.clone())
            .ok_or_else(|| HostError::NotLoaded(id.to_string()))
    }

    pub fn views(&self, id: &str) -> Result<Vec<ComponentView>, HostError> {
        self.loaded
            .read()
            .unwrap()
            .get(id)
            .map(|l| l.views.read().map(|v| v.clone()).unwrap_or_default())
            .ok_or_else(|| HostError::NotLoaded(id.to_string()))
    }

    /// 全部组件声明的页面（装配层每次刷新页面时调）。
    pub fn all_views(&self) -> Vec<ComponentView> {
        let mut out: Vec<ComponentView> = Vec::new();
        for l in self.loaded.read().unwrap().values() {
            if let Ok(v) = l.views.read() {
                out.extend(v.iter().cloned());
            }
        }
        out
    }

    pub fn capabilities(&self, id: &str) -> Option<Vec<String>> {
        self.loaded.read().unwrap().get(id).map(|l| l.caps())
    }

    pub fn prompt_sections(&self) -> Vec<ComponentPromptSection> {
        let mut out: Vec<ComponentPromptSection> = Vec::new();
        for l in self.loaded.read().unwrap().values() {
            out.extend(l.prompts.iter().cloned());
        }
        out.sort_by(|a, b| (a.order, &a.component).cmp(&(b.order, &b.component)));
        out
    }

    /// 组件通过 `session.note` 注入的上下文注记。
    ///
    /// wt 契约没有 session 接口，这条通道随之取消——保留空实现是为了不让
    /// 上层为"有没有注记"写分支。将来需要时用 `host.call` 的 `note` 方法补。
    pub fn drain_notes(&self) -> Vec<String> {
        Vec::new()
    }

    pub fn take_notes(&self, _id: &str) -> Vec<String> {
        Vec::new()
    }

    pub fn health(&self) -> Vec<Health> {
        let loaded = self.loaded.read().unwrap();
        let now = Instant::now();
        let mut breakers = self.breakers.lock().unwrap();
        loaded
            .values()
            .map(|l| {
                let state = breakers
                    .entry(l.manifest.id.clone())
                    .or_insert_with(|| Breaker::new(self.cfg.breaker.clone()))
                    .state(now);
                Health {
                    id: l.manifest.id.clone(),
                    world: l.world.as_str().to_string(),
                    caps: l.caps(),
                    calls: l.calls.load(Ordering::Relaxed),
                    failures: l.failures.load(Ordering::Relaxed),
                    breaker: match state {
                        BreakerState::Closed => "closed",
                        BreakerState::Open => "open",
                        BreakerState::HalfOpen => "half-open",
                    },
                    detail: format!("version={} tools={}", l.manifest.version, l.tools.len()),
                }
            })
            .collect()
    }

    pub fn unload(&self, id: &str) {
        if self.loaded.write().unwrap().remove(id).is_some() {
            self.audit.record(&AuditEvent {
                component: id.to_string(),
                kind: AuditKind::Unload,
                detail: String::new(),
            });
        }
        self.breakers.lock().unwrap().remove(id);
    }

    /// 复位某个组件的熔断计数（"我修好了，再试一次"）。
    ///
    /// 返回此前是否有熔断记录——没有时前端要说"本来就没熔断"，而不是假装成功。
    pub fn reset_breaker(&self, id: &str) -> bool {
        let removed = self.breakers.lock().unwrap().remove(id).is_some();
        self.audit.record(&AuditEvent {
            component: id.to_string(),
            kind: AuditKind::Reload,
            detail: if removed {
                "手动复位熔断".into()
            } else {
                "复位熔断：无熔断记录".into()
            },
        });
        removed
    }
}

/// 组件 id → 已装载工具名的映射（装配层建工具表时用）。
pub fn tool_owners(host: &ComponentHost) -> HashMap<String, String> {
    let mut out = HashMap::new();
    for (id, l) in host.loaded.read().unwrap().iter() {
        for t in &l.tools {
            out.insert(t.name.clone(), id.clone());
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 档位决定网络能力的下限，但**不该**决定用户数据能力。
    ///
    /// 这条守的是两个方向：`network` 组件不能因为漏声明就调不动 http（实测
    /// windtoolkit 的共享库调用不会出现在 capabilities 里）；`compute` / `full`
    /// 也不能因为档位就白拿文件能力。
    #[test]
    fn baseline_caps_follow_sandbox_but_never_grant_user_data() {
        assert_eq!(baseline_caps("compute"), &["audit", "sysinfo"]);

        let net = baseline_caps("network");
        for cap in ["http", "tcp", "udp", "dns", "tls", "audit", "sysinfo"] {
            assert!(net.contains(&cap), "network 应含 {cap}");
        }
        for cap in ["kv", "fs", "store", "kb", "session", "job"] {
            assert!(!net.contains(&cap), "network 不该默认给 {cap}");
        }

        let st = baseline_caps("stateful");
        for cap in ["tcp_stream", "session", "job", "wordlist", "listen", "tls_identity"] {
            assert!(st.contains(&cap), "stateful 应含 {cap}");
        }

        // 本仓的 full = 带 ui/hooks 的内置组件，不是"全能力"。
        let full = baseline_caps("full");
        assert!(!full.contains(&"http"), "full 不该因为带页面就获得出站能力");
        assert_eq!(full, &["audit", "sysinfo"]);
    }
}
