//! 运行层：Wasmtime 实例化、linker 裁剪、限额、熔断、调用。
//!
//! 安全性由三件事保证，全部是"默认拒绝"：
//! 1. linker 只注册该 world 声明过的 import，没注册的 import 在**实例化阶段**就失败；
//! 2. **完全不链 WASI**（不引 `wasmtime-wasi`）：没有 sockets / filesystem / env，
//!    组件触达外部世界只能走 `wpa:host/*`，由宿主逐次判权；
//! 3. 每次调用设 fuel + epoch deadline + 线性内存上限，超限 trap 而不杀线程。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use wasmtime::component::{Component, Linker, Resource, ResourceTable};
use wasmtime::{Config, Engine, Store, StoreLimits, StoreLimitsBuilder};

use crate::breaker::{Breaker, BreakerConfig, BreakerState};
use crate::hook::{Decision, EventKind, PluginEvent, Verdict};
use crate::manifest::{self, PluginManifest, ScanItem, World};
use crate::policy::CapabilitySet;
use crate::services::{ComponentServices, ExecRequest, FsPolicy, HttpRequest, NoServices};
use crate::{HostError, Limits};

/// 宿主侧生成的组件绑定。
///
/// base 与 standard 各一套：组件导出面不同（standard 多一个 `hooks`），
/// 不能用同一套绑定实例化——那样 base 组件会因为缺少 export 而失败。
pub mod bindings {
    wasmtime::component::bindgen!({
        path: "../../wit",
        world: "base-plugin",
    });
}

/// standard world 的绑定：额外导出 `hooks`，额外 import `session`。
///
/// `imports: { default: trappable }` 让 bindgen 为 `session` 生成 trait，
/// 由本模块 `impl`；不实现就编不过——这是刻意的，避免"忘了实现导致静默 trap"。
pub mod bindings_std {
    wasmtime::component::bindgen!({
        path: "../../wit",
        world: "standard-plugin",
        imports: { default: trappable },
        // 资源 rep 默认会被生成成 `pub enum TurnContext {}`（不可构造），
        // 宿主必须提供自己的 rep 类型，否则 `current()` 根本造不出句柄。
        with: { "windpencil:wpa/session.turn-context": crate::host::TurnContext },
    });
}

/// full world 的绑定：在 standard 之上多六个能力 import。
///
/// 注意：链接时**六个全注册**——组件是按 `full-plugin` world 编译的，
/// 少注册任何一个都会在实例化阶段失败（import 未定义）。
/// 真正的"给不给"在调用时由 `ComponentServices` 的默认实现兜底（一律拒绝），
/// 因此"注册了但没提供者"= 调用报错，而不是越权。
pub mod bindings_full {
    wasmtime::component::bindgen!({
        path: "../../wit",
        world: "full-plugin",
        imports: { default: trappable },
        with: { "windpencil:wpa/session.turn-context": crate::host::TurnContext },
    });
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
    /// 组件通过 `host/log` 打的日志（统一进事件总线，不再有第二套日志）。
    Log,
    /// 组件通过 `host/tools.invoke` 回调核心工具。
    Invoke,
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

/// 默认丢弃。生产环境由 wpa-core 注入写到统一事件总线。
pub struct NullAudit;

impl AuditSink for NullAudit {
    fn record(&self, _ev: &AuditEvent) {}
}

// ---------------------------------------------------------------------------
// 宿主配置
// ---------------------------------------------------------------------------

#[derive(Clone)]
pub struct HostConfig {
    pub limits: Limits,
    pub breaker: BreakerConfig,
    /// epoch 递增间隔。超时精度 ≈ 该值；越小越精确、CPU 唤醒越多。
    pub epoch_tick: Duration,
    /// 用户侧额外授权（组件 id -> 能力名）。只能在 world 上限内生效。
    pub grants: BTreeMap<String, Vec<String>>,
    /// 文件访问策略。默认零授权根 = 拒绝全部文件访问（fail-closed）。
    pub fs: FsPolicy,
    /// 组件 kv 落盘目录。`None` = 只在内存里活着，重启即丢（测试/临时场景）。
    /// 生产由上层指到 `data/components`，每个组件一个 `<id>.json`。
    pub kv_dir: Option<PathBuf>,
}

impl Default for HostConfig {
    fn default() -> Self {
        Self {
            limits: Limits::default(),
            breaker: BreakerConfig::default(),
            // 5ms：钩子 2s 超时的判定误差可接受，空闲时开销极低。
            epoch_tick: Duration::from_millis(5),
            grants: BTreeMap::new(),
            fs: FsPolicy::default(),
            kv_dir: None,
        }
    }
}

// ---------------------------------------------------------------------------
// Store 数据
// ---------------------------------------------------------------------------

pub struct ComponentState {
    limits: StoreLimits,
    /// 组件私有 kv（落盘到 `<kv_dir>/<id>.json`，命名空间天然按文件隔离）。
    pub kv: BTreeMap<String, String>,
    /// 组件 id：能力调用要带上去，让服务提供方能按组件做二次白名单。
    component_id: String,
    /// 本组件自己注册的工具名（装载时缓存）。
    ///
    /// 缓存而不是现场调 `tools()`：`invoke` 发生时本组件的 Store 正被持锁，
    /// 再回调 `tools()` 会自锁死。缓存也让"禁止调用自己的工具"这句判据可 O(n) 判定。
    own_tools: Vec<String>,
    /// 当前是否身处钩子投递中。钩子里回调工具必然重入同一把 Store 锁 → 死锁，
    /// 因此直接拒绝（这是 D2 的落地方式：不禁用分 Store，而是禁止同组件重入）。
    in_hook: bool,
    /// 工具回调的全局深度计数（与宿主共享）。上限 1。
    depth: Arc<AtomicU32>,
    /// 能力提供者（上层注入；默认 `NoServices` = 全拒）。
    services: Arc<dyn ComponentServices>,
    /// 文件访问策略快照。
    fs: FsPolicy,
    /// kv 落盘文件路径。`None` = 纯内存。
    kv_path: Option<PathBuf>,
    /// 审计出口。`log` 能力直接走它，避免再引一套日志体系。
    audit: Arc<dyn AuditSink>,
    /// 当前回合序号，0 表示不在回合内。
    turn: u64,
    /// 本回合授权范围只读快照。由宿主强制拦截，插件只能读来分流/提示。
    scope: Vec<String>,
    /// 拒绝清单快照，优先级高于 scope。
    denied: Vec<String>,
    /// 本回合被注入的上下文注记，宿主决定放进上下文的哪个位置。
    notes: Vec<String>,
    /// `turn-context` 资源句柄表。每次进入回合重置，避免句柄跨回合残留。
    table: ResourceTable,
}

/// `ComponentState` 的构造参数：字段太多，用结构体避免位置参数错位。
struct StateCtx {
    id: String,
    services: Arc<dyn ComponentServices>,
    fs: FsPolicy,
    depth: Arc<AtomicU32>,
    kv_path: Option<PathBuf>,
    audit: Arc<dyn AuditSink>,
}

/// `turn-context` 的宿主侧 rep。
///
/// 只记创建时的回合号：组件若在回合结束后继续持有句柄，宿主能识别"陈旧句柄"，
/// 而不是默默把操作作用到新回合上。真正的会话状态在 `ComponentState`。
pub struct TurnContext {
    turn: u64,
}

impl ComponentState {
    fn new(limits: StoreLimits, ctx: StateCtx) -> Self {
        let kv = ctx
            .kv_path
            .as_deref()
            .and_then(|p| std::fs::read(p).ok())
            .and_then(|b| serde_json::from_slice::<BTreeMap<String, String>>(&b).ok())
            .unwrap_or_default();
        Self {
            limits,
            kv,
            component_id: ctx.id,
            own_tools: Vec::new(),
            in_hook: false,
            depth: ctx.depth,
            services: ctx.services,
            fs: ctx.fs,
            kv_path: ctx.kv_path,
            audit: ctx.audit,
            turn: 0,
            scope: Vec::new(),
            denied: Vec::new(),
            notes: Vec::new(),
            table: ResourceTable::new(),
        }
    }

    /// kv 落盘。失败要回报给组件——静默丢失会让组件以为设置已生效。
    fn kv_persist(&self) -> Result<(), String> {
        let Some(p) = &self.kv_path else {
            return Ok(());
        };
        if let Some(dir) = p.parent() {
            std::fs::create_dir_all(dir).map_err(|e| format!("kv 目录不可写：{e}"))?;
        }
        let body = serde_json::to_vec(&self.kv).map_err(|e| format!("kv 序列化失败：{e}"))?;
        std::fs::write(p, body).map_err(|e| format!("kv 落盘失败：{e}"))
    }

    fn begin_turn(&mut self, turn: u64, scope: &[String], denied: &[String]) {
        // 只有回合号真的变了才清注记：同一回合内的多个检查点应该共享一份注记，
        // 否则 before-tool 与 turn-end 注入的上下文会互相覆盖。
        if turn != self.turn {
            self.notes.clear();
        }
        self.turn = turn;
        self.scope.clear();
        self.scope.extend_from_slice(scope);
        self.denied.clear();
        self.denied.extend_from_slice(denied);
        // 每个检查点换一张表：上一检查点的句柄随之失效，杜绝跨检查点复用。
        self.table = ResourceTable::new();
    }
}

/// `session` 的实际实现放在固有方法上：standard 与 full 两套绑定是**名义不同**
/// 的类型，但 `Resource<TurnContext>` 是同一类型，因此逻辑只需写一份，
/// 两个 trait impl 各自转调即可（避免两套 world 的实现漂移）。
impl ComponentState {
    fn session_current(&mut self) -> Result<Option<Resource<TurnContext>>, wasmtime::Error> {
        if self.turn == 0 {
            // 不在回合内（describe / settings / 静态装配阶段）：如实返回 none，
            // 而不是造一个 turn=0 的假上下文。
            return Ok(None);
        }
        let rep = self.table.push(TurnContext { turn: self.turn })?;
        Ok(Some(rep))
    }

    fn session_get(&mut self, key: &str) -> Option<String> {
        self.kv.get(key).cloned()
    }

    fn session_set(&mut self, key: String, value: String) {
        self.kv.insert(key, value);
    }

    fn session_note(&mut self, text: String) {
        self.notes.push(text);
    }

    fn session_turn(&mut self, self_: &Resource<TurnContext>) -> u64 {
        // 陈旧句柄返回 0：让组件自己发现"我拿的是上一回合的上下文"。
        match self.table.get(self_) {
            Ok(t) => t.turn,
            Err(_) => 0,
        }
    }
}

impl bindings_std::windpencil::wpa::session::Host for ComponentState {
    fn current(&mut self) -> Result<Option<Resource<TurnContext>>, wasmtime::Error> {
        self.session_current()
    }
}

impl bindings_full::windpencil::wpa::session::Host for ComponentState {
    fn current(&mut self) -> Result<Option<Resource<TurnContext>>, wasmtime::Error> {
        self.session_current()
    }
}

impl bindings_std::windpencil::wpa::session::HostTurnContext for ComponentState {
    fn get(
        &mut self,
        _self_: Resource<TurnContext>,
        key: String,
    ) -> Result<Option<String>, wasmtime::Error> {
        Ok(self.session_get(&key))
    }

    fn set(
        &mut self,
        _self_: Resource<TurnContext>,
        key: String,
        value: String,
    ) -> Result<(), wasmtime::Error> {
        self.session_set(key, value);
        Ok(())
    }

    fn note(&mut self, _self_: Resource<TurnContext>, text: String) -> Result<(), wasmtime::Error> {
        self.session_note(text);
        Ok(())
    }

    fn scope(&mut self, _self_: Resource<TurnContext>) -> Result<Vec<String>, wasmtime::Error> {
        Ok(self.scope.clone())
    }

    fn denied(&mut self, _self_: Resource<TurnContext>) -> Result<Vec<String>, wasmtime::Error> {
        Ok(self.denied.clone())
    }

    fn turn(&mut self, self_: Resource<TurnContext>) -> Result<u64, wasmtime::Error> {
        Ok(self.session_turn(&self_))
    }

    fn drop(&mut self, rep: Resource<TurnContext>) -> Result<(), wasmtime::Error> {
        // 每回合结束宿主会整表替换，这里只需正常回收，避免同一回合内反复取上下文时泄漏。
        self.table.delete(rep)?;
        Ok(())
    }
}

impl bindings_full::windpencil::wpa::session::HostTurnContext for ComponentState {
    fn get(
        &mut self,
        _self_: Resource<TurnContext>,
        key: String,
    ) -> Result<Option<String>, wasmtime::Error> {
        Ok(self.session_get(&key))
    }

    fn set(
        &mut self,
        _self_: Resource<TurnContext>,
        key: String,
        value: String,
    ) -> Result<(), wasmtime::Error> {
        self.session_set(key, value);
        Ok(())
    }

    fn note(&mut self, _self_: Resource<TurnContext>, text: String) -> Result<(), wasmtime::Error> {
        self.session_note(text);
        Ok(())
    }

    fn scope(&mut self, _self_: Resource<TurnContext>) -> Result<Vec<String>, wasmtime::Error> {
        Ok(self.scope.clone())
    }

    fn denied(&mut self, _self_: Resource<TurnContext>) -> Result<Vec<String>, wasmtime::Error> {
        Ok(self.denied.clone())
    }

    fn turn(&mut self, self_: Resource<TurnContext>) -> Result<u64, wasmtime::Error> {
        Ok(self.session_turn(&self_))
    }

    fn drop(&mut self, rep: Resource<TurnContext>) -> Result<(), wasmtime::Error> {
        self.table.delete(rep)?;
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// full world 的六个能力 import
// ---------------------------------------------------------------------------
//
// 全部是"宿主闸门"：组件能做什么由这里逐次决定，而不是由它能 import 什么决定。
// `ComponentServices` 的默认实现一律拒绝，所以"没注入提供者"永远等于"没能力"。

use bindings_full::windpencil::wpa::types::ToolError as WitToolError;

fn denied(msg: impl Into<String>) -> WitToolError {
    WitToolError::PermissionDenied(msg.into())
}

/// `types` 作为 import 出现时（full world 的六个接口都 `use types.{tool-error}`），
/// bindgen 会要求宿主实现它的 `Host` trait。它没有函数，只承载错误类型转换钩子。
impl bindings_full::windpencil::wpa::types::Host for ComponentState {}

/// 把"业务结果"抬成 `trappable` 形式。
///
/// `imports: { default: trappable }` 让每个 import 函数都返回
/// `Result<WIT 返回值, wasmtime::Error>`；WIT 返回值为 `result<a, e>` 时就成了
/// 两层 `Result`。宿主侧不会 trap（逻辑错误一律走 `tool-error`），因此外层恒 `Ok`。
fn trap<T>(r: Result<T, WitToolError>) -> Result<Result<T, WitToolError>, wasmtime::Error> {
    Ok(r)
}

impl ComponentState {
    fn fs_read(&mut self, path: &str) -> Result<Vec<u8>, WitToolError> {
        let real = self.fs.resolve_read(path).map_err(denied)?;
        std::fs::read(&real).map_err(|e| WitToolError::Runtime(e.to_string()))
    }

    fn fs_write(&mut self, path: &str, data: &[u8]) -> Result<(), WitToolError> {
        let real = self.fs.resolve_write(path).map_err(denied)?;
        std::fs::write(&real, data).map_err(|e| WitToolError::Runtime(e.to_string()))
    }

    fn fs_list_dir(&mut self, dir: &str) -> Result<Vec<String>, WitToolError> {
        let real = self.fs.resolve_dir(dir).map_err(denied)?;
        let mut out = Vec::new();
        let rd = std::fs::read_dir(&real).map_err(|e| WitToolError::Runtime(e.to_string()))?;
        for entry in rd.flatten() {
            if let Some(name) = entry.file_name().to_str() {
                out.push(name.to_string());
            }
        }
        out.sort();
        Ok(out)
    }

    fn fs_stat(&mut self, path: &str) -> Result<Option<u64>, WitToolError> {
        // 不存在就如实返回 none，而不是把"不存在"报成越权。
        if !Path::new(path).exists() {
            return Ok(None);
        }
        let real = self.fs.resolve_read(path).map_err(denied)?;
        let meta = std::fs::metadata(&real).map_err(|e| WitToolError::Runtime(e.to_string()))?;
        Ok(Some(meta.len()))
    }
}

impl bindings_full::windpencil::wpa::log::Host for ComponentState {
    fn log(
        &mut self,
        level: bindings_full::windpencil::wpa::log::Level,
        message: String,
    ) -> Result<(), wasmtime::Error> {
        use bindings_full::windpencil::wpa::log::Level as L;
        let lv = match level {
            L::Debug => "debug",
            L::Info => "info",
            L::Warn => "warn",
            L::Error => "error",
        };
        // 组件日志统一进审计总线：UI 一处可见，不再有"某个组件的日志看不到"。
        self.audit.record(&AuditEvent {
            component: self.component_id.clone(),
            kind: AuditKind::Log,
            detail: format!("[{lv}] {message}"),
        });
        Ok(())
    }
}

impl bindings_full::windpencil::wpa::kv::Host for ComponentState {
    fn get(
        &mut self,
        key: String,
    ) -> Result<Result<Option<String>, WitToolError>, wasmtime::Error> {
        trap(Ok(self.kv.get(&key).cloned()))
    }

    fn set(&mut self, key: String, value: String) -> Result<Result<(), WitToolError>, wasmtime::Error> {
        self.kv.insert(key, value);
        // 落盘失败必须回报：否则组件以为设置生效，重启后才发现丢了。
        trap(self.kv_persist().map_err(WitToolError::Runtime))
    }

    fn delete(&mut self, key: String) -> Result<Result<(), WitToolError>, wasmtime::Error> {
        self.kv.remove(&key);
        trap(self.kv_persist().map_err(WitToolError::Runtime))
    }

    fn list_keys(&mut self) -> Result<Result<Vec<String>, WitToolError>, wasmtime::Error> {
        trap(Ok(self.kv.keys().cloned().collect()))
    }
}

impl bindings_full::windpencil::wpa::http::Host for ComponentState {
    fn fetch(
        &mut self,
        req: bindings_full::windpencil::wpa::http::Request,
    ) -> Result<
        Result<bindings_full::windpencil::wpa::http::Response, WitToolError>,
        wasmtime::Error,
    > {
        trap(
            self.services
                .http(
                    &self.component_id,
                    HttpRequest {
                        method: req.method,
                        url: req.url,
                        headers: req.headers,
                        body: req.body,
                        timeout_ms: req.timeout_ms,
                    },
                )
                .map(|out| bindings_full::windpencil::wpa::http::Response {
                    status: out.status,
                    headers: out.headers,
                    body: out.body,
                    truncated: out.truncated,
                })
                .map_err(WitToolError::Runtime),
        )
    }
}

impl bindings_full::windpencil::wpa::filesystem::Host for ComponentState {
    fn read(
        &mut self,
        path: String,
    ) -> Result<Result<Vec<u8>, WitToolError>, wasmtime::Error> {
        trap(self.fs_read(&path))
    }

    fn write(
        &mut self,
        path: String,
        data: Vec<u8>,
    ) -> Result<Result<(), WitToolError>, wasmtime::Error> {
        trap(self.fs_write(&path, &data))
    }

    fn list_dir(
        &mut self,
        dir: String,
    ) -> Result<Result<Vec<String>, WitToolError>, wasmtime::Error> {
        trap(self.fs_list_dir(&dir))
    }

    fn stat(
        &mut self,
        path: String,
    ) -> Result<Result<Option<u64>, WitToolError>, wasmtime::Error> {
        trap(self.fs_stat(&path))
    }
}

impl bindings_full::windpencil::wpa::process::Host for ComponentState {
    fn exec(
        &mut self,
        req: bindings_full::windpencil::wpa::process::ExecRequest,
    ) -> Result<
        Result<bindings_full::windpencil::wpa::process::ExecResult, WitToolError>,
        wasmtime::Error,
    > {
        trap(
            self.services
                .exec(
                    &self.component_id,
                    ExecRequest {
                        program: req.program,
                        args: req.args,
                        cwd: req.cwd,
                        timeout_ms: req.timeout_ms,
                    },
                )
                .map(|out| bindings_full::windpencil::wpa::process::ExecResult {
                    status: out.status,
                    stdout: out.stdout,
                    stderr: out.stderr,
                    truncated: out.truncated,
                })
                .map_err(WitToolError::Runtime),
        )
    }
}

impl bindings_full::windpencil::wpa::tools::Host for ComponentState {
    fn invoke(
        &mut self,
        name: String,
        args: String,
    ) -> Result<
        Result<bindings_full::windpencil::wpa::types::ToolReply, WitToolError>,
        wasmtime::Error,
    > {
        // 三道闸门，顺序即优先级：
        // 1) 钩子内不许回调工具——钩子投递时本组件 Store 已持锁，回调必定死锁；
        // 2) 不许调自己的工具——同样会重入同一把锁；
        // 3) 全局深度上限 1——防止 A→B→A 这类跨组件递归。
        if self.in_hook {
            return trap(Err(denied(format!(
                "{}: 钩子内禁止回调工具（会重入同一 Store）",
                self.component_id
            ))));
        }
        if self.own_tools.iter().any(|t| t == &name) {
            return trap(Err(denied(format!(
                "{}: 不得调用自己注册的工具 `{name}`",
                self.component_id
            ))));
        }
        let guard = match crate::services::DepthGuard::enter(self.depth.clone()) {
            Ok(g) => g,
            Err(e) => return trap(Err(denied(e))),
        };

        self.audit.record(&AuditEvent {
            component: self.component_id.clone(),
            kind: AuditKind::Invoke,
            detail: format!("-> {name}"),
        });
        let out = self
            .services
            .invoke(&self.component_id, &name, &args)
            .map(to_wit_reply_full)
            .map_err(WitToolError::Runtime);
        drop(guard);
        trap(out)
    }

    fn list_tools(
        &mut self,
    ) -> Result<Vec<bindings_full::windpencil::wpa::types::ToolSpec>, wasmtime::Error> {
        // 过滤掉自己注册的工具：列表里出现自己，等于给递归留了个入口。
        Ok(self
            .services
            .tools(&self.component_id)
            .into_iter()
            .filter(|t| !self.own_tools.iter().any(|o| o == &t.name))
            .map(|t| bindings_full::windpencil::wpa::types::ToolSpec {
                name: t.name,
                brief: t.brief,
                description: t.description,
                input_schema: t.input_schema,
                capabilities: t.capabilities,
                risk: to_wit_risk_full(&t.risk),
                concurrency_safe: true,
            })
            .collect())
    }
}

/// 校验组件的实际 import 面是否与清单声明的 world 相符。
///
/// 这是**静态对账**：不实例化、不执行组件代码，只读类型信息。
/// 规则（双向 fail-closed）：
/// - base 必须零 import（多一个就说明它在伸手）；
/// - standard 必须且只能 import `session`；
/// - full 必须把六个能力接口全 import（少一个就说明清单虚报）；
/// - **任何 `wasi:` import 一律拒绝**：宿主没有 WASI，出现即无法实例化，
///   提前报清楚比运行时"缺少 import"更好排查。
fn check_world_imports(
    component: &Component,
    engine: &Engine,
    world: World,
    id: &str,
) -> Result<(), HostError> {
    let ty = component.component_type();
    let imports: Vec<String> = ty
        .imports(engine)
        .map(|(name, _)| name.to_string())
        .collect();

    let bad = |msg: String| HostError::Manifest(crate::manifest::ManifestError::Invalid(msg));

    if let Some(w) = imports.iter().find(|n| n.starts_with("wasi:")) {
        return Err(bad(format!(
            "{id}: 组件 import 了 `{w}`，宿主不提供任何 WASI 能力（base/standard/full 都不给）"
        )));
    }

    // 名字形如 `windpencil:wpa/session@1.0.0`：按"包路径 + 接口名"前缀匹配，
    // 不断言具体版本号（易变层 wpa-ext 将来允许并存）。
    let has = |iface: &str| {
        imports
            .iter()
            .any(|n| n.starts_with(&format!("windpencil:wpa/{iface}")))
    };
    // `types` 只是类型定义（`core` 的签名 `use types.*` 会把它带成 import），
    // 它没有任何函数，因而不构成能力面。**只对 base 有意义**：
    // 除了 types，base 组件不该 import 任何东西。
    let meaningful: Vec<&String> = imports
        .iter()
        .filter(|n| !n.starts_with("windpencil:wpa/types"))
        .collect();
    const ABILITY: [&str; 6] = ["log", "kv", "http", "filesystem", "process", "tools"];

    match world {
        World::Base => {
            if let Some(n) = meaningful.first() {
                return Err(bad(format!(
                    "{id}: 清单声明 world=base（除 types 外零 import），但组件 import 了 `{n}`"
                )));
            }
        }
        World::Standard => {
            if !has("session") {
                return Err(bad(format!(
                    "{id}: 清单声明 world=standard，但组件没有 import session"
                )));
            }
            if let Some(w) = ABILITY.iter().find(|i| has(i)) {
                return Err(bad(format!(
                    "{id}: 清单声明 world=standard，但组件 import 了能力接口 `{w}`（需升级 world）"
                )));
            }
        }
        World::Full => {
            if !has("session") {
                return Err(bad(format!(
                    "{id}: 清单声明 world=full，但组件没有 import session"
                )));
            }
            if let Some(missing) = ABILITY.iter().find(|i| !has(i)) {
                return Err(bad(format!(
                    "{id}: 清单声明 world=full，但组件没有 import `{missing}`（清单与二进制不符）"
                )));
            }
        }
    }
    Ok(())
}

/// 把 WIT 的 `risk-tier` 映射成契约里的小写字符串。
/// 不能用 Debug：`RiskTier::None` 小写化后是 `risktier::none`，与 `none` 不符。
fn risk_name(r: bindings::windpencil::wpa::types::RiskTier) -> &'static str {
    use bindings::windpencil::wpa::types::RiskTier as R;
    match r {
        R::None => "none",
        R::Low => "low",
        R::Medium => "medium",
        R::High => "high",
        R::Critical => "critical",
    }
}

/// standard world 绑定里的同名枚举（名义不同类型，需单独映射）。
fn risk_name_std(r: bindings_std::windpencil::wpa::types::RiskTier) -> &'static str {
    use bindings_std::windpencil::wpa::types::RiskTier as R;
    match r {
        R::None => "none",
        R::Low => "low",
        R::Medium => "medium",
        R::High => "high",
        R::Critical => "critical",
    }
}

/// full world 的同名枚举（第三套名义类型）。
fn risk_name_full(r: bindings_full::windpencil::wpa::types::RiskTier) -> &'static str {
    use bindings_full::windpencil::wpa::types::RiskTier as R;
    match r {
        R::None => "none",
        R::Low => "low",
        R::Medium => "medium",
        R::High => "high",
        R::Critical => "critical",
    }
}

/// 字符串 -> full 绑定的风险枚举。无法识别取 `high`：宁多要一次审批。
fn to_wit_risk_full(s: &str) -> bindings_full::windpencil::wpa::types::RiskTier {
    use bindings_full::windpencil::wpa::types::RiskTier as R;
    match s {
        "none" => R::None,
        "low" => R::Low,
        "medium" => R::Medium,
        "high" => R::High,
        "critical" => R::Critical,
        _ => R::High,
    }
}

/// 宿主内部回复 -> full 绑定的 `tool-reply`（`tools.invoke` 的返回值）。
fn to_wit_reply_full(reply: ComponentReply) -> bindings_full::windpencil::wpa::types::ToolReply {
    let detail = reply.detail.map(|d| match d {
        DetailBody::Text(s) => bindings_full::windpencil::wpa::types::DetailBody::Text(s),
        DetailBody::Json(s) => bindings_full::windpencil::wpa::types::DetailBody::Json(s),
        DetailBody::FileRef(f) => {
            bindings_full::windpencil::wpa::types::DetailBody::FileRef(
                bindings_full::windpencil::wpa::types::FileRef {
                    path: f.path,
                    mime: f.mime,
                    bytes: f.bytes,
                },
            )
        }
    });
    bindings_full::windpencil::wpa::types::ToolReply {
        ok: reply.ok,
        summary: reply.summary,
        detail,
        duration_ms: reply.duration_ms,
    }
}

/// 单次调用结果里的指标，供 UI「组件」页展示健康度。
#[derive(Debug, Clone, Default)]
pub struct Health {
    pub id: String,
    pub world: String,
    pub calls: u64,
    pub failures: u64,
    pub breaker: &'static str,
    pub detail: String,
}

/// 已实例化的组件。三套 world 的导出面不同，必须分型持有：
/// base 只有 `core`，standard 额外有 `hooks`，full 再额外有六个能力 import。
enum Instance {
    Base(bindings::BasePlugin),
    Standard(bindings_std::StandardPlugin),
    Full(bindings_full::FullPlugin),
}

impl Instance {
    fn tools(&self, store: &mut Store<ComponentState>) -> Result<Vec<ComponentToolSpec>, HostError> {
        // 三套绑定生成的 ToolSpec 是名义不同的类型，必须分别转换。
        match self {
            Instance::Base(b) => {
                let list = b
                    .windpencil_wpa_core()
                    .call_tools(store)
                    .map_err(|e| HostError::Call(e.to_string()))?;
                Ok(list
                    .into_iter()
                    .map(|t| ComponentToolSpec {
                        name: t.name,
                        brief: t.brief,
                        description: t.description,
                        input_schema: t.input_schema,
                        capabilities: t.capabilities,
                        risk: risk_name(t.risk).to_string(),
                    })
                    .collect())
            }
            Instance::Standard(s) => {
                let list = s
                    .windpencil_wpa_core()
                    .call_tools(store)
                    .map_err(|e| HostError::Call(e.to_string()))?;
                Ok(list
                    .into_iter()
                    .map(|t| ComponentToolSpec {
                        name: t.name,
                        brief: t.brief,
                        description: t.description,
                        input_schema: t.input_schema,
                        capabilities: t.capabilities,
                        risk: risk_name_std(t.risk).to_string(),
                    })
                    .collect())
            }
            Instance::Full(f) => {
                let list = f
                    .windpencil_wpa_core()
                    .call_tools(store)
                    .map_err(|e| HostError::Call(e.to_string()))?;
                Ok(list
                    .into_iter()
                    .map(|t| ComponentToolSpec {
                        name: t.name,
                        brief: t.brief,
                        description: t.description,
                        input_schema: t.input_schema,
                        capabilities: t.capabilities,
                        risk: risk_name_full(t.risk).to_string(),
                    })
                    .collect())
            }
        }
    }
}

/// `tools()` 的中间形态，供 `ToolSpec` 与内部复用。
struct ComponentToolSpec {
    name: String,
    brief: String,
    description: String,
    input_schema: String,
    capabilities: Vec<String>,
    risk: String,
}

struct Loaded {
    manifest: PluginManifest,
    world: World,
    caps: CapabilitySet,
    store: Mutex<Store<ComponentState>>,
    instance: Instance,
    /// 钩子投递顺序：升序，越小越先看到事件（因此 deny 越早生效）。
    hook_priority: AtomicI32,
    last_used: AtomicU64,
    calls: AtomicU64,
    failures: AtomicU64,
}

// ---------------------------------------------------------------------------
// 宿主
// ---------------------------------------------------------------------------

pub struct ComponentHost {
    engine: Engine,
    cfg: HostConfig,
    loaded: RwLock<BTreeMap<String, Arc<Loaded>>>,
    breakers: Mutex<BTreeMap<String, Breaker>>,
    audit: Arc<dyn AuditSink>,
    /// 能力提供者。没注入即 `NoServices`（全拒）。
    services: Arc<dyn ComponentServices>,
    /// 工具回调的全局深度（跨组件共享），上限 1。
    depth: Arc<AtomicU32>,
    /// 本回合授权范围 / 拒绝清单的只读快照，投递给 `turn-context`。
    /// 由核心在回合开始时设置；插件读到的永远是宿主给的，不是自己声明的。
    scope: RwLock<(Vec<String>, Vec<String>)>,
    stop_epoch: Arc<AtomicBool>,
    epoch_handle: Option<std::thread::JoinHandle<()>>,
    started: Instant,
}

impl ComponentHost {
    /// 不注入任何能力提供者的宿主：full 组件能装载、能跑纯逻辑，
    /// 但 http/process/tools 一律报"未安装提供者"。
    pub fn new(cfg: HostConfig, audit: Arc<dyn AuditSink>) -> Result<Self, HostError> {
        Self::with_services(cfg, audit, Arc::new(NoServices))
    }

    /// 注入能力提供者。上层（`wpa-core`）用它把真实 http / 进程 / 工具表接进来。
    pub fn with_services(
        cfg: HostConfig,
        audit: Arc<dyn AuditSink>,
        services: Arc<dyn ComponentServices>,
    ) -> Result<Self, HostError> {
        let mut wcfg = Config::new();
        // 组件模型是默认能力，但显式打开便于审计"我们依赖了哪些开关"。
        wcfg.wasm_component_model(true);
        wcfg.consume_fuel(true);
        wcfg.epoch_interruption(true);

        let engine = Engine::new(&wcfg).map_err(|e| HostError::Instantiate(e.to_string()))?;

        // epoch 线程：唯一职责是周期性推进，让超时能中断死循环。
        let stop = Arc::new(AtomicBool::new(false));
        let engine_for_thread = engine.clone();
        let tick = cfg.epoch_tick;
        let stop_for_thread = stop.clone();
        let handle = std::thread::Builder::new()
            .name("wpa-wasm-epoch".into())
            .spawn(move || {
                while !stop_for_thread.load(Ordering::Relaxed) {
                    std::thread::sleep(tick);
                    engine_for_thread.increment_epoch();
                }
            })
            .map_err(HostError::Io)?;

        Ok(Self {
            engine,
            cfg,
            loaded: RwLock::new(BTreeMap::new()),
            breakers: Mutex::new(BTreeMap::new()),
            audit,
            services,
            depth: Arc::new(AtomicU32::new(0)),
            scope: RwLock::new((Vec::new(), Vec::new())),
            stop_epoch: stop,
            epoch_handle: Some(handle),
            started: Instant::now(),
        })
    }

    /// 设置本回合的授权范围与拒绝清单快照。
    ///
    /// 注意方向：这是**宿主告知插件**"你已经拿到什么范围"，不是插件申请。
    /// 真正的拦截由宿主在调用工具前做，插件读快照只是为了提示或分流。
    pub fn set_scope(&self, scope: Vec<String>, denied: Vec<String>) {
        *self.scope.write().unwrap() = (scope, denied);
    }

    pub fn limits(&self) -> Limits {
        self.cfg.limits
    }

    /// 静态扫描：只读 custom section，不实例化组件。
    pub fn discover(&self, dir: &Path) -> std::io::Result<Vec<ScanItem>> {
        manifest::scan_dir(dir)
    }

    /// 加载并实例化一个组件。
    ///
    /// 三层 world 全部支持：`base`（零 import）、`standard`（session + hooks）、
    /// `full`（再加 log/kv/http/filesystem/process/tools）。
    /// full 的六个能力接口**一律注册**（组件按 full world 编译，少注册就实例化失败），
    /// 但每个调用都过 `ComponentServices`，默认实现全部拒绝 → 注册≠有权限。
    pub fn load(&self, path: &Path) -> Result<String, HostError> {
        let bytes = std::fs::read(path)?;
        let m = manifest::read_manifest(&bytes)?;
        let world = manifest::validate(&m)?;

        let (caps, ignored) = CapabilitySet::resolve(world, self.cfg.grants.get(&m.id).map(Vec::as_slice).unwrap_or(&[]));
        for item in &ignored {
            self.audit.record(&AuditEvent {
                component: m.id.clone(),
                kind: AuditKind::Denied,
                detail: format!("授权被忽略：{item}"),
            });
        }

        let component = Component::new(&self.engine, &bytes)
            .map_err(|e| HostError::Instantiate(e.to_string()))?;

        // 清单与二进制对账：清单说 full 但组件只 import 了 session 时，
        // 如果放行，UI/审计会按 full 展示一份"它根本拿不到"的能力面（误导），
        // 反过来清单说 base 却 import 了能力接口则是在试探越权。
        // 两种都按清单非法处理，并给出精确到接口名的原因。
        check_world_imports(&component, &self.engine, world, &m.id)?;

        // 能力面完全由 linker 决定：没注册的 import 在实例化阶段就失败。
        // base 零 import，空 linker 即可；standard 只多一个 session；
        // full 声明了六个能力接口，必须逐个注册，由上面的 Host impl 提供实现。
        let mut linker: Linker<ComponentState> = Linker::new(&self.engine);
        match world {
            World::Base => {}
            World::Standard => {
                bindings_std::windpencil::wpa::session::add_to_linker::<
                    ComponentState,
                    wasmtime::component::HasSelf<ComponentState>,
                >(&mut linker, |s| s)
                .map_err(|e| HostError::Instantiate(format!("linker session: {e}")))?;
            }
            World::Full => {
                bindings_full::FullPlugin::add_to_linker::<
                    ComponentState,
                    wasmtime::component::HasSelf<ComponentState>,
                >(&mut linker, |s| s)
                .map_err(|e| HostError::Instantiate(format!("linker full: {e}")))?;
            }
        }

        let limits = StoreLimitsBuilder::new()
            .memory_size(self.cfg.limits.max_memory_bytes)
            .build();

        let kv_path = self.cfg.kv_dir.as_ref().map(|d| d.join(format!("{}.json", m.id)));
        let mut store = Store::new(
            &self.engine,
            ComponentState::new(
                limits,
                StateCtx {
                    id: m.id.clone(),
                    services: self.services.clone(),
                    fs: self.cfg.fs.clone(),
                    depth: self.depth.clone(),
                    kv_path,
                    audit: self.audit.clone(),
                },
            ),
        );
        store.limiter(|s| &mut s.limits);
        store.set_fuel(self.cfg.limits.fuel)
            .map_err(|e| HostError::Instantiate(e.to_string()))?;
        store.set_epoch_deadline(self.epoch_ticks(self.cfg.limits.call_timeout_ms));

        let instance = match world {
            World::Base => Instance::Base(
                bindings::BasePlugin::instantiate(&mut store, &component, &linker)
                    .map_err(|e| HostError::Instantiate(e.to_string()))?,
            ),
            World::Standard => Instance::Standard(
                bindings_std::StandardPlugin::instantiate(&mut store, &component, &linker)
                    .map_err(|e| HostError::Instantiate(e.to_string()))?,
            ),
            World::Full => Instance::Full(
                bindings_full::FullPlugin::instantiate(&mut store, &component, &linker)
                    .map_err(|e| HostError::Instantiate(e.to_string()))?,
            ),
        };

        // 装载时就把工具名缓存下来：`tools.invoke` 发生在本组件 Store 已持锁的时刻，
        // 那时再调 `tools()` 会自锁死。这里的额外一次调用换来运行期无锁判定。
        let own_tools: Vec<String> = match instance.tools(&mut store) {
            Ok(list) => list.into_iter().map(|t| t.name).collect(),
            Err(e) => {
                // 工具面读不出来不阻断装载（纯钩子组件也照常工作），但要留痕。
                self.audit.record(&AuditEvent {
                    component: m.id.clone(),
                    kind: AuditKind::Trap,
                    detail: format!("装载期读取工具面失败：{e}"),
                });
                Vec::new()
            }
        };
        store.data_mut().own_tools = own_tools;

        // 与 custom section 对账：describe() 是纯静态的，代价很低。
        // 不一致以 custom section 为准（它不执行代码），只告警。
        let id = m.id.clone();
        self.audit.record(&AuditEvent {
            component: id.clone(),
            kind: AuditKind::Load,
            detail: format!("world={} caps={}", world.as_str(), caps),
        });

        let loaded = Arc::new(Loaded {
            hook_priority: AtomicI32::new(m.hook_priority),
            manifest: m,
            world,
            caps,
            store: Mutex::new(store),
            instance,
            last_used: AtomicU64::new(0),
            calls: AtomicU64::new(0),
            failures: AtomicU64::new(0),
        });

        self.loaded.write().unwrap().insert(id.clone(), loaded);
        self.breakers
            .lock()
            .unwrap()
            .entry(id.clone())
            .or_insert_with(|| Breaker::new(self.cfg.breaker.clone()));
        Ok(id)
    }

    /// 调用组件工具。熔断中直接返回 `CircuitOpen`，不进入 wasm。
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
            if b.state(now) == BreakerState::HalfOpen {
                // 半开探测：本次调用的结果决定闭合还是加倍冷却。
            }
        }

        let started = Instant::now();
        let mut store = loaded.store.lock().unwrap();
        let _ = store.set_fuel(self.cfg.limits.fuel);
        store.set_epoch_deadline(self.epoch_ticks(self.cfg.limits.call_timeout_ms));
        // 工具调用不在钩子内：清掉标志，否则上一次钩子留下的 true 会误伤本次回调。
        store.data_mut().in_hook = false;

        loaded.calls.fetch_add(1, Ordering::Relaxed);
        loaded
            .last_used
            .store(self.started.elapsed().as_millis() as u64, Ordering::Relaxed);

        // 两种 world 的导出类型是名义不同的两套结构，不能放进同一个 match 分支类型里，
        // 因此先就地折叠成宿主内部的 Dispatch，再统一走熔断/审计/耗时填充。
        let dispatch = match &loaded.instance {
            Instance::Base(b) => {
                let req = bindings::exports::windpencil::wpa::core::ToolRequest {
                    tool: req.tool.clone(),
                    args: req.args.clone(),
                };
                match b.windpencil_wpa_core().call_call(&mut *store, &req) {
                    Ok(Ok(r)) => Dispatch::Reply(convert_reply_base(r)),
                    Ok(Err(e)) => Dispatch::Biz {
                        denied: matches!(
                            e,
                            bindings::exports::windpencil::wpa::core::ToolError::PermissionDenied(_)
                        ),
                        msg: format!("{e:?}"),
                    },
                    Err(t) => Dispatch::Trap(t),
                }
            }
            Instance::Standard(s) => {
                let req = bindings_std::exports::windpencil::wpa::core::ToolRequest {
                    tool: req.tool.clone(),
                    args: req.args.clone(),
                };
                match s.windpencil_wpa_core().call_call(&mut *store, &req) {
                    Ok(Ok(r)) => Dispatch::Reply(convert_reply_std(r)),
                    Ok(Err(e)) => Dispatch::Biz {
                        denied: matches!(
                            e,
                            bindings_std::exports::windpencil::wpa::core::ToolError::PermissionDenied(_)
                        ),
                        msg: format!("{e:?}"),
                    },
                    Err(t) => Dispatch::Trap(t),
                }
            }
            Instance::Full(f) => {
                let req = bindings_full::exports::windpencil::wpa::core::ToolRequest {
                    tool: req.tool.clone(),
                    args: req.args.clone(),
                };
                match f.windpencil_wpa_core().call_call(&mut *store, &req) {
                    Ok(Ok(r)) => Dispatch::Reply(convert_reply_full(r)),
                    Ok(Err(e)) => Dispatch::Biz {
                        denied: matches!(
                            e,
                            bindings_full::exports::windpencil::wpa::core::ToolError::PermissionDenied(_)
                        ),
                        msg: format!("{e:?}"),
                    },
                    Err(t) => Dispatch::Trap(t),
                }
            }
        };
        drop(store);

        let elapsed_ms = started.elapsed().as_millis() as u64;
        match dispatch {
            Dispatch::Reply(mut reply) => {
                // 组件自报耗时不可信，一律用宿主实测值覆盖。
                reply.duration_ms = elapsed_ms;
                self.breakers
                    .lock()
                    .unwrap()
                    .entry(id.to_string())
                    .and_modify(|b| b.record_ok());
                self.audit.record(&AuditEvent {
                    component: id.to_string(),
                    kind: AuditKind::Call,
                    detail: format!("{elapsed_ms}ms ok"),
                });
                Ok(reply)
            }
            Dispatch::Biz { denied, msg } => {
                // 业务错误（参数错/越权）不算组件健康问题，但越权要单独审计。
                if denied {
                    self.audit.record(&AuditEvent {
                        component: id.to_string(),
                        kind: AuditKind::Denied,
                        detail: msg.clone(),
                    });
                }
                Err(HostError::Call(msg))
            }
            Dispatch::Trap(trap) => {
                loaded.failures.fetch_add(1, Ordering::Relaxed);
                self.breakers
                    .lock()
                    .unwrap()
                    .entry(id.to_string())
                    .and_modify(|b| b.record_failure(Instant::now()));
                let msg = trap.to_string();
                let kind = if msg.contains("epoch") || msg.contains("interrupt") {
                    AuditKind::Timeout
                } else {
                    AuditKind::Trap
                };
                self.audit.record(&AuditEvent {
                    component: id.to_string(),
                    kind,
                    detail: msg.clone(),
                });
                if kind == AuditKind::Timeout {
                    Err(HostError::Timeout(self.cfg.limits.call_timeout_ms))
                } else {
                    Err(HostError::Call(msg))
                }
            }
        }
    }

    /// 投递一个检查点事件，返回聚合裁决。
    ///
    /// 投递顺序：`hook-priority` 升序（越小越先看到事件，deny 越早生效）。
    /// 熔断中的组件、trap、超时一律按 `pass` 处理并写审计——
    /// **插件故障绝不能阻断主循环**（规则 6）。只有 `base` 之外的组件会被投递。
    pub fn emit(&self, ev: &PluginEvent) -> Decision {
        let mut targets: Vec<Arc<Loaded>> = self
            .loaded
            .read()
            .unwrap()
            .values()
            .filter(|l| l.world != World::Base)
            .cloned()
            .collect();
        targets.sort_by_key(|l| (l.hook_priority.load(Ordering::Relaxed), l.manifest.id.clone()));

        let (scope, denied) = self.scope.read().unwrap().clone();
        let mut decision = Decision::default();

        for l in targets {
            let id = l.manifest.id.clone();

            // 熔断：跳过但不阻断。写审计，让 UI 能解释"为什么这个钩子没生效"。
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

            let mut store = l.store.lock().unwrap();
            let _ = store.set_fuel(self.cfg.limits.fuel);
            store.set_epoch_deadline(self.epoch_ticks(self.cfg.limits.hook_timeout_ms));
            store.data_mut().begin_turn(ev.turn, &scope, &denied);
            // 钩子内禁止回调工具：本组件 Store 已持锁，回调必然重入死锁。
            store.data_mut().in_hook = true;

            // base 没有 hooks 导出（过滤时已排除）；两套 world 的 Verdict 名义不同，
            // 就地折叠成宿主自己的 Verdict，统一走后面的合并逻辑。
            let outcome: Result<Verdict, wasmtime::Error> = match &l.instance {
                Instance::Standard(s) => {
                    let wit_ev = bindings_std::exports::windpencil::wpa::hooks::PluginEvent {
                        kind: to_wit_kind(ev.kind),
                        turn: ev.turn,
                        tool: ev.tool.clone(),
                        risk: ev.risk.as_deref().map(to_wit_risk),
                        payload: ev.payload.clone(),
                    };
                    s.windpencil_wpa_hooks()
                        .call_on_event(&mut *store, &wit_ev)
                        .map(from_wit_verdict)
                }
                Instance::Full(f) => {
                    let wit_ev = bindings_full::exports::windpencil::wpa::hooks::PluginEvent {
                        kind: to_wit_kind_full(ev.kind),
                        turn: ev.turn,
                        tool: ev.tool.clone(),
                        risk: ev.risk.as_deref().map(to_wit_risk_full),
                        payload: ev.payload.clone(),
                    };
                    f.windpencil_wpa_hooks()
                        .call_on_event(&mut *store, &wit_ev)
                        .map(from_wit_verdict_full)
                }
                Instance::Base(_) => Ok(Verdict::Pass),
            };
            store.data_mut().in_hook = false;
            drop(store);

            match outcome {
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
                Err(trap) => {
                    // 钩子崩了按 pass 处理，但要让熔断器记账：
                    // 连续崩的插件最终会被熔断，主循环不受影响。
                    l.failures.fetch_add(1, Ordering::Relaxed);
                    self.breakers
                        .lock()
                        .unwrap()
                        .entry(id.clone())
                        .and_modify(|b| b.record_failure(Instant::now()));
                    self.audit.record(&AuditEvent {
                        component: id.clone(),
                        kind: AuditKind::Trap,
                        detail: format!("钩子 {} 失败（按 pass 处理）：{trap}", ev.kind.as_str()),
                    });
                }
            }
        }

        if decision.dropped > 0 {
            self.audit.record(&AuditEvent {
                component: String::from("*"),
                kind: AuditKind::Hook,
                detail: format!("{} 条裁决因超出上限被丢弃", decision.dropped),
            });
        }
        decision
    }

    /// 列出已注册工具（宿主装配期用来生成 LLM 工具面）。
    pub fn tools(&self, id: &str) -> Result<Vec<ToolSpec>, HostError> {
        let loaded = self
            .loaded
            .read()
            .unwrap()
            .get(id)
            .cloned()
            .ok_or_else(|| HostError::NotLoaded(id.to_string()))?;
        let mut store = loaded.store.lock().unwrap();
        let list = loaded.instance.tools(&mut store)?;
        Ok(list
            .into_iter()
            .map(|t| ToolSpec {
                name: t.name,
                brief: t.brief,
                description: t.description,
                input_schema: t.input_schema,
                capabilities: t.capabilities,
                risk: t.risk,
            })
            .collect())
    }

    /// 取走组件在本回合注入的上下文注记。
    ///
    /// 由核心在回合结束前调用，塞进本轮上下文。取走即清空：注记是"本回合一次性"
    /// 的，重复注入会让同一句话在上下文里越堆越多。
    pub fn take_notes(&self, id: &str) -> Vec<String> {
        let Some(loaded) = self.loaded.read().unwrap().get(id).cloned() else {
            return Vec::new();
        };
        let mut store = loaded.store.lock().unwrap();
        core::mem::take(&mut store.data_mut().notes)
    }

    /// 健康度快照，供 UI「组件」页展示。
    pub fn health(&self) -> Vec<Health> {
        let loaded = self.loaded.read().unwrap();
        let now = Instant::now();
        let mut breakers = self.breakers.lock().unwrap();
        loaded
            .iter()
            .map(|(id, l)| {
                let state = breakers
                    .entry(id.clone())
                    .or_insert_with(|| Breaker::new(self.cfg.breaker.clone()))
                    .state(now);
                Health {
                    id: id.clone(),
                    world: l.world.as_str().to_string(),
                    calls: l.calls.load(Ordering::Relaxed),
                    failures: l.failures.load(Ordering::Relaxed),
                    breaker: match state {
                        BreakerState::Closed => "closed",
                        BreakerState::Open => "open",
                        BreakerState::HalfOpen => "half-open",
                    },
                    detail: format!(
                        "caps={} version={}",
                        l.caps, l.manifest.version
                    ),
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

    fn epoch_ticks(&self, timeout_ms: u64) -> u64 {
        let tick = self.cfg.epoch_tick.as_millis().max(1) as u64;
        (timeout_ms / tick).max(1)
    }
}

impl Drop for ComponentHost {
    fn drop(&mut self) {
        self.stop_epoch.store(true, Ordering::Relaxed);
        if let Some(h) = self.epoch_handle.take() {
            let _ = h.join();
        }
    }
}

/// 宿主侧工具描述（与 `wpa_api::ApiTool` 一一对应，装配期转换）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolSpec {
    pub name: String,
    pub brief: String,
    pub description: String,
    pub input_schema: String,
    pub capabilities: Vec<String>,
    pub risk: String,
}

/// `call` 的中间结果：把两套 world 的返回折叠成同一形态。
enum Dispatch {
    Reply(ComponentReply),
    Biz { denied: bool, msg: String },
    Trap(wasmtime::Error),
}

fn convert_reply_base(
    reply: bindings::exports::windpencil::wpa::core::ToolReply,
) -> ComponentReply {
    let detail = reply.detail.map(|d| match d {
        bindings::windpencil::wpa::types::DetailBody::Text(s) => DetailBody::Text(s),
        bindings::windpencil::wpa::types::DetailBody::Json(s) => DetailBody::Json(s),
        bindings::windpencil::wpa::types::DetailBody::FileRef(f) => DetailBody::FileRef(FileRef {
            path: f.path,
            mime: f.mime,
            bytes: f.bytes,
        }),
    });
    ComponentReply {
        ok: reply.ok,
        summary: reply.summary,
        detail,
        duration_ms: 0,
    }
}

fn convert_reply_std(
    reply: bindings_std::exports::windpencil::wpa::core::ToolReply,
) -> ComponentReply {
    let detail = reply.detail.map(|d| match d {
        bindings_std::windpencil::wpa::types::DetailBody::Text(s) => DetailBody::Text(s),
        bindings_std::windpencil::wpa::types::DetailBody::Json(s) => DetailBody::Json(s),
        bindings_std::windpencil::wpa::types::DetailBody::FileRef(f) => {
            DetailBody::FileRef(FileRef {
                path: f.path,
                mime: f.mime,
                bytes: f.bytes,
            })
        }
    });
    ComponentReply {
        ok: reply.ok,
        summary: reply.summary,
        detail,
        duration_ms: 0,
    }
}

fn convert_reply_full(
    reply: bindings_full::exports::windpencil::wpa::core::ToolReply,
) -> ComponentReply {
    let detail = reply.detail.map(|d| match d {
        bindings_full::windpencil::wpa::types::DetailBody::Text(s) => DetailBody::Text(s),
        bindings_full::windpencil::wpa::types::DetailBody::Json(s) => DetailBody::Json(s),
        bindings_full::windpencil::wpa::types::DetailBody::FileRef(f) => {
            DetailBody::FileRef(FileRef {
                path: f.path,
                mime: f.mime,
                bytes: f.bytes,
            })
        }
    });
    ComponentReply {
        ok: reply.ok,
        summary: reply.summary,
        detail,
        duration_ms: 0,
    }
}

fn to_wit_kind(k: EventKind) -> bindings_std::exports::windpencil::wpa::hooks::EventKind {    use bindings_std::exports::windpencil::wpa::hooks::EventKind as W;
    match k {
        EventKind::AgentStart => W::AgentStart,
        EventKind::AgentEnd => W::AgentEnd,
        EventKind::TurnStart => W::TurnStart,
        EventKind::TurnEnd => W::TurnEnd,
        EventKind::BeforeLlm => W::BeforeLlm,
        EventKind::AfterLlm => W::AfterLlm,
        EventKind::BeforeTool => W::BeforeTool,
        EventKind::AfterTool => W::AfterTool,
        EventKind::BeforeCompact => W::BeforeCompact,
        EventKind::Context => W::Context,
    }
}

/// 风险档字符串 -> WIT 枚举。无法识别时取 `high`：
/// 宁可多要一次审批，也不能因为拼写错误把高危工具降级成 low。
fn to_wit_risk(s: &str) -> bindings_std::windpencil::wpa::types::RiskTier {
    use bindings_std::windpencil::wpa::types::RiskTier as R;
    match s {
        "none" => R::None,
        "low" => R::Low,
        "medium" => R::Medium,
        "high" => R::High,
        "critical" => R::Critical,
        _ => R::High,
    }
}

fn from_wit_verdict(v: bindings_std::exports::windpencil::wpa::hooks::Verdict) -> Verdict {
    use bindings_std::exports::windpencil::wpa::hooks::Verdict as W;
    match v {
        W::Pass => Verdict::Pass,
        W::Allow => Verdict::Allow,
        W::Ask(r) => Verdict::Ask(r),
        W::Deny(r) => Verdict::Deny(r),
        W::Modify(p) => Verdict::Modify(p),
        W::Steer(m) => Verdict::Steer(m),
        W::FollowUp(m) => Verdict::FollowUp(m),
    }
}

fn to_wit_kind_full(k: EventKind) -> bindings_full::exports::windpencil::wpa::hooks::EventKind {
    use bindings_full::exports::windpencil::wpa::hooks::EventKind as W;
    match k {
        EventKind::AgentStart => W::AgentStart,
        EventKind::AgentEnd => W::AgentEnd,
        EventKind::TurnStart => W::TurnStart,
        EventKind::TurnEnd => W::TurnEnd,
        EventKind::BeforeLlm => W::BeforeLlm,
        EventKind::AfterLlm => W::AfterLlm,
        EventKind::BeforeTool => W::BeforeTool,
        EventKind::AfterTool => W::AfterTool,
        EventKind::BeforeCompact => W::BeforeCompact,
        EventKind::Context => W::Context,
    }
}

fn from_wit_verdict_full(v: bindings_full::exports::windpencil::wpa::hooks::Verdict) -> Verdict {
    use bindings_full::exports::windpencil::wpa::hooks::Verdict as W;
    match v {
        W::Pass => Verdict::Pass,
        W::Allow => Verdict::Allow,
        W::Ask(r) => Verdict::Ask(r),
        W::Deny(r) => Verdict::Deny(r),
        W::Modify(p) => Verdict::Modify(p),
        W::Steer(m) => Verdict::Steer(m),
        W::FollowUp(m) => Verdict::FollowUp(m),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manifest::MANIFEST_SECTION;
    use crate::ManifestError;

    /// 只含 custom section 的合法 core module（不是组件）。
    fn wasm_with_manifest(json: &str) -> Vec<u8> {
        let mut payload = Vec::new();
        payload.push(MANIFEST_SECTION.len() as u8);
        payload.extend_from_slice(MANIFEST_SECTION.as_bytes());
        payload.extend_from_slice(json.as_bytes());

        let mut out = b"\0asm\x01\x00\x00\x00".to_vec();
        out.push(0x00);
        let mut len = payload.len();
        loop {
            let mut b = (len & 0x7f) as u8;
            len >>= 7;
            if len != 0 {
                b |= 0x80;
            }
            out.push(b);
            if len == 0 {
                break;
            }
        }
        out.extend_from_slice(&payload);
        out
    }

    fn tmp_path(tag: &str) -> std::path::PathBuf {
        let base = std::env::var("CARGO_TARGET_DIR")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|_| {
                std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target")
            });
        let dir = base.join("test-tmp").join(tag);
        let _ = std::fs::create_dir_all(&dir);
        dir
    }

    fn host() -> ComponentHost {
        ComponentHost::new(HostConfig::default(), Arc::new(NullAudit)).expect("宿主应能启动")
    }

    #[test]
    fn host_starts_and_drops_cleanly() {
        let h = host();
        assert_eq!(h.limits().max_memory_bytes, 128 * 1024 * 1024);
        drop(h); // epoch 线程必须在 Drop 里被 join，否则测试结束会泄漏线程
    }

    #[test]
    fn unknown_component_is_not_loaded() {
        let h = host();
        let err = h
            .call("nope.never", ComponentRequest::default())
            .expect_err("未加载组件必须报错而不是 panic");
        assert!(matches!(err, HostError::NotLoaded(_)), "实际：{err:?}");
    }

    #[test]
    fn load_rejects_plain_module_with_manifest() {
        // 带清单但不是组件：必须拒绝（fail-closed），不能"尽力加载"。
        let dir = tmp_path("load-plain");
        let p = dir.join("plain.wasm");
        std::fs::write(
            &p,
            wasm_with_manifest(
                r#"{"id":"x.y","name":"x","version":"0.1.0","abi":"wpa@1.0.0","sandbox":"base"}"#,
            ),
        )
        .unwrap();

        let h = host();
        let err = h.load(&p).expect_err("core module 不能被当成组件加载");
        assert!(
            matches!(err, HostError::Instantiate(_)),
            "应是实例化失败，实际：{err:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_without_manifest_reports_manifest_error() {
        let dir = tmp_path("load-nomanifest");
        let p = dir.join("nomani.wasm");
        std::fs::write(&p, b"\0asm\x01\x00\x00\x00").unwrap();

        let h = host();
        let err = h.load(&p).expect_err("无清单必须拒绝");
        assert!(
            matches!(err, HostError::Manifest(ManifestError::Missing)),
            "实际：{err:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn full_manifest_on_plain_module_fails_at_instantiate() {
        let dir = tmp_path("load-full");
        let p = dir.join("std.wasm");
        std::fs::write(
            &p,
            wasm_with_manifest(
                r#"{"id":"x.z","name":"x","version":"0.1.0","abi":"wpa@1.0.0","sandbox":"full"}"#,
            ),
        )
        .unwrap();

        let h = host();
        // full world 已支持，但这不是组件：必须在实例化阶段失败（fail-closed），
        // 不能因为"清单看着没问题"就放行。
        let err = h.load(&p).expect_err("core module 不能当组件加载");
        assert!(
            matches!(err, HostError::Instantiate(_)),
            "实际：{err:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn discover_does_not_instantiate() {
        // 发现阶段只读 section：一个"能读清单但不是组件"的文件也应被发现，
        // 而不是在扫描时炸掉。
        let dir = tmp_path("discover");
        std::fs::write(
            dir.join("a.wasm"),
            wasm_with_manifest(
                r#"{"id":"a.b","name":"a","version":"0.1.0","abi":"wpa@1.0.0","sandbox":"base"}"#,
            ),
        )
        .unwrap();

        let h = host();
        let items = h.discover(&dir).unwrap();
        assert_eq!(items.len(), 1);
        assert!(items[0].outcome.is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
