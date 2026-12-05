//! 宿主侧能力闸门的**策略对象**：路径规范化、域名/方法白名单、错误分类。
//!
//! 真正的实现（http 客户端、文件读写）在装配层（`wpa-engine::host_call`）：
//! 本 crate 不认识业务词汇，也不该把 reqwest 拖进依赖图。这里只放"无论谁实现
//! 都要守的那几条规矩"，保证越界路径与越权出站在任何实现里都出不去。

use std::path::{Component as PathComponent, Path, PathBuf};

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
pub struct FsPolicy {
    /// 授权根（可以是文件或目录）。不存在或不可规范化的根视为无效，不放行。
    pub roots: Vec<PathBuf>,
    /// 是否允许写。只读时 `write` 直接拒绝，不做"先写后删"的花招。
    pub writable: bool,
}

impl Default for FsPolicy {
    /// 零授权根 = 拒绝全部文件访问（fail-closed）。
    fn default() -> Self {
        Self {
            roots: Vec::new(),
            writable: false,
        }
    }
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
}
