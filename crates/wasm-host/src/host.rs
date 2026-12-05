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
use crate::policy::{Capability, CapabilitySet};
use crate::wasi_shim::WasiCtx;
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

// WASI 桩：组件 std 需要的时钟/轮询/随机（实现见 `wasi_shim.rs`）。
crate::impl_wasi_hosts!(ComponentState);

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
    /// trap 之后实例被重建（wasmtime 不允许再次进入已 trap 的实例）。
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
    /// 用户侧能力**裁剪**配置（组件 id -> 要保留的能力名）。
    ///
    /// 语义是覆盖式，不是叠加式：
    /// - 键不存在 → 按 world 默认（等于上限，向后兼容）；
    /// - 键存在 → 生效集 = 该列表 ∩ world 上限，**没列出的就是关闭**；
    /// - 空列表 → 除结构件（`session`）外全关。
    ///
    /// 写 world 不允许的能力不会提权，只会进审计的"配置被忽略"。
    pub grants: BTreeMap<String, Vec<String>>,
    /// 文件访问策略。默认零授权根 = 拒绝全部文件访问（fail-closed）。
    pub fs: FsPolicy,
    /// 组件 kv 落盘目录。`None` = 只在内存里活着，重启即丢（测试/临时场景）。
    /// 生产由上层指到 `data/components`，每个组件一个 `<id>.json`。
    pub kv_dir: Option<PathBuf>,
    /// 装载前给每个组件预置的 kv 键值（全局共用一组），覆盖同名落盘值。
    ///
    /// 用途只有一个：**告诉组件"你在哪"**。组件拿不到进程 cwd、读不到环境变量，
    /// 但 `kb.search` 这类工具必须知道知识库在磁盘上的绝对路径。让组件自己猜
    /// （`./data`、`../data`）会在"从别的目录启动"时静默读空。
    ///
    /// 之所以复用 kv 而不是新开一个"环境变量"接口：组件读路径的代码和读设置
    /// 的代码本来就该是同一条路，多一套机制只会多一处忘记鉴权的地方。
    /// 各组件 kv 按 `<id>.json` 分文件存放，同名 key 互不干扰。
    /// 预置值每次实例化都会覆盖写回，因此应用整体搬家后不会读到旧路径。
    pub presets: BTreeMap<String, String>,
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
            presets: BTreeMap::new(),
        }
    }
}

// ---------------------------------------------------------------------------
// Store 数据
// ---------------------------------------------------------------------------

pub struct ComponentState {
    limits: StoreLimits,
    /// WASI 单调时钟的零点：组件里的 `now()` 是相对它算的。
    pub monotonic_start: std::time::Instant,
    /// 本组件**实际生效**的能力集（world 上限 ∩ 用户配置）。
    ///
    /// linker 必须把 world 声明的 import 全部注册（少一个就实例化失败），
    /// 所以"注册"不能等于"授权"；真正的开关就是这份集合，每个 import 入口
    /// 第一件事就是查它。这就是"装 full 但只开 http"能落地的原因。
    caps: CapabilitySet,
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
    /// 本回合的调用快照：回合号 / 会话 / 工作区根 / 授权面 / 只读。
    ///
    /// 全部由内核在 `begin_call` 时写入。组件读到的每一项都必须来自这里——
    /// 组件自己声明的"我有权限"一律不作数。
    call: CallScope,
    /// 本回合被注入的上下文注记，宿主决定放进上下文的哪个位置。
    notes: Vec<String>,
    /// `turn-context` 资源句柄表。每次进入回合重置，避免句柄跨回合残留。
    pub(crate) table: ResourceTable,
}

/// 一次调用期间的上下文快照（宿主 → 组件与能力提供者）。
///
/// 与 `wpa_api::ToolCtx` 字段一一对应，但**故意不复用**：`wasm-host` 不依赖
/// `wpa-api`（依赖方向是 wpa-core → wasm-host），这里必须自己有一份。
#[derive(Debug, Clone, Default)]
pub struct CallScope {
    /// 回合号，0 表示不在回合内。
    pub turn: u64,
    pub session_id: String,
    /// 工作区根。`None` = 未配置，文件类能力必须拒绝。
    pub workspace_root: Option<PathBuf>,
    pub scope: Vec<String>,
    pub denylist: Vec<String>,
    pub read_only: bool,
}

/// `ComponentState` 的构造参数：字段太多，用结构体避免位置参数错位。
struct StateCtx {
    id: String,
    caps: CapabilitySet,
    services: Arc<dyn ComponentServices>,
    fs: FsPolicy,
    depth: Arc<AtomicU32>,
    kv_path: Option<PathBuf>,
    audit: Arc<dyn AuditSink>,
    /// 宿主预置 kv（覆盖落盘值），见 [`HostConfig::presets`]。
    preset: BTreeMap<String, String>,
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
        let mut kv = ctx
            .kv_path
            .as_deref()
            .and_then(|p| std::fs::read(p).ok())
            .and_then(|b| serde_json::from_slice::<BTreeMap<String, String>>(&b).ok())
            .unwrap_or_default();
        // 预置值覆盖落盘值：落盘的可能是上一次部署的绝对路径（应用搬过家就失效），
        // 宿主当前算出来的才是真相。
        kv.extend(ctx.preset);
        Self {
            limits,
            monotonic_start: std::time::Instant::now(),
            caps: ctx.caps,
            kv,
            component_id: ctx.id,
            own_tools: Vec::new(),
            in_hook: false,
            depth: ctx.depth,
            services: ctx.services,
            fs: ctx.fs,
            kv_path: ctx.kv_path,
            audit: ctx.audit,
            call: CallScope::default(),
            notes: Vec::new(),
            table: ResourceTable::new(),
        }
    }

    /// kv 落盘。失败要回报给组件——静默丢失会让组件以为设置已生效。
    fn kv_persist(&self) -> Result<(), String> {        let Some(p) = &self.kv_path else {
            return Ok(());
        };
        if let Some(dir) = p.parent() {
            std::fs::create_dir_all(dir).map_err(|e| format!("kv 目录不可写：{e}"))?;
        }
        let body = serde_json::to_vec(&self.kv).map_err(|e| format!("kv 序列化失败：{e}"))?;
        std::fs::write(p, body).map_err(|e| format!("kv 落盘失败：{e}"))
    }

    /// 能力闸门：没配置的能力一律拒绝。
    ///
    /// 拒绝理由直接带回给组件（`tool-error::permission-denied`），组件可以选择
    /// 降级或如实上报；审计侧也会因为"业务错误里带 denied"被记录一条。
    /// 错误里带上当前生效集，排查时不必再翻审计日志。
    fn require(&self, c: Capability) -> Result<(), WitToolError> {
        if self.caps.contains(c) {
            return Ok(());
        }
        Err(WitToolError::PermissionDenied(format!(
            "{}: 未授予 `{}` 能力（生效集：{}）",
            self.component_id,
            c.as_str(),
            self.caps
        )))
    }

    fn begin_turn(&mut self, scope: &CallScope) {
        // 只有回合号真的变了才清注记：同一回合内的多个检查点应该共享一份注记，
        // 否则 before-tool 与 turn-end 注入的上下文会互相覆盖。
        if scope.turn != self.call.turn {
            self.notes.clear();
        }
        self.call = scope.clone();
        // 每个检查点换一张表：上一检查点的句柄随之失效，杜绝跨检查点复用。
        self.table = ResourceTable::new();
    }
}

/// `session` 的实际实现放在固有方法上：standard 与 full 两套绑定是**名义不同**
/// 的类型，但 `Resource<TurnContext>` 是同一类型，因此逻辑只需写一份，
/// 两个 trait impl 各自转调即可（避免两套 world 的实现漂移）。
impl ComponentState {
    fn session_current(&mut self) -> Result<Option<Resource<TurnContext>>, wasmtime::Error> {
        if self.call.turn == 0 {
            // 不在回合内（describe / settings / 静态装配阶段）：如实返回 none，
            // 而不是造一个 turn=0 的假上下文。
            return Ok(None);
        }
        let rep = self.table.push(TurnContext { turn: self.call.turn })?;
        Ok(Some(rep))
    }

    fn session_get(&mut self, key: &str) -> Option<String> {
        self.kv.get(key).cloned()
    }

    fn session_set(&mut self, key: String, value: String) {
        self.kv.insert(key, value);
        // 与 full world 的 `kv.set` 走**同一条落盘路径**。
        //
        // 曾漏掉这一步，后果很隐蔽：标准组件（`standard` world 只有 session）
        // 的状态只活在内存里，同一进程内跨回合都对，一重启就全丢——
        // 表现是"待办清单/计划莫名其妙没了"，而且没有任何错误。
        // WIT 的 `set` 没有错误通道，写失败只能留痕，不能抛给组件。
        if let Err(e) = self.kv_persist() {
            self.audit.record(&AuditEvent {
                component: self.component_id.clone(),
                kind: AuditKind::Log,
                detail: format!("组件状态落盘失败：{e}"),
            });
        }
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
        Ok(self.call.scope.clone())
    }

    fn denied(&mut self, _self_: Resource<TurnContext>) -> Result<Vec<String>, wasmtime::Error> {
        Ok(self.call.denylist.clone())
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
        Ok(self.call.scope.clone())
    }

    fn denied(&mut self, _self_: Resource<TurnContext>) -> Result<Vec<String>, wasmtime::Error> {
        Ok(self.call.denylist.clone())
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
// 业务错误 → 人话
// ---------------------------------------------------------------------------
//
// 组件返回的 `tool-error` 有三个带文本的变体，外加一个无载荷的 `timeout`。
// 直接把 Debug 形式（`InvalidArgs("…")`）抄给模型有两个问题：
// 1. 模型看到的是 Rust 变体名，读不出"我哪里传错了"；
// 2. UI 与审计里冒出内部类型名，用户无法据此行动。
// 三套 world 生成的类型名义不同（`bindings` / `bindings_std` / `bindings_full`），
// 但措辞只能有一份——否则同一个错误换个 sandbox 就变说法，模型学不到规律。
// 做法：把变体折叠成宿主自己的 `ErrorKind`，文案只在 `render` 里写一次。
// （枚举变体的限定路径模式 `<T>::V` 目前在 stable 上不可用，所以不能用一个宏
//   直接匹配三种类型。）

enum ErrorKind<'a> {
    InvalidArgs(&'a str),
    PermissionDenied(&'a str),
    Timeout,
    Runtime(&'a str),
}

fn render(kind: ErrorKind<'_>) -> String {
    match kind {
        ErrorKind::InvalidArgs(m) => format!("参数错误：{m}"),
        ErrorKind::PermissionDenied(m) => format!("权限不足：{m}"),
        ErrorKind::Timeout => "组件内部超时，未在时限内返回".to_string(),
        ErrorKind::Runtime(m) => format!("组件运行失败：{m}"),
    }
}

fn render_base_error(e: &bindings::exports::windpencil::wpa::core::ToolError) -> String {
    use bindings::exports::windpencil::wpa::core::ToolError as E;
    match e {
        E::InvalidArgs(m) => render(ErrorKind::InvalidArgs(m)),
        E::PermissionDenied(m) => render(ErrorKind::PermissionDenied(m)),
        E::Timeout => render(ErrorKind::Timeout),
        E::Runtime(m) => render(ErrorKind::Runtime(m)),
    }
}

fn render_std_error(e: &bindings_std::exports::windpencil::wpa::core::ToolError) -> String {
    use bindings_std::exports::windpencil::wpa::core::ToolError as E;
    match e {
        E::InvalidArgs(m) => render(ErrorKind::InvalidArgs(m)),
        E::PermissionDenied(m) => render(ErrorKind::PermissionDenied(m)),
        E::Timeout => render(ErrorKind::Timeout),
        E::Runtime(m) => render(ErrorKind::Runtime(m)),
    }
}

fn render_full_error(e: &bindings_full::exports::windpencil::wpa::core::ToolError) -> String {
    use bindings_full::exports::windpencil::wpa::core::ToolError as E;
    match e {
        E::InvalidArgs(m) => render(ErrorKind::InvalidArgs(m)),
        E::PermissionDenied(m) => render(ErrorKind::PermissionDenied(m)),
        E::Timeout => render(ErrorKind::Timeout),
        E::Runtime(m) => render(ErrorKind::Runtime(m)),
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

/// 能力提供者错误 → 契约错误。分类必须保住：
/// 把"策略拒绝"报成"运行失败"，组件就会反复重试一个永远不可能成功的调用。
fn service_error(e: crate::services::ServiceError) -> WitToolError {
    use crate::services::ServiceError as S;
    match e {
        S::Denied(m) => WitToolError::PermissionDenied(m),
        S::InvalidArgs(m) => WitToolError::InvalidArgs(m),
        S::Failed(m) => WitToolError::Runtime(m),
    }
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
        self.require(Capability::Fs)?;
        let real = self.fs.resolve_read(path).map_err(denied)?;
        std::fs::read(&real).map_err(|e| WitToolError::Runtime(e.to_string()))
    }

    fn fs_write(&mut self, path: &str, data: &[u8]) -> Result<(), WitToolError> {
        self.require(Capability::Fs)?;
        // 先做路径裁决再建目录：只有**已授权**的路径才允许落盘，
        // 不能"先 mkdir 再校验"——那等于给了组件任意建目录的能力。
        let real = self.fs.resolve_write(path).map_err(denied)?;
        if let Some(parent) = real.parent() {
            // 父目录不在就补：组件写 `<data>/memory/daily/<date>.md` 时
            // `daily/` 通常还不存在，否则每次首写都要组件自己先建目录，
            // 而 `filesystem` 契约里没有 mkdir。
            std::fs::create_dir_all(parent).map_err(|e| WitToolError::Runtime(e.to_string()))?;
        }
        std::fs::write(&real, data).map_err(|e| WitToolError::Runtime(e.to_string()))
    }

    fn fs_list_dir(&mut self, dir: &str) -> Result<Vec<String>, WitToolError> {
        self.require(Capability::Fs)?;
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
        // 先查权限再判存在：否则未授权的组件能靠"存在/不存在"的差异探测宿主文件系统。
        self.require(Capability::Fs)?;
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
        // log 的 WIT 返回值是 void，没有地方回错误：未授权就静默丢弃。
        // 这不算"藏起来"——装载时的审计已经写明生效能力集，组件侧看不到回执而已。
        if !self.caps.contains(Capability::Log) {
            return Ok(());
        }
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
        if let Err(e) = self.require(Capability::Kv) {
            return trap(Err(e));
        }
        trap(Ok(self.kv.get(&key).cloned()))
    }

    fn set(&mut self, key: String, value: String) -> Result<Result<(), WitToolError>, wasmtime::Error> {
        if let Err(e) = self.require(Capability::Kv) {
            return trap(Err(e));
        }
        self.kv.insert(key, value);
        // 落盘失败必须回报：否则组件以为设置生效，重启后才发现丢了。
        trap(self.kv_persist().map_err(WitToolError::Runtime))
    }

    fn delete(&mut self, key: String) -> Result<Result<(), WitToolError>, wasmtime::Error> {
        if let Err(e) = self.require(Capability::Kv) {
            return trap(Err(e));
        }
        self.kv.remove(&key);
        trap(self.kv_persist().map_err(WitToolError::Runtime))
    }

    fn list_keys(&mut self) -> Result<Result<Vec<String>, WitToolError>, wasmtime::Error> {
        if let Err(e) = self.require(Capability::Kv) {
            return trap(Err(e));
        }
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
        if let Err(e) = self.require(Capability::Http) {
            return trap(Err(e));
        }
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
                .map_err(service_error),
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
        if let Err(e) = self.require(Capability::Process) {
            return trap(Err(e));
        }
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
                .map_err(service_error),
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
        // 四道闸门，顺序即优先级：
        // 0) 未授予 tools 能力——连讨论"能不能回调"的资格都没有；
        // 1) 钩子内不许回调工具——钩子投递时本组件 Store 已持锁，回调必定死锁；
        // 2) 不许调自己的工具——同样会重入同一把锁；
        // 3) 全局深度上限 1——防止 A→B→A 这类跨组件递归。
        if let Err(e) = self.require(Capability::Tools) {
            return trap(Err(e));
        }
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
        // 上下文由宿主填：组件只能决定"调什么、传什么"，不能决定"以什么身份调"。
        let call = self.call.clone();
        let out = self
            .services
            .invoke(crate::services::InvokeCtx {
                component: self.component_id.clone(),
                tool: name,
                args,
                turn: call.turn,
                session_id: call.session_id,
                workspace_root: call.workspace_root,
                scope: call.scope,
                denylist: call.denylist,
                read_only: call.read_only,
            })
            .map(to_wit_reply_full)
            .map_err(service_error);
        drop(guard);
        trap(out)
    }

    fn list_tools(
        &mut self,
    ) -> Result<Vec<bindings_full::windpencil::wpa::types::ToolSpec>, wasmtime::Error> {
        // 未授予 tools 能力时返回空列表：让组件如实看到"我看不到任何工具"，
        // 而不是给一份自己调不动的清单。
        if !self.caps.contains(Capability::Tools) {
            return Ok(Vec::new());
        }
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
    let imports = component_imports(component, engine);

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
            require_hooks_export(component, engine, id, World::Standard)?;
        }
        World::Full => {
            // full 只约束**上限**：可以 import 六个能力里的任意子集。
            //
            // 早期实现要求六个全 import，把"清单比组件宽"当成非法——这一条拦住
            // 了所有只读组件（`knowledge` 只要 filesystem，却不得不假装能起进程）。
            // 这里改成以二进制为准收窄：越权（import 了 world 之外的东西）仍然拒绝，
            // 少 import 只是能力面更窄，不是错误。
            //
            // 但**导出面**必须够：full 的实例化要求组件导出 `hooks`。少了它，
            // 报错会落在 wasmtime 里（"no exported instance named ..."），
            // 用户看不出是"清单写宽了"。所以这里先静态拦住。
            require_hooks_export(component, engine, id, World::Full)?;
            // 1.1 起 full 还必须有 `ui` 导出：full 的绑定是编译期生成的，
            // 少了这个导出，实例化会在 wasmtime 里报 "no exported instance named ..."。
            // 提前拦，才能告诉用户"清单写宽了 / 用旧 ABI 编的，重新 pack"。
            let has_ui = component
                .component_type()
                .exports(engine)
                .any(|(name, _)| name.starts_with("windpencil:wpa/ui"));
            if !has_ui {
                return Err(bad(format!(
                    "{id}: 清单声明 world=full，但组件没有导出 ui（清单与二进制不符，或按旧 ABI 编的）"
                )));
            }
            if let Some(n) = meaningful
                .iter()
                .find(|n| {
                    !ABILITY
                        .iter()
                        .chain(std::iter::once(&"session"))
                        .any(|i| n.starts_with(&format!("windpencil:wpa/{i}")))
                })
            {
                return Err(bad(format!(
                    "{id}: 清单声明 world=full，但组件 import 了未知接口 `{n}`"
                )));
            }
        }
    }
    Ok(())
}

/// standard / full 的组件类型必须导出 `hooks`，否则实例化阶段才炸。
fn require_hooks_export(
    component: &Component,
    engine: &Engine,
    id: &str,
    world: World,
) -> Result<(), HostError> {
    let has_hooks = component
        .component_type()
        .exports(engine)
        .any(|(name, _)| name.starts_with("windpencil:wpa/hooks"));
    if has_hooks {
        return Ok(());
    }
    let w = match world {
        World::Standard => "standard",
        World::Full => "full",
        World::Base => "base",
    };
    Err(HostError::Manifest(crate::manifest::ManifestError::Invalid(
        format!("{id}: 清单声明 world={w}，但组件没有导出 hooks（清单与二进制不符）"),
    )))
}

/// 组件类型里**实际** import 的接口名（形如 `windpencil:wpa/filesystem@1.0.0`）。
fn component_imports(component: &Component, engine: &Engine) -> Vec<String> {
    component
        .component_type()
        .imports(engine)
        .map(|(name, _)| name.to_string())
        .collect()
}

/// 把 world 声明的能力面收窄到"组件真的 import 了的接口"。
///
/// 目的不是安全（没 import 的接口本来就调不动），而是**别撒谎**：
/// UI 的能力页、审计里的"生效集"如果写着 `http/process`，用户会以为这个组件
/// 能联网、能起进程。事实是它连符号都没有。
fn narrow_caps_to_imports(caps: CapabilitySet, imports: &[String]) -> CapabilitySet {
    let has = |iface: &str| {
        imports
            .iter()
            .any(|n| n.starts_with(&format!("windpencil:wpa/{iface}")))
    };
    let mut out = caps;
    for c in Capability::ALL {
        if !out.contains(c) {
            continue;
        }
        // `Fs` 的能力名是 `fs`，但 WIT 接口名是 `filesystem`。
        let iface = match c {
            Capability::Fs => "filesystem",
            other => other.as_str(),
        };
        if !has(iface) {
            out.remove(c);
        }
    }
    out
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
    /// 实际生效的能力名（已排序）。UI 直接据此渲染开关，不必解析 `detail` 字符串。
    pub caps: Vec<String>,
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

    /// 组件声明的提示词分段（标题 + 正文 + 排序值）。
    ///
    /// 三套 world 的 `prompt-section` 是不同名义类型，分别转换后折成同一形状。
    fn prompt_sections(
        &self,
        store: &mut Store<ComponentState>,
    ) -> Result<Vec<(String, String, u32)>, HostError> {
        macro_rules! convert {
            ($list:expr) => {
                $list
                    .into_iter()
                    .map(|s| (s.title, s.body, s.order))
                    .collect::<Vec<_>>()
            };
        }
        match self {
            Instance::Base(b) => {
                let list = b
                    .windpencil_wpa_core()
                    .call_prompt_sections(store)
                    .map_err(|e| HostError::Call(e.to_string()))?;
                Ok(convert!(list))
            }
            Instance::Standard(s) => {
                let list = s
                    .windpencil_wpa_core()
                    .call_prompt_sections(store)
                    .map_err(|e| HostError::Call(e.to_string()))?;
                Ok(convert!(list))
            }
            Instance::Full(f) => {
                let list = f
                    .windpencil_wpa_core()
                    .call_prompt_sections(store)
                    .map_err(|e| HostError::Call(e.to_string()))?;
                Ok(convert!(list))
            }
        }
    }
    /// 组件声明的界面页。
    ///
    /// 只有 `full-plugin` 导出了 `ui`，base / standard 一律返回空表——
    /// 不是"读失败当作空"，而是这两层**根本没有这个出口**（world 决定）。
    fn views(&self, store: &mut Store<ComponentState>) -> Result<Vec<ComponentView>, HostError> {
        let full = match self {
            Instance::Full(f) => f,
            Instance::Base(_) | Instance::Standard(_) => return Ok(Vec::new()),
        };
        let list = full
            .windpencil_wpa_ui()
            .call_views(store)
            .map_err(|e| HostError::Call(e.to_string()))?;
        Ok(list
            .into_iter()
            .map(|v| ComponentView {
                id: v.id,
                title: v.title,
                desc: v.desc,
                icon: v.icon,
                order: v.order,
                actions: v.actions,
                blocks: v.blocks.into_iter().map(convert_block).collect(),
                component: String::new(),
            })
            .collect())
    }
}

fn convert_block(b: bindings_full::exports::windpencil::wpa::ui::Block) -> ViewBlock {
    use bindings_full::exports::windpencil::wpa::ui::Block as B;
    match b {
        B::Stats(v) => ViewBlock::Stats(
            v.into_iter()
                .map(|s| ViewStat { label: s.label, value: s.value, hint: s.hint })
                .collect(),
        ),
        B::Entries(v) => ViewBlock::Entries(v.into_iter().map(convert_row).collect()),
        B::Table((cols, rows)) => ViewBlock::Table {
            columns: cols
                .into_iter()
                .map(|c| ViewColumn { key: c.key, label: c.label, weight: c.weight })
                .collect(),
            rows: rows.into_iter().map(convert_row).collect(),
        },
        B::Form(f) => ViewBlock::Form {
            fields: f.fields.into_iter().map(convert_field).collect(),
            submit: f.submit,
        },
        B::Board(v) => ViewBlock::Board(
            v.into_iter()
                .map(|l| ViewLane {
                    id: l.id,
                    title: l.title,
                    rows: l.rows.into_iter().map(convert_row).collect(),
                })
                .collect(),
        ),
    }
}

fn convert_row(r: bindings_full::exports::windpencil::wpa::ui::Row) -> ViewRow {
    ViewRow {
        key: r.key,
        cells: r.cells,
        tone: r.tone,
        actions: r.actions,
    }
}

fn convert_field(f: bindings_full::windpencil::wpa::types::Field) -> ViewField {
    use bindings_full::windpencil::wpa::types::FieldKind as K;
    let (kind, options) = match &f.kind {
        K::Text => ("text", Vec::new()),
        K::Secret => ("secret", Vec::new()),
        K::Boolean => ("boolean", Vec::new()),
        K::Items => ("items", Vec::new()),
        K::Path(_) => ("path", Vec::new()),
        K::Int(_) => ("int", Vec::new()),
        K::Float(_) => ("float", Vec::new()),
        K::Slider(_) => ("slider", Vec::new()),
        K::Choice(o) => ("choice", o.clone()),
    };
    ViewField {
        key: f.key,
        label: f.label,
        help: f.help,
        kind: kind.to_string(),
        options,
        section: f.section,
        restart: f.restart,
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

/// 组件注入的提示词段（宿主侧归一形状）。
///
/// 三套 world 生成的 `prompt-section` 是名义不同的类型，这里折成一种，
/// 上层不必按 world 分三路处理。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ComponentPromptSection {
    /// 来源组件 id。同一组件产出多段时靠它归并；装配层也用它做排查。
    pub component: String,
    pub title: String,
    pub body: String,
    pub order: u32,
}

/// 一个组件的可执行体：Store 与实例必须同生共死。
///
/// 分成独立结构是为了**重建**：wasmtime 的组件实例一旦 trap（含 epoch 超时），
/// 后续任何进入都会被拒（`cannot enter component instance`）。也就是说 trap
/// 不是"这次调用失败"，而是**这个实例永久报废**。要让它还能被用，只能丢弃
/// 旧的 Store+Instance、用同一份 Component 重新实例化。两者必须一起换掉，
/// 否则句柄指向已失效的 Store，所以它们被绑在同一个结构里。
struct Inner {
    store: Store<ComponentState>,
    instance: Instance,
}

struct Loaded {
    manifest: PluginManifest,
    world: World,
    caps: CapabilitySet,
    /// 组件本体：重建实例的依据。`Component` 内部是 Arc，克隆代价极低。
    component: Component,
    inner: Mutex<Inner>,
    /// 装载时缓存的工具名。重建实例后直接回填，不必再调一次 `tools()`。
    own_tools: Vec<String>,
    /// 上次调用以 trap 结束 → 实例已报废，下次进入前必须重建。
    poisoned: AtomicBool,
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
    /// 本回合的调用快照（回合号 / 会话 / 工作区根 / 授权面 / 只读）。
    ///
    /// 为什么宿主自己存一份而不是每次问内核：钩子路径由 `emit()` 随事件带来，
    /// 但工具调用走 `call(id, req)`，签名里没有回合号；不在这里缓存，组件在
    /// 工具里读到的回合号会停在上一次钩子（或 0），依赖回合号做增量状态的
    /// 组件会静默写错地方。
    call: RwLock<CallScope>,
    stop_epoch: Arc<AtomicBool>,
    epoch_handle: Option<std::thread::JoinHandle<()>>,
    started: Instant,
}

/// 手写 `Debug`：宿主内部握着 wasmtime `Engine` 与两个 trait 对象，派生不出来；
/// 而外层（`wpa-engine::InstallReport`）需要 `Debug` 才能派生。
/// 这里只报"装了几个组件、谁在管审计"，够定位问题又不泄内部结构。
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
            call: RwLock::new(CallScope::default()),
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
        let mut cur = self.call.write().unwrap();
        cur.scope = scope;
        cur.denylist = denied;
    }

    /// 进入一个新的回合：同时刷新回合号与授权面。
    ///
    /// 核心应当在**每次调用组件工具之前**调用它。只用 `set_scope` 而不刷回合号，
    /// 组件里的 `turn-context.turn()` 就会停在上一回合——依赖回合号做增量状态
    /// 的组件（如"本回合新增的待办"）会静默算错，而且不会报任何错。
    pub fn begin_turn(&self, turn: u64, scope: Vec<String>, denied: Vec<String>) {
        let mut cur = self.call.write().unwrap();
        cur.turn = turn;
        cur.scope = scope;
        cur.denylist = denied;
    }

    /// 进入一次调用：把内核的整份上下文交给宿主。
    ///
    /// 与 `begin_turn` 的差别是**多带工作区根 / 只读 / 会话 id**。这三项是组件
    /// 回调工具时必需的：`read` 要按会话根做路径校验，只读会话要拒绝写。
    /// 少带一项，组件回调就只能得到"没有工作区"的上下文——所有路径调用全被拒。
    pub fn begin_call(&self, call: CallScope) {
        *self.call.write().unwrap() = call;
    }

    /// 当前调用快照（诊断/审计用；能力提供者拿到的是 `InvokeCtx`）。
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

    /// 构建一份可执行的 `Store + Instance`。
    ///
    /// **装载与 trap 后重建共用这一条路径**：两条路径但凡有一点不一致（限额、
    /// linker 注册面、能力集），重建出来的实例就会跟首次装载行为不同，
    /// 而这类差异只在"组件崩过一次之后"才出现，几乎无法排查。
    fn instantiate(
        &self,
        component: &Component,
        id: &str,
        world: World,
        caps: CapabilitySet,
    ) -> Result<Inner, HostError> {
        // 能力面完全由 linker 决定：没注册的 import 在实例化阶段就失败。
        // base 零 import，空 linker 即可；standard 只多一个 session；
        // full 声明了六个能力接口，必须逐个注册，由 `ComponentState` 的 Host impl 提供实现。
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

        let kv_path = self
            .cfg
            .kv_dir
            .as_ref()
            .map(|d| d.join(format!("{id}.json")));
        let mut store = Store::new(
            &self.engine,
            ComponentState::new(
                limits,
                StateCtx {
                    id: id.to_string(),
                    caps,
                    services: self.services.clone(),
                    fs: self.cfg.fs.clone(),
                    depth: self.depth.clone(),
                    kv_path,
                    audit: self.audit.clone(),
                    preset: self.cfg.presets.clone(),
                },
            ),
        );
        store.limiter(|s| &mut s.limits);
        store.set_fuel(self.cfg.limits.fuel)
            .map_err(|e| HostError::Instantiate(e.to_string()))?;
        store.set_epoch_deadline(self.epoch_ticks(self.cfg.limits.call_timeout_ms));

        let instance = match world {
            World::Base => Instance::Base(
                bindings::BasePlugin::instantiate(&mut store, component, &linker)
                    .map_err(|e| HostError::Instantiate(e.to_string()))?,
            ),
            World::Standard => Instance::Standard(
                bindings_std::StandardPlugin::instantiate(&mut store, component, &linker)
                    .map_err(|e| HostError::Instantiate(e.to_string()))?,
            ),
            World::Full => Instance::Full(
                bindings_full::FullPlugin::instantiate(&mut store, component, &linker)
                    .map_err(|e| HostError::Instantiate(e.to_string()))?,
            ),
        };

        Ok(Inner { store, instance })
    }

    /// 取到一个"可进入"的实例。
    ///
    /// trap 之后 wasmtime 会永久拒绝进入该组件实例，因此这里先把上一次的报废
    /// 实例换掉。重建失败（比如组件文件被删了）就把错误交给调用方，
    /// 不要静默返回一个不能用的实例——那会让后续每次调用都报一个莫名其妙的内层错误。
    fn acquire<'a>(
        &self,
        l: &'a Loaded,
    ) -> Result<std::sync::MutexGuard<'a, Inner>, HostError> {
        let mut guard = l.inner.lock().unwrap();
        if l.poisoned.swap(false, Ordering::AcqRel) {
            let mut fresh = self.instantiate(&l.component, &l.manifest.id, l.world, l.caps)?;
            // 工具面在装载时已读定，直接回填：重建不该带来第二次组件调用。
            fresh.store.data_mut().own_tools = l.own_tools.clone();
            *guard = fresh;
            self.audit.record(&AuditEvent {
                component: l.manifest.id.clone(),
                kind: AuditKind::Reload,
                detail: "上次调用以 trap 结束，实例已重建".to_string(),
            });
        }
        Ok(guard)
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

        // 配置语义见 `policy::CapabilitySet::resolve`：
        // 未配置 → world 默认；配置过 → 配置即全集（可裁剪，不可提权）。
        let grant = self.cfg.grants.get(&m.id).map(Vec::as_slice);
        let (caps, ignored) = CapabilitySet::resolve(world, grant);
        for item in &ignored {
            self.audit.record(&AuditEvent {
                component: m.id.clone(),
                kind: AuditKind::Denied,
                detail: format!("配置被忽略：{item}"),
            });
        }

        let component = Component::new(&self.engine, &bytes)
            .map_err(|e| HostError::Instantiate(e.to_string()))?;

        // 清单与二进制对账：**向上**（清单说 base/standard 却 import 了更高层接口）
        // 是在试探越权，按清单非法拒绝；**向下**（清单说 full 却只用 filesystem）
        // 只是能力面更窄，放行并把能力集收窄到实际 import 的接口。
        check_world_imports(&component, &self.engine, world, &m.id)?;
        let declared = caps;
        let caps = narrow_caps_to_imports(caps, &component_imports(&component, &self.engine));
        if caps != declared {
            self.audit.record(&AuditEvent {
                component: m.id.clone(),
                kind: AuditKind::Reload,
                detail: format!(
                    "清单声明的能力面比组件实际 import 的宽，已收窄：{} → {}",
                    declared, caps
                ),
            });
        }

        // 能力面、限额、实例化全部走 `instantiate`：重建与装载共用同一条路径。
        let mut inner = self.instantiate(&component, &m.id, world, caps)?;

        // 装载时就把工具名缓存下来：`tools.invoke` 发生在本组件 Store 已持锁的时刻，
        // 那时再调 `tools()` 会自锁死。这里的额外一次调用换来运行期无锁判定。
        let own_tools: Vec<String> = match inner.instance.tools(&mut inner.store) {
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
        inner.store.data_mut().own_tools = own_tools.clone();

        // 与 custom section 对账：describe() 是纯静态的，代价很低。
        // 不一致以 custom section 为准（它不执行代码），只告警。
        let id = m.id.clone();
        self.audit.record(&AuditEvent {
            component: id.clone(),
            kind: AuditKind::Load,
            detail: format!(
                "world={} caps={}（{}）",
                world.as_str(),
                caps,
                if grant.is_some() { "显式配置" } else { "world 默认" }
            ),
        });

        let loaded = Arc::new(Loaded {
            hook_priority: AtomicI32::new(m.hook_priority),
            manifest: m,
            world,
            caps,
            component,
            inner: Mutex::new(inner),
            own_tools,
            poisoned: AtomicBool::new(false),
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
        // 上一次 trap 会把实例打成"不可再进入"，`acquire` 负责换一个新的。
        let mut guard = match self.acquire(&loaded) {
            Ok(g) => g,
            Err(e) => {
                self.audit.record(&AuditEvent {
                    component: id.to_string(),
                    kind: AuditKind::Reload,
                    detail: format!("实例重建失败：{e}"),
                });
                return Err(e);
            }
        };
        let inner: &mut Inner = &mut guard;
        let _ = inner.store.set_fuel(self.cfg.limits.fuel);
        inner
            .store
            .set_epoch_deadline(self.epoch_ticks(self.cfg.limits.call_timeout_ms));
        // 工具调用不在钩子内：清掉标志，否则上一次钩子留下的 true 会误伤本次回调。
        inner.store.data_mut().in_hook = false;
        // 与钩子路径对齐：工具里也要能读到本回合的回合号与授权面。
        {
            let snapshot = self.call.read().unwrap().clone();
            inner.store.data_mut().begin_turn(&snapshot);
        }

        loaded.calls.fetch_add(1, Ordering::Relaxed);
        loaded
            .last_used
            .store(self.started.elapsed().as_millis() as u64, Ordering::Relaxed);

        // 两种 world 的导出类型是名义不同的两套结构，不能放进同一个 match 分支类型里，
        // 因此先就地折叠成宿主内部的 Dispatch，再统一走熔断/审计/耗时填充。
        // 分字段借用：store 可写、instance 只读，两者是 Inner 的不同字段。
        let store = &mut inner.store;
        let instance = &inner.instance;
        let dispatch = match instance {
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
                        msg: render_base_error(&e),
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
                        msg: render_std_error(&e),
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
                        msg: render_full_error(&e),
                    },
                    Err(t) => Dispatch::Trap(t),
                }
            }
        };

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
                // trap 之后这个实例就再也进不去了（wasmtime 的组件语义），
                // 标记为待重建：下次调用会在 `acquire` 里换一个干净实例。
                loaded.poisoned.store(true, Ordering::Release);
                loaded.failures.fetch_add(1, Ordering::Relaxed);
                self.breakers
                    .lock()
                    .unwrap()
                    .entry(id.to_string())
                    .and_modify(|b| b.record_failure(Instant::now()));
                let msg = trap.to_string();
                let kind = classify_trap(&trap);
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

        let snapshot = self.call.read().unwrap().clone();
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

            // 钩子也可能把实例跑飞（超时/panic）：同样在进入前重建。
            // 重建失败就跳过这个组件（按 pass），钩子链不能因此断掉。
            let mut guard = match self.acquire(&l) {
                Ok(g) => g,
                Err(e) => {
                    self.audit.record(&AuditEvent {
                        component: id.clone(),
                        kind: AuditKind::Reload,
                        detail: format!("钩子跳过：实例重建失败 {e}"),
                    });
                    continue;
                }
            };
            let inner: &mut Inner = &mut guard;
            let _ = inner.store.set_fuel(self.cfg.limits.fuel);
            inner
                .store
                .set_epoch_deadline(self.epoch_ticks(self.cfg.limits.hook_timeout_ms));
            // 钩子的回合号以事件携带的为准：emit 可能在 begin_call 之外被调用。
            let mut snap = snapshot.clone();
            snap.turn = ev.turn;
            inner.store.data_mut().begin_turn(&snap);
            // 钩子内禁止回调工具：本组件 Store 已持锁，回调必然重入死锁。
            inner.store.data_mut().in_hook = true;

            // base 没有 hooks 导出（过滤时已排除）；两套 world 的 Verdict 名义不同，
            // 就地折叠成宿主自己的 Verdict，统一走后面的合并逻辑。
            let store = &mut inner.store;
            let instance = &inner.instance;
            let outcome: Result<Verdict, wasmtime::Error> = match instance {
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
            drop(guard);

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
                    // 同时标记实例报废——trap 之后它进不去了，下个检查点前重建。
                    l.poisoned.store(true, Ordering::Release);
                    l.failures.fetch_add(1, Ordering::Relaxed);
                    self.breakers
                        .lock()
                        .unwrap()
                        .entry(id.clone())
                        .and_modify(|b| b.record_failure(Instant::now()));
                    self.audit.record(&AuditEvent {
                        component: id.clone(),
                        kind: classify_trap(&trap),
                        detail: format!(
                            "钩子 {} 失败（按 pass 处理）：{trap}",
                            ev.kind.as_str()
                        ),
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

    /// 只读一个组件的 kv 快照（看板 / 审计用）。
    ///
    /// 直接读落盘文件而不是问组件：组件可能没装载、装载失败、或正卡在长任务里，
    /// 看板要的是"它记录了什么"，不是"现在能不能调起来"。文件不存在返回空表，
    /// 那是"还没写过"，不是错误。
    pub fn kv_read(&self, component_id: &str) -> Result<BTreeMap<String, String>, String> {
        if !is_safe_id(component_id) {
            return Err(format!("非法组件 id：{component_id}"));
        }
        let Some(dir) = &self.cfg.kv_dir else {
            return Err("未配置组件 kv 目录（[components].kv_dir）".into());
        };
        let path = dir.join(format!("{component_id}.json"));
        let raw = match std::fs::read(&path) {
            Ok(r) => r,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
            Err(e) => return Err(format!("读取 {} 失败：{e}", path.display())),
        };
        serde_json::from_slice(&raw).map_err(|e| format!("解析 {} 失败：{e}", path.display()))
    }

    /// 列出全部组件 kv（按 id 升序）。看板一次读全，避免逐个来回。
    ///
    /// 坏文件跳过而不是整批失败：一个组件的 kv 被手工改坏，不该让整个看板空白。
    pub fn kv_all(&self) -> Vec<(String, BTreeMap<String, String>)> {
        let Some(dir) = &self.cfg.kv_dir else {
            return Vec::new();
        };
        let Ok(rd) = std::fs::read_dir(dir) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for entry in rd.flatten() {
            let path = entry.path();
            if path.extension().and_then(|s| s.to_str()) != Some("json") {
                continue;
            }
            let Some(id) = path.file_stem().and_then(|s| s.to_str()) else {
                continue;
            };
            if let Ok(map) = self.kv_read(id) {
                out.push((id.to_string(), map));
            }
        }
        out.sort_by(|a, b| a.0.cmp(&b.0));
        out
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
        let mut guard = self.acquire(&loaded)?;
        let inner: &mut Inner = &mut guard;
        let list = inner.instance.tools(&mut inner.store)?;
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

    /// 组件声明的界面页。
    ///
    /// base / standard 组件恒为空表（它们的 world 没有 `ui` 出口）。
    pub fn views(&self, id: &str) -> Result<Vec<ComponentView>, HostError> {
        let loaded = self
            .loaded
            .read()
            .unwrap()
            .get(id)
            .cloned()
            .ok_or_else(|| HostError::NotLoaded(id.to_string()))?;
        let mut guard = self.acquire(&loaded)?;
        let inner: &mut Inner = &mut guard;
        let mut list = inner.instance.views(&mut inner.store)?;
        for v in &mut list {
            v.component = id.to_string();
        }
        Ok(list)
    }

    /// 收集**全部已装载组件**声明的界面页，按 `(order, id)` 升序。
    ///
    /// 与 [`ComponentHost::prompt_sections`] 同一条容错口径：单个组件读崩
    /// （trap / 返回畸形数据）不阻断其余组件——界面少一页可接受，
    /// 整块渲染不出来不可接受。
    pub fn all_views(&self) -> Vec<ComponentView> {
        let ids: Vec<String> = self.loaded.read().unwrap().keys().cloned().collect();
        let mut out: Vec<ComponentView> = Vec::new();
        for id in ids {
            match self.views(&id) {
                Ok(mut v) => out.append(&mut v),
                Err(e) => self.audit.record(&AuditEvent {
                    component: id.clone(),
                    kind: AuditKind::Trap,
                    detail: format!("读取界面声明失败：{e}"),
                }),
            }
        }
        out.sort_by(|a, b| a.order.cmp(&b.order).then_with(|| a.id.cmp(&b.id)));
        // 同 id 只留第一页：后装载者不许静默顶替别人的页。
        out.dedup_by(|a, b| a.id == b.id);
        out
    }

    /// 组件当前生效的能力集。UI「组件」页据此渲染开关状态，
    /// 也用来解释"为什么这个 full 组件调不动 http"。
    pub fn capabilities(&self, id: &str) -> Option<CapabilitySet> {
        self.loaded.read().unwrap().get(id).map(|l| l.caps)
    }

    /// 收集**全部已装载组件**注入的提示词分段，按 `order` 升序（同序按组件 id）。
    ///
    /// 什么时候调：装配期一次（装完组件、接完工具之后）。分段是组件在
    /// `prompt-sections()` 里的返回值，语义是"装配期算一次"——内核每回合重建
    /// 提示词时不会重新进组件，所以技能目录这类内容改了要重开会话才生效。
    ///
    /// 读失败不阻断：一个组件把自己的提示词段写崩了（trap、返回超大字符串），
    /// 不该让整个 Agent 起不来；记审计、跳过、继续收下一个。
    pub fn prompt_sections(&self) -> Vec<ComponentPromptSection> {
        let ids: Vec<String> = self.loaded.read().unwrap().keys().cloned().collect();
        let mut out: Vec<ComponentPromptSection> = Vec::new();
        for id in ids {
            let Some(loaded) = self.loaded.read().unwrap().get(&id).cloned() else {
                continue;
            };
            let mut guard = match self.acquire(&loaded) {
                Ok(g) => g,
                Err(e) => {
                    self.audit.record(&AuditEvent {
                        component: id.clone(),
                        kind: AuditKind::Trap,
                        detail: format!("读取提示词段失败（实例不可用）：{e}"),
                    });
                    continue;
                }
            };
            let inner: &mut Inner = &mut guard;
            match inner.instance.prompt_sections(&mut inner.store) {
                Ok(list) => {
                    for (title, body, order) in list {
                        if body.trim().is_empty() {
                            // 只有标题没有内容：塞进提示词只会白占 token。
                            continue;
                        }
                        out.push(ComponentPromptSection {
                            component: id.clone(),
                            title,
                            body,
                            order,
                        });
                    }
                }
                Err(e) => self.audit.record(&AuditEvent {
                    component: id.clone(),
                    kind: AuditKind::Trap,
                    detail: format!("读取提示词段失败：{e}"),
                }),
            }
        }
        out.sort_by(|a, b| a.order.cmp(&b.order).then_with(|| a.component.cmp(&b.component)));
        out
    }

    /// 取走组件在本回合注入的上下文注记。
    ///
    /// 由核心在回合结束前调用，塞进本轮上下文。取走即清空：注记是"本回合一次性"
    /// 的，重复注入会让同一句话在上下文里越堆越多。
    pub fn take_notes(&self, id: &str) -> Vec<String> {
        let Some(loaded) = self.loaded.read().unwrap().get(id).cloned() else {
            return Vec::new();
        };
        let Ok(mut guard) = self.acquire(&loaded) else {
            // 实例重建不出来（组件文件被删等）：没有实例也就没有注记。
            return Vec::new();
        };
        core::mem::take(&mut guard.store.data_mut().notes)
    }

    /// 取走**所有**组件在本回合注入的注记，按组件 id 排序拼接。
    ///
    /// 核心不应该知道有哪些组件（否则每装一个组件就得同步改核心），
    /// 所以提供一个"全取"入口；单个组件仍可用 [`Self::take_notes`]。
    pub fn drain_notes(&self) -> Vec<String> {
        let loaded: Vec<Arc<Loaded>> = self.loaded.read().unwrap().values().cloned().collect();
        let mut out = Vec::new();
        for l in loaded {
            if let Ok(mut guard) = self.acquire(&l) {
                out.extend(core::mem::take(&mut guard.store.data_mut().notes));
            }
        }
        out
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
                    caps: l.caps.iter().map(|c| c.as_str().to_string()).collect(),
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

    /// 复位某个组件的熔断计数（"我修好了，再试一次"）。
    ///
    /// 熔断状态只活在进程内：删掉这一条等于回到 Closed。返回该组件此前是否有
    /// 熔断记录——没有记录时前端要说"本来就没熔断"，而不是假装复位成功。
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

    fn epoch_ticks(&self, timeout_ms: u64) -> u64 {
        let tick = self.cfg.epoch_tick.as_millis().max(1) as u64;
        (timeout_ms / tick).max(1)
    }
}

/// 把 trap 归类：超时与崩溃必须分开记账。
///
/// 动机：两者对用户是完全不同的信号——"插件太慢"要调限额，"插件崩了"要修代码。
///
/// 实现上有个坑：wasmtime 的 error 顶层 Display 只有
/// `error while executing at wasm backtrace: ...`，**真正原因**
/// （`wasm trap: interrupt` / `all fuel consumed by WebAssembly`）在最底层。
/// 所以必须遍历整条 source 链——只看 `to_string()` 会把所有超时都误判成崩溃
/// （这正是第一版写成 `msg.contains("epoch")` 时踩到的）。
fn classify_trap(err: &wasmtime::Error) -> AuditKind {
    let mut cur: Option<&(dyn std::error::Error + 'static)> = Some(err.as_ref());
    while let Some(e) = cur {
        let s = e.to_string();
        if s.contains("interrupt") || s.contains("epoch") || s.contains("fuel") {
            return AuditKind::Timeout;
        }
        cur = e.source();
    }
    AuditKind::Trap
}

impl Drop for ComponentHost {    fn drop(&mut self) {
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

/// 组件声明的一页界面（宿主侧 DTO）。
///
/// 与 [`ToolSpec`] 同样刻意不依赖上层 crate：宿主只负责"把组件说的搬出来"，
/// 如何与产品页面合并、叫什么名字、画成什么样，都是装配层与前端的事。
///
/// WIT 的 `body` 是 variant，这里折成 `kind` + 四个可空列表。原因：
/// 宿主侧的职责是**转交**，不是解释；把 variant 原样搬过来只会让上层
/// 为四种形态各写一次 match，而它反正要按形态分别渲染。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ComponentView {
    pub id: String,
    pub title: String,
    pub desc: String,
    pub icon: String,
    pub order: u32,
    /// 页级动作名（页头按钮）。宿主白名单外的名字会被装配层丢弃。
    pub actions: Vec<String>,
    /// 页内内容块，自上而下。空 = 该页暂无数据（宿主显示空状态）。
    pub blocks: Vec<ViewBlock>,
    /// 声明它的组件 id（宿主填，组件自己拿不到也改不了）。
    pub component: String,
}

/// 页内一块内容。与 WIT 的 `block` variant 一一对应。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ViewBlock {
    Stats(Vec<ViewStat>),
    Entries(Vec<ViewRow>),
    Table { columns: Vec<ViewColumn>, rows: Vec<ViewRow> },
    /// 表单：字段 + 提交动作名（None = 只读展示）。
    Form { fields: Vec<ViewField>, submit: Option<String> },
    /// 分列看板（任务板）：列是结构，不是样式。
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
    /// 行实体 id（不显示，只用于动作路由）。
    pub key: String,
    pub cells: Vec<String>,
    pub tone: String,
    pub actions: Vec<String>,
}

/// 看板的一列。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ViewLane {
    pub id: String,
    pub title: String,
    pub rows: Vec<ViewRow>,
}

/// `form` 形态的一个可编辑项。`kind` 与 `types.field-kind` 同名
/// （text/secret/boolean/items/path/int/float/slider/choice）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ViewField {
    pub key: String,
    pub label: String,
    pub help: String,
    pub kind: String,
    /// 仅 `choice` 有值。
    pub options: Vec<String>,
    pub section: String,
    pub restart: bool,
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

/// 组件 id 是否可安全用作文件名。
///
/// kv 文件是按 id 拼路径的，`../x` 这类 id 能写到 kv 目录之外。
/// 合法形状与清单校验一致：小写字母/数字/`.`/`-`/`_`，且不含路径分隔符。
fn is_safe_id(id: &str) -> bool {
    !id.is_empty()
        && !id.contains("..")
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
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
            wasm_with_manifest(&format!(
                r#"{{"id":"x.z","name":"x","version":"0.1.0","abi":"{}","sandbox":"full"}}"#,
                manifest::ABI_VERSION
            )),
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

    #[test]
    fn business_errors_are_rendered_as_readable_text() {
        use bindings::exports::windpencil::wpa::core::ToolError as E;
        assert_eq!(
            render_base_error(&E::InvalidArgs("缺少 text".into())),
            "参数错误：缺少 text"
        );
        assert_eq!(
            render_base_error(&E::PermissionDenied("越界".into())),
            "权限不足：越界"
        );
        assert!(render_base_error(&E::Timeout).contains("超时"));
        assert_eq!(
            render_base_error(&E::Runtime("boom".into())),
            "组件运行失败：boom"
        );

        // 三套 world 的措辞必须一致：同一个错误换个 sandbox 就变说法，模型学不到规律。
        let s = render_std_error(
            &bindings_std::exports::windpencil::wpa::core::ToolError::InvalidArgs("x".into()),
        );
        let f = render_full_error(
            &bindings_full::exports::windpencil::wpa::core::ToolError::InvalidArgs("x".into()),
        );
        assert_eq!(s, "参数错误：x");
        assert_eq!(f, "参数错误：x");
    }
}
