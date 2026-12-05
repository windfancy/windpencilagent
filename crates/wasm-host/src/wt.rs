//! `wt@1.0.0` 组件的装载与调用（新契约路径）。
//!
//! ## 与 `host.rs` 的关系
//!
//! `host.rs` 是**旧契约**（`wpa@1.4`，六个具名能力接口 + 三套 world）的实现，
//! 正在被本模块取代；两者共用 `manifest` / `policy` / `breaker` / `wasi_shim`。
//! 切换完成后 `host.rs` 整体删除，公共 API 由本模块接管。
//!
//! ## 为什么能力面收敛成一张方法表
//!
//! 旧契约给 kv / http / 文件 / 进程 / 工具回调各开一个接口：加一种能力就要改
//! WIT、重编所有组件。wt 把它们收成一个 `host.call(method, payload)`，
//! 方法集演进不需要改 ABI——代价是参数没有编译期类型，靠宿主侧 serde 严格校验。
//!
//! ## 安全底线（不因兼容而放宽）
//!
//! - 只链 `host` + 最小 WASI（clocks/poll/random，cli 与 streams 是桩）；
//! - **不链 `wasi:filesystem` / `wasi:sockets`**：文件与网络只能走 `host.call`，
//!   由宿主逐次做路径规范化、域名白名单与审批；
//! - `environment` 返回空表：组件读不到宿主环境变量。

use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

use wasmtime::component::{Component, Linker, ResourceTable};
use wasmtime::{Config, Engine, Store, StoreLimits, StoreLimitsBuilder};

use crate::abi::{wt, wt_full};
use crate::host::{ComponentReply, DetailBody, FileRef, ToolSpec};
use crate::manifest::PluginManifest;
use crate::wasi_shim::WasiCtx;

/// 组件触达外部世界的**唯一**出口。
///
/// 实现在装配层（`wpa-engine`）：那里才知道 http 白名单、文件授权根、进程
/// 白名单与审计落点。宿主只负责"是不是声明过这个能力"。
pub trait HostCall: Send + Sync {
    /// `method` 见 `docs/wt-host-call.md`；`payload` 是 JSON 对象字符串。
    /// 成功返回 JSON 字符串，失败返回人话（越权 / 参数错 / 外部世界失败）。
    fn call(&self, component: &str, method: &str, payload: &str) -> Result<String, String>;

    /// 装载时登记组件声明的能力。
    ///
    /// 由宿主在 `load()` 里调（能力已按用户配置裁剪过），默认空实现：
    /// 只做纯计算、不碰 `host.call` 的提供者不需要关心这件事。
    fn grant(&self, _component: &str, _caps: &[String]) {}
}

/// 没注入提供者时的默认实现：**一律拒绝**（fail-closed）。
pub struct NoHostCall;

impl HostCall for NoHostCall {
    fn call(&self, _component: &str, method: &str, _payload: &str) -> Result<String, String> {
        Err(format!("宿主未注入能力提供者，拒绝 host.call({method})"))
    }
}

/// 组件 Store 的状态：WASI 桩 + 日志 + 能力出口。
pub struct WtState {
    pub table: ResourceTable,
    pub monotonic_start: Instant,
    /// 组件通过 `host.log` 打的日志（装载期问题、组件自述都在这）。
    pub logs: Vec<String>,
    limits: StoreLimits,
    call: Arc<dyn HostCall>,
    component: String,
}

impl WasiCtx for WtState {
    fn table(&mut self) -> &mut ResourceTable {
        &mut self.table
    }

    fn monotonic_start(&self) -> Instant {
        self.monotonic_start
    }
}

// WASI 桩：与正式路径共用同一份实现（宏展开，见 `wasi_shim.rs`）。
crate::impl_wasi_hosts!(WtState);

// 两套 world 生成的是**名义不同**的 trait，只能各实现一次（body 完全相同）。
// 用宏包一层，避免两份实现日后改一处漏一处。
macro_rules! impl_wt_host {
    ($host:path, $types:path, $level:path, $err:path, $denied:path) => {
        impl $types for WtState {}

        impl $host for WtState {
            fn log(&mut self, level: $level, message: String) -> Result<(), wasmtime::Error> {
                let tag = level_tag(&format!("{level:?}"));
                self.logs.push(format!("[{tag}] {message}"));
                Ok(())
            }

            fn call(
                &mut self,
                method: String,
                payload: String,
            ) -> Result<Result<String, $err>, wasmtime::Error> {
                let component = self.component.clone();
                let out = self.call.call(&component, &method, &payload);
                // 失败一律折成 denied：宿主侧的人话里已经带了原因，细分成五档
                // 只会让组件为"猜是哪一类失败"写五段分支，收益为零。
                Ok(out.map_err($denied))
            }
        }
    };
}

/// `host.log` 的档位 → 审计/日志里的标签。
fn level_tag(level: &str) -> &'static str {
    if level.contains("Debug") {
        "debug"
    } else if level.contains("Warn") {
        "warn"
    } else if level.contains("Error") {
        "error"
    } else {
        "info"
    }
}

impl_wt_host!(
    wt::windtoolkit::wt::host::Host,
    wt::windtoolkit::wt::types::Host,
    wt::windtoolkit::wt::host::Level,
    wt::windtoolkit::wt::types::HostError,
    wt::windtoolkit::wt::types::HostError::Denied
);

impl_wt_host!(
    wt_full::windtoolkit::wt::host::Host,
    wt_full::windtoolkit::wt::types::Host,
    wt_full::windtoolkit::wt::host::Level,
    wt_full::windtoolkit::wt::types::HostError,
    wt_full::windtoolkit::wt::types::HostError::Denied
);

/// 一个已装载的 wt 组件。
///
/// 手写 `Debug`：内部握着 wasmtime 的 Engine/Component，派生不出来；
/// 只报"装了什么"，够定位问题又不泄内部结构。
pub struct WtComponent {
    engine: Engine,
    component: Component,
    pub manifest: PluginManifest,
    pub tools: Vec<ToolSpec>,
    pub logs: Vec<String>,
    /// 是否按 `plugin-full`（带页面与钩子）装载。
    pub full: bool,
    host_call: Arc<dyn HostCall>,
    limits: Limits,
}

/// 与 `host::Limits` 同口径的单次装载参数。
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    pub fuel: u64,
    pub max_memory_bytes: usize,
    pub timeout_ms: u64,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            fuel: 1_000_000_000,
            max_memory_bytes: 128 * 1024 * 1024,
            timeout_ms: 30_000,
        }
    }
}

fn engine() -> Result<Engine, String> {
    let mut cfg = Config::new();
    cfg.wasm_component_model(true);
    // 用 fuel 兜住死循环：epoch 中断需要一个周期性 `increment_epoch` 的线程，
    // 而本路径是**按调用新建 Store** 的短生命周期执行，起线程得不偿失。
    // 真正需要墙钟超时的场景（长任务）由装配层用 host.call 的 job 机制兜。
    cfg.consume_fuel(true);
    Engine::new(&cfg).map_err(|e| format!("wasmtime 引擎创建失败：{e}"))
}

impl std::fmt::Debug for WtComponent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WtComponent")
            .field("id", &self.manifest.id)
            .field("abi", &self.manifest.abi)
            .field("tools", &self.tools.len())
            .field("full", &self.full)
            .finish()
    }
}

impl WtComponent {
    /// 装载并读清单（`describe()` + `tools()`）。
    ///
    /// 先试 `plugin-full`（带页面/钩子），失败再退 `plugin`：导出多的组件必须
    /// 先试，否则带页面的组件会被当成纯工具装载，页面永远拿不到。
    pub fn load(path: &Path, host_call: Arc<dyn HostCall>, limits: Limits) -> Result<Self, String> {
        let engine = engine()?;
        let bytes = std::fs::read(path).map_err(|e| format!("读组件失败：{e}"))?;
        let component =
            Component::new(&engine, &bytes).map_err(|e| format!("编译组件失败：{e}"))?;
        let id = path
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| "component".into());

        let mut last_err = String::new();
        for full in [true, false] {
            match Self::instantiate(&engine, &component, &id, full, host_call.clone(), limits) {
                Ok((manifest, tools, logs)) => {
                    return Ok(Self {
                        engine,
                        component,
                        manifest,
                        tools,
                        logs,
                        full,
                        host_call,
                        limits,
                    })
                }
                Err(e) => last_err = e,
            }
        }
        Err(format!(
            "组件 {id} 既不能按 plugin-full 也不能按 plugin 装载：{last_err}"
        ))
    }

    fn linker(engine: &Engine, full: bool) -> Result<Linker<WtState>, String> {
        let mut linker: Linker<WtState> = Linker::new(engine);
        let linked = if full {
            wt_full::PluginFull::add_to_linker::<WtState, wasmtime::component::HasSelf<WtState>>(
                &mut linker,
                |s| s,
            )
        } else {
            wt::Plugin::add_to_linker::<WtState, wasmtime::component::HasSelf<WtState>>(
                &mut linker,
                |s| s,
            )
        };
        linked.map_err(|e| format!("注册宿主接口失败：{e}"))?;
        // 组件 std 会 import WASI 子集（clocks/poll/random + cli 桩）。
        // 没有 WASI 的组件也不受影响：linker 里多注册的接口不会被要求实现。
        crate::abi::wasi::WasiMin::add_to_linker::<WtState, wasmtime::component::HasSelf<WtState>>(
            &mut linker,
            |s| s,
        )
        .map_err(|e| format!("注册 WASI 桩失败：{e}"))?;
        Ok(linker)
    }

    fn new_store(
        engine: &Engine,
        host_call: Arc<dyn HostCall>,
        id: &str,
        limits: Limits,
    ) -> Store<WtState> {
        let state = WtState {
            table: ResourceTable::new(),
            monotonic_start: Instant::now(),
            logs: Vec::new(),
            limits: StoreLimitsBuilder::new()
                .memory_size(limits.max_memory_bytes)
                .build(),
            call: host_call,
            component: id.to_string(),
        };
        let mut store = Store::new(engine, state);
        store.limiter(|s| &mut s.limits);
        // 设不进 fuel 说明引擎没开 consume_fuel —— 那就不设，别让"没燃料"
        // 变成"一进组件就 trap"（这条踩过：默认 fuel 是 0）。
        let _ = store.set_fuel(limits.fuel);
        store
    }

    fn instantiate(
        engine: &Engine,
        component: &Component,
        id: &str,
        full: bool,
        host_call: Arc<dyn HostCall>,
        limits: Limits,
    ) -> Result<(PluginManifest, Vec<ToolSpec>, Vec<String>), String> {
        let linker = Self::linker(engine, full)?;
        let mut store = Self::new_store(engine, host_call, id, limits);

        if full {
            let inst = wt_full::PluginFull::instantiate(&mut store, component, &linker)
                .map_err(|e| format!("实例化（plugin-full）失败：{e}"))?;
            let core = inst.windtoolkit_wt_core();
            let manifest = core
                .call_describe(&mut store)
                .map_err(|e| format!("describe() 失败：{e}"))?;
            let tools = core
                .call_tools(&mut store)
                .map_err(|e| format!("tools() 失败：{e}"))?;
            let manifest = convert_manifest_full(manifest);
            let tools = tools.into_iter().map(convert_tool_full).collect();
            Ok((manifest, tools, store.data().logs.clone()))
        } else {
            let inst = wt::Plugin::instantiate(&mut store, component, &linker)
                .map_err(|e| format!("实例化（plugin）失败：{e}"))?;
            let core = inst.windtoolkit_wt_core();
            let manifest = core
                .call_describe(&mut store)
                .map_err(|e| format!("describe() 失败：{e}"))?;
            let tools = core
                .call_tools(&mut store)
                .map_err(|e| format!("tools() 失败：{e}"))?;
            let manifest = convert_manifest_base(manifest);
            let tools = tools.into_iter().map(convert_tool_base).collect();
            Ok((manifest, tools, store.data().logs.clone()))
        }
    }

    /// 取组件声明的页面（`ui` 导出）。非 full 组件没有页面。
    pub fn views(&self) -> Vec<crate::host::ComponentView> {
        if !self.full {
            return Vec::new();
        }
        let Ok(linker) = Self::linker(&self.engine, true) else {
            return Vec::new();
        };
        let mut store =
            Self::new_store(&self.engine, self.host_call.clone(), &self.manifest.id, self.limits);
        let Ok(inst) = wt_full::PluginFull::instantiate(&mut store, &self.component, &linker) else {
            return Vec::new();
        };
        match inst.windtoolkit_wt_ui().call_views(&mut store) {
            Ok(v) => v.into_iter().map(convert_view).collect(),
            Err(_) => Vec::new(),
        }
    }

    /// 取组件注入的提示词分段。
    pub fn prompt_sections(&self) -> Vec<crate::host::ComponentPromptSection> {
        let Ok(linker) = Self::linker(&self.engine, self.full) else {
            return Vec::new();
        };
        let mut store =
            Self::new_store(&self.engine, self.host_call.clone(), &self.manifest.id, self.limits);
        if self.full {
            let Ok(inst) = wt_full::PluginFull::instantiate(&mut store, &self.component, &linker)
            else {
                return Vec::new();
            };
            match inst.windtoolkit_wt_core().call_prompt_sections(&mut store) {
                Ok(v) => v.into_iter().map(convert_prompt_full).collect(),
                Err(_) => Vec::new(),
            }
        } else {
            let Ok(inst) = wt::Plugin::instantiate(&mut store, &self.component, &linker) else {
                return Vec::new();
            };
            match inst.windtoolkit_wt_core().call_prompt_sections(&mut store) {
                Ok(v) => v.into_iter().map(convert_prompt_base).collect(),
                Err(_) => Vec::new(),
            }
        }
    }

    /// 投递一个事件给 `hooks` 导出。没有该导出（非 full）返回 `Pass`。
    pub fn on_event(&self, ev: &crate::hook::PluginEvent) -> Result<crate::hook::Verdict, String> {
        if !self.full {
            return Ok(crate::hook::Verdict::Pass);
        }
        let linker = Self::linker(&self.engine, true)?;
        let mut store =
            Self::new_store(&self.engine, self.host_call.clone(), &self.manifest.id, self.limits);
        let inst = wt_full::PluginFull::instantiate(&mut store, &self.component, &linker)
            .map_err(|e| format!("实例化失败：{e}"))?;
        let wit_ev = wt_full::exports::windtoolkit::wt::hooks::PluginEvent {
            kind: to_wit_kind(ev.kind),
            turn: ev.turn,
            tool: ev.tool.clone(),
            risk: ev.risk.as_deref().map(to_wit_risk),
            payload: ev.payload.clone(),
        };
        let v = inst
            .windtoolkit_wt_hooks()
            .call_on_event(&mut store, &wit_ev)
            .map_err(|e| format!("钩子执行失败：{e}"))?;
        Ok(from_wit_verdict(v))
    }

    /// 调一次工具。每次调用用新 Store（实例不跨调用复用），
    /// 组件状态一律落 kv/文件——这是"组件近乎无状态"的前提。
    pub fn call(&self, tool: &str, args: &str) -> Result<ComponentReply, String> {
        let linker = Self::linker(&self.engine, self.full)?;
        let mut store = Self::new_store(&self.engine, self.host_call.clone(), &self.manifest.id, self.limits);
        let started = Instant::now();

        let result = if self.full {
            let inst = wt_full::PluginFull::instantiate(&mut store, &self.component, &linker)
                .map_err(|e| format!("实例化失败：{e}"))?;
            let req = wt_full::windtoolkit::wt::types::ToolRequest {
                tool: tool.to_string(),
                args: args.to_string(),
            };
            let r = inst
                .windtoolkit_wt_core()
                .call_call(&mut store, &req)
                .map_err(|e| format!("调用失败：{e}"))?;
            r.map(convert_reply_full).map_err(convert_error_full)
        } else {
            let inst = wt::Plugin::instantiate(&mut store, &self.component, &linker)
                .map_err(|e| format!("实例化失败：{e}"))?;
            let req = wt::windtoolkit::wt::types::ToolRequest {
                tool: tool.to_string(),
                args: args.to_string(),
            };
            let r = inst
                .windtoolkit_wt_core()
                .call_call(&mut store, &req)
                .map_err(|e| format!("调用失败：{e}"))?;
            r.map(convert_reply_base).map_err(convert_error_base)
        };

        match result {
            Ok(mut reply) => {
                if reply.duration_ms == 0 {
                    reply.duration_ms = started.elapsed().as_millis() as u64;
                }
                Ok(reply)
            }
            Err(msg) => Err(msg),
        }
    }
}

// ---------------------------------------------------------------------------
// WIT → 宿主 DTO
// ---------------------------------------------------------------------------

fn convert_manifest_base(m: wt::windtoolkit::wt::types::PluginManifest) -> PluginManifest {
    PluginManifest {
        id: m.id,
        name: m.name,
        version: m.version,
        abi: m.abi,
        sandbox: m.sandbox,
        description: m.description,
        capabilities: m.capabilities,
        // wt 的清单没有这三项（它们是旧契约的装配概念）。
        depends_on: Vec::new(),
        phases: Vec::new(),
        min_host_version: m.min_host_version,
        hook_priority: 0,
    }
}

fn convert_manifest_full(m: wt_full::windtoolkit::wt::types::PluginManifest) -> PluginManifest {
    PluginManifest {
        id: m.id,
        name: m.name,
        version: m.version,
        abi: m.abi,
        sandbox: m.sandbox,
        description: m.description,
        capabilities: m.capabilities,
        depends_on: Vec::new(),
        phases: Vec::new(),
        min_host_version: m.min_host_version,
        hook_priority: 0,
    }
}

fn risk_str_base(r: wt::windtoolkit::wt::types::RiskTier) -> String {
    use wt::windtoolkit::wt::types::RiskTier as R;
    match r {
        R::None => "none",
        R::Low => "low",
        R::Medium => "medium",
        R::High => "high",
        R::Critical => "critical",
    }
    .to_string()
}

fn risk_str_full(r: wt_full::windtoolkit::wt::types::RiskTier) -> String {
    use wt_full::windtoolkit::wt::types::RiskTier as R;
    match r {
        R::None => "none",
        R::Low => "low",
        R::Medium => "medium",
        R::High => "high",
        R::Critical => "critical",
    }
    .to_string()
}

fn convert_tool_base(t: wt::windtoolkit::wt::types::ToolSpec) -> ToolSpec {
    ToolSpec {
        name: t.name,
        brief: t.brief,
        description: t.description,
        input_schema: t.input_schema,
        capabilities: t.capabilities,
        risk: risk_str_base(t.risk),
    }
}

fn convert_tool_full(t: wt_full::windtoolkit::wt::types::ToolSpec) -> ToolSpec {
    ToolSpec {
        name: t.name,
        brief: t.brief,
        description: t.description,
        input_schema: t.input_schema,
        capabilities: t.capabilities,
        risk: risk_str_full(t.risk),
    }
}

fn detail_base(d: wt::windtoolkit::wt::types::DetailBody) -> DetailBody {
    use wt::windtoolkit::wt::types::DetailBody as D;
    match d {
        D::Text(s) => DetailBody::Text(s),
        D::Json(s) => DetailBody::Json(s),
        D::FileRef(f) => DetailBody::FileRef(FileRef {
            path: f.path,
            mime: f.mime,
            bytes: f.bytes,
        }),
    }
}

fn detail_full(d: wt_full::windtoolkit::wt::types::DetailBody) -> DetailBody {
    use wt_full::windtoolkit::wt::types::DetailBody as D;
    match d {
        D::Text(s) => DetailBody::Text(s),
        D::Json(s) => DetailBody::Json(s),
        D::FileRef(f) => DetailBody::FileRef(FileRef {
            path: f.path,
            mime: f.mime,
            bytes: f.bytes,
        }),
    }
}

fn convert_reply_base(r: wt::windtoolkit::wt::types::ToolReply) -> ComponentReply {
    ComponentReply {
        ok: r.ok,
        summary: r.summary,
        detail: r.detail.map(detail_base),
        duration_ms: r.duration_ms,
    }
}

fn convert_reply_full(r: wt_full::windtoolkit::wt::types::ToolReply) -> ComponentReply {
    ComponentReply {
        ok: r.ok,
        summary: r.summary,
        detail: r.detail.map(detail_full),
        duration_ms: r.duration_ms,
    }
}

fn convert_error_base(e: wt::windtoolkit::wt::types::ToolError) -> String {
    use wt::windtoolkit::wt::types::ToolError as E;
    match e {
        E::InvalidArgs(m) => format!("参数不合法：{m}"),
        E::PermissionDenied(m) => format!("越权：{m}"),
        E::Timeout => "组件超时".into(),
        E::Runtime(m) => format!("组件内部错误：{m}"),
    }
}

fn convert_error_full(e: wt_full::windtoolkit::wt::types::ToolError) -> String {
    use wt_full::windtoolkit::wt::types::ToolError as E;
    match e {
        E::InvalidArgs(m) => format!("参数不合法：{m}"),
        E::PermissionDenied(m) => format!("越权：{m}"),
        E::Timeout => "组件超时".into(),
        E::Runtime(m) => format!("组件内部错误：{m}"),
    }
}

// ---------------------------------------------------------------------------
// 页面 / 提示词 / 钩子
// ---------------------------------------------------------------------------

fn convert_field(f: wt_full::exports::windtoolkit::wt::ui::Field) -> crate::host::ViewField {
    crate::host::ViewField {
        key: f.key,
        label: f.label,
        help: f.help,
        kind: field_kind_name(&f.kind),
        options: match f.kind {
            wt_full::exports::windtoolkit::wt::ui::FieldKind::Choice(opts) => opts,
            _ => Vec::new(),
        },
        section: f.section,
        restart: f.restart,
    }
}

fn field_kind_name(k: &wt_full::exports::windtoolkit::wt::ui::FieldKind) -> String {
    use wt_full::exports::windtoolkit::wt::ui::FieldKind as K;
    match k {
        K::Text => "text",
        K::Secret => "secret",
        K::Boolean => "boolean",
        K::Items => "items",
        K::Path(true) => "dir",
        K::Path(false) => "path",
        K::Int(_) => "int",
        K::Float(_) => "float",
        K::Slider(_) => "slider",
        K::Choice(_) => "choice",
    }
    .to_string()
}

fn convert_row(r: wt_full::exports::windtoolkit::wt::ui::Row) -> crate::host::ViewRow {
    crate::host::ViewRow {
        key: r.key,
        cells: r.cells,
        tone: r.tone,
        actions: r.actions,
    }
}

fn convert_view(v: wt_full::exports::windtoolkit::wt::ui::View) -> crate::host::ComponentView {
    use wt_full::exports::windtoolkit::wt::ui::Block as B;
    let blocks = v
        .blocks
        .into_iter()
        .map(|b| match b {
            B::Stats(items) => crate::host::ViewBlock::Stats(
                items
                    .into_iter()
                    .map(|s| crate::host::ViewStat {
                        label: s.label,
                        value: s.value,
                        hint: s.hint,
                    })
                    .collect(),
            ),
            B::Entries(rows) => {
                crate::host::ViewBlock::Entries(rows.into_iter().map(convert_row).collect())
            }
            B::Table((cols, rows)) => crate::host::ViewBlock::Table {
                columns: cols
                    .into_iter()
                    .map(|c| crate::host::ViewColumn {
                        key: c.key,
                        label: c.label,
                        weight: c.weight,
                    })
                    .collect(),
                rows: rows.into_iter().map(convert_row).collect(),
            },
            B::Form(f) => crate::host::ViewBlock::Form {
                fields: f.fields.into_iter().map(convert_field).collect(),
                submit: f.submit,
            },
            B::Board(lanes) => crate::host::ViewBlock::Board(
                lanes
                    .into_iter()
                    .map(|l| crate::host::ViewLane {
                        id: l.id,
                        title: l.title,
                        rows: l.rows.into_iter().map(convert_row).collect(),
                    })
                    .collect(),
            ),
        })
        .collect();
    crate::host::ComponentView {
        id: v.id,
        title: v.title,
        desc: v.desc,
        icon: v.icon,
        order: v.order,
        actions: v.actions,
        blocks,
        component: String::new(),
    }
}

fn convert_prompt_base(
    p: wt::windtoolkit::wt::types::PromptSection,
) -> crate::host::ComponentPromptSection {
    crate::host::ComponentPromptSection {
        title: p.title,
        body: p.body,
        order: p.order,
        component: String::new(),
    }
}

fn convert_prompt_full(
    p: wt_full::windtoolkit::wt::types::PromptSection,
) -> crate::host::ComponentPromptSection {
    crate::host::ComponentPromptSection {
        title: p.title,
        body: p.body,
        order: p.order,
        component: String::new(),
    }
}

fn to_wit_kind(k: crate::hook::EventKind) -> wt_full::exports::windtoolkit::wt::hooks::EventKind {
    use crate::hook::EventKind as E;
    use wt_full::exports::windtoolkit::wt::hooks::EventKind as W;
    match k {
        E::AgentStart => W::AgentStart,
        E::AgentEnd => W::AgentEnd,
        E::TurnStart => W::TurnStart,
        E::TurnEnd => W::TurnEnd,
        E::BeforeLlm => W::BeforeLlm,
        E::AfterLlm => W::AfterLlm,
        E::BeforeTool => W::BeforeTool,
        E::AfterTool => W::AfterTool,
        E::BeforeCompact => W::BeforeCompact,
        E::Context => W::Context,
    }
}

fn to_wit_risk(r: &str) -> wt_full::windtoolkit::wt::types::RiskTier {
    use wt_full::windtoolkit::wt::types::RiskTier as R;
    match r {
        "low" => R::Low,
        "medium" => R::Medium,
        "high" => R::High,
        "critical" => R::Critical,
        _ => R::None,
    }
}

fn from_wit_verdict(v: wt_full::exports::windtoolkit::wt::hooks::Verdict) -> crate::hook::Verdict {
    use crate::hook::Verdict as V;
    use wt_full::exports::windtoolkit::wt::hooks::Verdict as W;
    match v {
        W::Pass => V::Pass,
        W::Allow => V::Allow,
        W::Ask(m) => V::Ask(m),
        W::Deny(m) => V::Deny(m),
        W::Modify(m) => V::Modify(m),
        W::Steer(m) => V::Steer(m),
        W::FollowUp(m) => V::FollowUp(m),
    }
}
