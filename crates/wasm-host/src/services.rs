//! 宿主能力闸门：组件能触达外部世界的**唯一**出口。
//!
//! 分层理由（依赖方向铁律）：
//! - 本 crate 是运行时，**不认识任何业务词汇**，也不该把 `reqwest` / `tokio::process`
//!   拖进依赖图（WASM 宿主必须能在任何机器上零 C 依赖编译）。
//! - 真正的 http 客户端、进程执行器、核心工具表都由上层（`wpa-core`）实现本文件的
//!   trait 后注入；宿主只负责"是否允许调用、调用结果怎么转成契约类型"。
//! - 默认实现 `NoServices` **一律拒绝**：没注入就是没能力，fail-closed。
//!
//! 文件能力（`FsPolicy`）是唯一在本 crate 内实现的：路径规范化与前缀校验是纯 OS
//! 逻辑，不含业务语义，放在这里可以保证"无论谁注入、注入什么，越界路径都出不去"。

use std::path::{Component as PathComponent, Path, PathBuf};
use std::sync::Arc;

use crate::{ComponentReply, ToolSpec};

// ---------------------------------------------------------------------------
// 能力 DTO：与 WIT `host.wit` 逐字段对应，但**故意**不复用生成类型
// ---------------------------------------------------------------------------
//
// 生成类型挂在 `bindings_full` 下，一旦被 service 实现引用，上层实现就要依赖
// wasmtime 的绑定模块；用独立 DTO 后，`wpa-core` 只需认 `ComponentServices`。

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpRequest {
    pub method: String,
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Option<String>,
    pub timeout_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpResponse {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: String,
    pub truncated: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecRequest {
    pub program: String,
    pub args: Vec<String>,
    pub cwd: Option<String>,
    pub timeout_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecResult {
    pub status: i32,
    pub stdout: String,
    pub stderr: String,
    pub truncated: bool,
}

/// 一次工具回调的完整上下文。
///
/// 为什么要带 `workspace_root` / `read_only`：组件回调 `read` 时，路径校验必须
/// 用**内核当前会话**的根与只读标志。只给 `tool + args` 等于让回调工具在"没有
/// 工作区"的上下文里跑——结果是一片"越权"报错，或者更糟：某天有人给它配了默认根。
///
/// 谁填的：宿主。宿主的值来自内核上一次 `begin_call`，组件无法伪造。
#[derive(Debug, Clone, Default)]
pub struct InvokeCtx {
    /// 发起回调的组件 id。
    pub component: String,
    pub tool: String,
    pub args: String,
    pub turn: u64,
    pub session_id: String,
    pub workspace_root: Option<std::path::PathBuf>,
    pub scope: Vec<String>,
    pub denylist: Vec<String>,
    pub read_only: bool,
}

/// 能力提供者返回的错误：**区分"不许"与"失败"**。
///
/// 合成一个 `String` 会让被拒绝的出站请求看起来像网络故障，组件（和模型）
/// 就会反复重试一个永远不可能成功的调用。这里的分类会一路翻译成
/// `tool-error::permission-denied / invalid-args / runtime`。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServiceError {
    /// 策略拒绝：再试一百次也一样。
    Denied(String),
    /// 参数不合法（调用方自己的错，改参数可解）。
    InvalidArgs(String),
    /// 真的没成（网络、DNS、子进程异常）。
    Failed(String),
}

impl ServiceError {
    pub fn denied(m: impl Into<String>) -> Self {
        Self::Denied(m.into())
    }
    pub fn invalid(m: impl Into<String>) -> Self {
        Self::InvalidArgs(m.into())
    }
    pub fn failed(m: impl Into<String>) -> Self {
        Self::Failed(m.into())
    }

    pub fn message(&self) -> &str {
        match self {
            Self::Denied(m) | Self::InvalidArgs(m) | Self::Failed(m) => m,
        }
    }
}

/// 上层注入的能力提供者。
///
/// 每个方法都带 `component`：实现方要按组件做二次白名单（域名、可执行文件、
/// 可调工具），宿主不做业务判断。
pub trait ComponentServices: Send + Sync + 'static {
    /// 出站 HTTP。默认拒绝。
    fn http(&self, component: &str, req: HttpRequest) -> Result<HttpResponse, ServiceError> {
        let _ = req;
        Err(ServiceError::denied(format!(
            "{component}: 宿主未安装 http 提供者（出站请求被拒绝）"
        )))
    }

    /// 进程执行。默认拒绝。
    fn exec(&self, component: &str, req: ExecRequest) -> Result<ExecResult, ServiceError> {
        let _ = req;
        Err(ServiceError::denied(format!(
            "{component}: 宿主未安装 process 提供者（进程执行被拒绝）"
        )))
    }

    /// 回调核心工具。默认拒绝。
    ///
    /// 递归深度由宿主管（上限 1），实现方**不需要**再判深度；
    /// 但实现方仍然必须自己做审批/风险判定——这里是"组件请求"，不是"已批准"。
    fn invoke(&self, cx: InvokeCtx) -> Result<ComponentReply, ServiceError> {
        Err(ServiceError::denied(format!(
            "{}: 宿主未安装 tools 提供者（工具回调被拒绝）",
            cx.component
        )))
    }

    /// 可供组件调用的工具面（**不含**调用方自己注册的工具，由宿主过滤）。默认空。
    fn tools(&self, component: &str) -> Vec<ToolSpec> {
        let _ = component;
        Vec::new()
    }
}

/// 默认实现：所有外部能力一律拒绝。宿主在没注入服务时用它。
pub struct NoServices;

impl ComponentServices for NoServices {}

/// 多层提供者：**按顺序尝试，第一个成功的结果胜出**。
///
/// 存在理由是职责分离：`invoke/tools` 要靠内核的工具表，`http/exec` 要拖
/// `reqwest` 与 `tokio::process`——让一个 impl 同时持有两者，等于把网络栈
/// 塞进内核的装配面。分成两个小 impl，用这个组合器拼起来。
///
/// 语义细节：
/// - 每层失败时记下错误，继续问下一层；全部失败则返回**第一条**错误
///   （最具体的那个：通常是策略层的拒绝，而不是"未安装提供者"）。
/// - `tools` 取并集、按名字去重（先声明者优先），因为不同层暴露的是不同工具。
#[derive(Default)]
pub struct Composite {
    layers: Vec<Arc<dyn ComponentServices>>,
}

impl Composite {
    pub fn new(layers: Vec<Arc<dyn ComponentServices>>) -> Self {
        Self { layers }
    }

    pub fn push(&mut self, layer: Arc<dyn ComponentServices>) {
        self.layers.push(layer);
    }
}

/// 依次尝试，返回第一个 `Ok`；全失败则第一条错误。
fn first_ok<T>(
    layers: &[Arc<dyn ComponentServices>],
    mut f: impl FnMut(&dyn ComponentServices) -> Result<T, ServiceError>,
) -> Result<T, ServiceError> {
    let mut first: Option<ServiceError> = None;
    for layer in layers {
        match f(layer.as_ref()) {
            Ok(v) => return Ok(v),
            Err(e) => {
                if first.is_none() {
                    first = Some(e);
                }
            }
        }
    }
    Err(first.unwrap_or_else(|| ServiceError::denied("没有任何能力提供者")))
}

impl ComponentServices for Composite {
    fn http(&self, component: &str, req: HttpRequest) -> Result<HttpResponse, ServiceError> {
        first_ok(&self.layers, |l| l.http(component, req.clone()))
    }

    fn exec(&self, component: &str, req: ExecRequest) -> Result<ExecResult, ServiceError> {
        first_ok(&self.layers, |l| l.exec(component, req.clone()))
    }

    fn invoke(&self, cx: InvokeCtx) -> Result<ComponentReply, ServiceError> {
        first_ok(&self.layers, |l| l.invoke(cx.clone()))
    }

    fn tools(&self, component: &str) -> Vec<ToolSpec> {
        let mut out: Vec<ToolSpec> = Vec::new();
        for layer in &self.layers {
            for spec in layer.tools(component) {
                if !out.iter().any(|t| t.name == spec.name) {
                    out.push(spec);
                }
            }
        }
        out
    }
}

// ---------------------------------------------------------------------------
// 文件能力：授权根 + 前缀校验
// ---------------------------------------------------------------------------

/// 文件访问策略。
///
/// 三条硬约束：
/// 1. **只接受绝对路径**——组件没有 cwd 的概念，相对路径一律拒绝；
/// 2. **拒绝任何 `..` 组件**——不做"先拼再规范化"的博弈，直接不认；
/// 3. **规范化后必须落在某个授权根内**——`canonicalize` 会解开符号链接，
///    因此链接逃逸也会被前缀校验挡住。
///
/// 默认 `roots` 为空 = 拒绝全部访问。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FsPolicy {
    /// 授权根（可以是文件或目录）。不存在或不可规范化的根视为无效，不放行。
    pub roots: Vec<PathBuf>,
    /// 是否允许写。只读时 `write` 直接拒绝，不做"先写后删"的花招。
    pub writable: bool,
}

impl FsPolicy {
    pub fn rooted(roots: Vec<PathBuf>, writable: bool) -> Self {
        Self { roots, writable }
    }

    /// 解析一个待读路径：返回规范化后的真实路径。
    pub fn resolve_read(&self, path: &str) -> Result<PathBuf, String> {
        let p = self.prepare(path)?;
        let real = p
            .canonicalize()
            .map_err(|e| format!("无法解析 {path}：{e}"))?;
        self.ensure_within(&real)?;
        Ok(real)
    }

    /// 解析一个待写路径：文件与它的父目录都可能还不存在。
    ///
    /// 从最近的**已存在**祖先开始规范化，再把剩下的普通段接回去。
    /// 这样既能让"首次写 `<data>/memory/daily/x.md`"成立，又不放松前缀校验：
    /// - `prepare` 已拒绝 `..`，接回去的段不含上跳；
    /// - 已存在的段全部走过 `canonicalize`，所以中间某一级是指向外部的符号链接
    ///   时，会先在那一级被解析成真实路径，随后前缀校验直接拒绝。
    pub fn resolve_write(&self, path: &str) -> Result<PathBuf, String> {
        if !self.writable {
            return Err(format!("文件写入未授权：{path}"));
        }
        let p = self.prepare(path)?;
        let parent = p.parent().ok_or_else(|| format!("路径缺少父目录：{path}"))?;
        let name = p
            .file_name()
            .ok_or_else(|| format!("路径缺少文件名：{path}"))?;

        let mut anchor = parent.to_path_buf();
        let mut tail: Vec<std::ffi::OsString> = Vec::new();
        let real_parent = loop {
            match anchor.canonicalize() {
                Ok(real) => {
                    let mut full = real;
                    for seg in tail.iter().rev() {
                        full.push(seg);
                    }
                    break full;
                }
                Err(_) => {
                    // 这一级还不存在：记下来，退到上一级再试。
                    let Some(seg) = anchor.file_name().map(|s| s.to_os_string()) else {
                        return Err(format!("无法解析目录 {parent:?}：没有可用的已存在祖先"));
                    };
                    tail.push(seg);
                    if !anchor.pop() {
                        return Err(format!("无法解析目录 {parent:?}：没有可用的已存在祖先"));
                    }
                }
            }
        };

        let real = real_parent.join(name);
        self.ensure_within(&real)?;
        Ok(real)
    }

    /// 目录列举的落点校验（与读一致）。
    pub fn resolve_dir(&self, dir: &str) -> Result<PathBuf, String> {
        let real = self.resolve_read(dir)?;
        if !real.is_dir() {
            return Err(format!("不是目录：{dir}"));
        }
        Ok(real)
    }

    fn prepare(&self, path: &str) -> Result<PathBuf, String> {
        if path.trim().is_empty() {
            return Err("路径为空".to_string());
        }
        // Windows verbatim 前缀（`\\?\` / `//?/`）关掉了全部路径解析：它把 `/` 当
        // 普通字符而不是分隔符。组件拼路径一律用 `/`（跨平台写法），于是
        // `\\?\D:\data` + `/knowledge` 会变成一个非法文件名（os error 123）——
        // 而错误信息指向"路径不存在"，极难归因。剥掉前缀后再判断：
        // 两者指向同一文件，剥掉不改变语义（我们本来就禁止 `..` 与符号链接穿越）。
        let raw = path.trim();
        let raw = raw
            .strip_prefix(r"\\?\")
            .or_else(|| raw.strip_prefix("//?/"))
            .unwrap_or(raw);
        let p = PathBuf::from(raw);
        if !p.is_absolute() {
            return Err(format!("必须是绝对路径（组件没有 cwd）：{path}"));
        }
        if p.components()
            .any(|c| matches!(c, PathComponent::ParentDir))
        {
            return Err(format!("路径不得包含 `..`：{path}"));
        }
        Ok(p)
    }

    fn ensure_within(&self, real: &Path) -> Result<(), String> {
        if self.roots.is_empty() {
            return Err("宿主未配置任何文件授权根（文件能力被拒绝）".to_string());
        }
        for root in &self.roots {
            // 根不存在时 canonicalize 失败：跳过，不放行（不能因为配错根就放开）。
            if let Ok(r) = root.canonicalize() {
                if real.starts_with(&r) {
                    return Ok(());
                }
            }
        }
        Err(format!("越出授权根：{real:?}"))
    }
}

// ---------------------------------------------------------------------------
// 依赖注入的小工具
// ---------------------------------------------------------------------------

/// 工具回调深度闸门。
///
/// 设计要点（对应设计文档 §10.3 L1 的另一种解法）：
/// 组件 A 的工具回调核心工具时，A 的 Store 正被 `call()` 持锁；若核心工具又回头
/// 调 A，就会在同一把 Mutex 上死锁。这里用**全局深度 1** 直接拒绝第二层，
/// 再用 `in_hook` 拒绝"钩子里回调工具"，两条路径都进不去，也就不可能重入。
#[derive(Debug)]
pub(crate) struct DepthGuard(Arc<std::sync::atomic::AtomicU32>);

impl DepthGuard {
    pub(crate) fn enter(
        depth: Arc<std::sync::atomic::AtomicU32>,
    ) -> Result<Self, String> {
        use std::sync::atomic::Ordering;
        if depth.fetch_add(1, Ordering::SeqCst) >= 1 {
            depth.fetch_sub(1, Ordering::SeqCst);
            return Err("工具回调嵌套超限（深度上限 1）".to_string());
        }
        Ok(Self(depth))
    }
}

impl Drop for DepthGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(tag: &str) -> PathBuf {
        let base = std::env::var("CARGO_TARGET_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|_| {
                PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target")
            });
        let dir = base.join("test-tmp").join(tag);
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // 必须 canonicalize：默认路径里带 `..`，而策略明确拒绝 `..`，
        // 不规范化会让"根内路径"被判成越界（这正是策略要的行为）。
        dir.canonicalize().unwrap()
    }

    #[test]
    fn empty_roots_deny_everything() {
        let pol = FsPolicy::default();
        let err = pol.resolve_read("C:\\Windows\\win.ini").unwrap_err();
        assert!(err.contains("未配置"), "实际：{err}");
    }

    #[test]
    fn relative_path_is_rejected_without_touching_disk() {
        let pol = FsPolicy::rooted(vec![PathBuf::from("C:\\")], false);
        let err = pol.resolve_read("a.txt").unwrap_err();
        assert!(err.contains("绝对路径"), "实际：{err}");
    }

    #[test]
    fn parent_dir_component_is_rejected_even_inside_root() {
        let root = tmp("fs-parent");
        std::fs::write(root.join("ok.txt"), b"x").unwrap();
        let pol = FsPolicy::rooted(vec![root.clone()], true);
        let escape = format!("{}\\..\\..\\Windows\\win.ini", root.display());
        let err = pol.resolve_read(&escape).unwrap_err();
        assert!(err.contains(".."), "实际：{err}");
    }

    #[test]
    fn read_and_write_inside_root_work() {
        let root = tmp("fs-rw");
        let pol = FsPolicy::rooted(vec![root.clone()], true);

        let target = root.join("sub").join("a.txt");
        std::fs::create_dir_all(target.parent().unwrap()).unwrap();
        let resolved = pol
            .resolve_write(target.to_str().unwrap())
            .expect("根内写应放行");
        std::fs::write(&resolved, b"hi").unwrap();

        let back = pol.resolve_read(target.to_str().unwrap()).unwrap();
        assert_eq!(std::fs::read(back).unwrap(), b"hi");
    }

    #[test]
    fn write_into_missing_parent_chain_is_allowed_inside_root() {
        // 首次写 `<root>/memory/daily/2026-12-02.md`：整条父目录链都不存在。
        // 之前 `resolve_write` 直接 canonicalize 父目录会失败，组件因此
        // 永远写不出第一天的日志（错误文案还只是"写入失败"）。
        let root = tmp("fs-newchain");
        let pol = FsPolicy::rooted(vec![root.clone()], true);
        let target = root.join("memory").join("daily").join("a.md");
        let resolved = pol
            .resolve_write(target.to_str().unwrap())
            .expect("根内新建目录链应放行");
        assert!(resolved.starts_with(&root), "落点必须在根内：{resolved:?}");
        assert!(resolved.ends_with("memory/daily/a.md") || resolved.ends_with("memory\\daily\\a.md"));
    }

    #[test]
    fn missing_parent_chain_cannot_escape_root() {
        // 父链不存在也不能靠它绕过前缀校验：真实落点仍在根外就拒绝。
        let root = tmp("fs-newchain-out");
        let other = tmp("fs-newchain-other");
        let pol = FsPolicy::rooted(vec![root], true);
        let outside = other.join("deep").join("x.md");
        // `..` 会先被 prepare 拒绝；这里构造一条绝对路径的旁路，确认仍然越界
        let err = pol.resolve_write(outside.to_str().unwrap()).unwrap_err();
        assert!(err.contains("越出授权根"), "实际：{err}");
    }

    #[test]
    fn read_only_policy_rejects_write_but_allows_read() {
        let root = tmp("fs-ro");
        let f = root.join("a.txt");
        std::fs::write(&f, b"x").unwrap();
        let pol = FsPolicy::rooted(vec![root.clone()], false);

        assert!(pol.resolve_read(f.to_str().unwrap()).is_ok());
        let err = pol.resolve_write(f.to_str().unwrap()).unwrap_err();
        assert!(err.contains("未授权"), "实际：{err}");
    }

    #[test]
    fn outside_root_is_rejected() {
        let root = tmp("fs-outside");
        let other = tmp("fs-outside-other");
        std::fs::write(other.join("secret.txt"), b"x").unwrap();

        let pol = FsPolicy::rooted(vec![root], true);
        let outside = other.join("secret.txt");
        let err = pol.resolve_read(outside.to_str().unwrap()).unwrap_err();
        assert!(err.contains("越出授权根"), "实际：{err}");
    }

    #[test]
    fn depth_guard_allows_one_level_only() {
        let d = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let g = DepthGuard::enter(d.clone()).expect("第一层应放行");
        let err = DepthGuard::enter(d.clone()).expect_err("第二层必须拒绝");
        assert!(err.contains("嵌套"), "实际：{err}");
        drop(g);
        // 释放后可以再次进入：守卫必须可靠复位，否则一次失败就永久锁死。
        drop(DepthGuard::enter(d).expect("释放后应能重新进入"));
    }

    #[test]
    fn no_services_denies_all_three_gates() {
        let s = NoServices;
        assert!(s
            .http(
                "a.b",
                HttpRequest {
                    method: "GET".into(),
                    url: "https://x".into(),
                    headers: vec![],
                    body: None,
                    timeout_ms: 1,
                }
            )
            .is_err());
        assert!(s
            .exec(
                "a.b",
                ExecRequest {
                    program: "cmd".into(),
                    args: vec![],
                    cwd: None,
                    timeout_ms: 1,
                }
            )
            .is_err());
        assert!(s
            .invoke(InvokeCtx {
                component: "a.b".into(),
                tool: "read".into(),
                args: "{}".into(),
                ..Default::default()
            })
            .is_err());
        assert!(s.tools("a.b").is_empty());
    }

    /// 拒绝要能被区分出来：把"不许"报成"失败"会让组件（和模型）反复重试。
    #[test]
    fn default_impls_report_denied_not_failed() {
        let s = NoServices;
        let e = s
            .http(
                "a.b",
                HttpRequest {
                    method: "GET".into(),
                    url: "https://x".into(),
                    headers: vec![],
                    body: None,
                    timeout_ms: 1,
                },
            )
            .unwrap_err();
        assert!(matches!(e, ServiceError::Denied(_)), "实际：{e:?}");
    }

    // -- Composite --------------------------------------------------------

    use crate::ComponentReply;

    /// 只有 http 的层：其余走默认拒绝。
    struct OnlyHttp;
    impl ComponentServices for OnlyHttp {
        fn http(&self, _c: &str, _r: HttpRequest) -> Result<HttpResponse, ServiceError> {
            Ok(HttpResponse {
                status: 200,
                headers: vec![],
                body: "from-http".into(),
                truncated: false,
            })
        }
    }

    /// 只有 tools 的层。
    struct OnlyTools;
    impl ComponentServices for OnlyTools {
        fn invoke(&self, _cx: InvokeCtx) -> Result<ComponentReply, ServiceError> {
            Ok(ComponentReply {
                ok: true,
                summary: "from-tools".into(),
                detail: None,
                duration_ms: 0,
            })
        }
        fn tools(&self, _c: &str) -> Vec<ToolSpec> {
            vec![ToolSpec {
                name: "echo.echo".into(),
                brief: "回声".into(),
                description: "回声".into(),
                input_schema: "{}".into(),
                capabilities: vec![],
                risk: "low".into(),
            }]
        }
    }

    #[test]
    fn composite_routes_each_gate_to_the_layer_that_owns_it() {
        let c = Composite::new(vec![Arc::new(OnlyTools), Arc::new(OnlyHttp)]);
        assert_eq!(
            c.http(
                "a",
                HttpRequest {
                    method: "GET".into(),
                    url: "https://x".into(),
                    headers: vec![],
                    body: None,
                    timeout_ms: 1
                }
            )
            .unwrap()
            .body,
            "from-http"
        );
        assert_eq!(
            c.invoke(InvokeCtx {
                component: "a".into(),
                tool: "echo.echo".into(),
                args: "{}".into(),
                ..Default::default()
            })
            .unwrap()
            .summary,
            "from-tools"
        );
        assert_eq!(c.tools("a").len(), 1);
        // 没人管的闸门仍然拒绝，且是"拒绝"语义。
        assert!(matches!(
            c.exec(
                "a",
                ExecRequest {
                    program: "x".into(),
                    args: vec![],
                    cwd: None,
                    timeout_ms: 1
                }
            ),
            Err(ServiceError::Denied(_))
        ));
    }

    #[test]
    fn composite_tools_union_has_no_duplicates() {
        let c = Composite::new(vec![Arc::new(OnlyTools), Arc::new(OnlyTools)]);
        assert_eq!(c.tools("a").len(), 1, "同名工具不应出现两次");
    }
}
