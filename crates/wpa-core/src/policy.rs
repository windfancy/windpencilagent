//! 执行策略：把 [`ToolCtx`] 的纯数据翻译成"能不能碰"的判定。
//!
//! 三条铁律（与 `wasm-host` 的能力闸门同源）：
//! 1. **fail-closed**：没有工作区根目录 ⇒ 拒绝一切文件访问，不回落到进程 cwd；
//! 2. **先规范化再判前缀**：`a/../../etc/passwd` 必须在 `..` 被词法消解后比较，
//!    否则前缀校验形同虚设；
//! 3. **拒绝清单优先于授权清单**，且拒绝条目写错时拒绝一切（由 `ScopeGuard` 保证）。
//!
//! 这里只做判定，不做 IO：判定逻辑要能被单测覆盖，不能依赖真实文件系统。

use std::path::{Component, Path, PathBuf};

use kern_core::ScopeGuard;
use wpa_api::ToolCtx;

pub struct Policy {
    root: Option<PathBuf>,
    read_only: bool,
    /// 仅在声明了 scope/denylist 时存在。没有声明 = 不做目标级限制（只做根目录包含）。
    guard: Option<ScopeGuard>,
}

impl Policy {
    pub fn new(ctx: &ToolCtx) -> Self {
        let guard = if ctx.scope.is_empty() && ctx.denylist.is_empty() {
            None
        } else {
            let (g, _notes) = ScopeGuard::from_lists_lenient(&ctx.scope, &ctx.denylist);
            Some(g)
        };
        Self {
            root: ctx.workspace_root.clone(),
            read_only: ctx.read_only,
            guard,
        }
    }

    pub fn root(&self) -> Option<&Path> {
        self.root.as_deref()
    }

    pub fn read_only(&self) -> bool {
        self.read_only
    }

    /// 解析一个"用户给的路径"为工作区内的绝对路径。
    pub fn resolve(&self, raw: &str) -> Result<PathBuf, String> {
        let root = self
            .root
            .as_ref()
            .ok_or_else(|| "未配置工作区根目录，拒绝文件访问（fail-closed）".to_string())?;
        if raw.trim().is_empty() {
            return Err("路径不能为空".into());
        }
        let p = Path::new(raw);
        let joined = if p.is_absolute() {
            p.to_path_buf()
        } else {
            root.join(p)
        };
        let norm = normalize(&joined);
        if !norm.starts_with(root) {
            return Err(format!(
                "路径越界：{} 不在工作区 {} 内",
                norm.display(),
                root.display()
            ));
        }
        if let Some(g) = &self.guard {
            // 目标级授权：用规范化后的展示串做匹配，避免 `./x` 与 `x` 两种写法判定不一致。
            let target = norm.to_string_lossy().to_string();
            g.check_target(&target)
                .map_err(|e| format!("目标未授权：{e}"))?;
        }
        Ok(norm)
    }

    /// 写操作前调用：只读会话必须拒绝。
    pub fn ensure_writable(&self, what: &str) -> Result<(), String> {
        if self.read_only {
            return Err(format!("只读会话禁止{what}"));
        }
        Ok(())
    }
}

/// 词法规范化：消解 `.` 与 `..`，**不触碰磁盘**。
///
/// 不用 `canonicalize()`：目标文件可能还不存在（`write` 新建），
/// 而且 canonicalize 在这种场景会把路径转成 `\\?\C:\...` 前缀，破坏前缀比较。
fn normalize(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                // 已经到根就忽略多余的 `..`（与 OS 行为一致）。
                if !out.pop() {
                    out.push("..");
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx(root: &str) -> ToolCtx {
        // 用 target/ 下的目录而不是 %TEMP%：CI/沙箱里系统临时目录可能不可写，
        // 而 target 一定可写（它刚刚被用来放编译产物）。
        let base = std::env::var("CARGO_TARGET_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|_| PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target"));
        let dir = base.join("test-tmp").join(root);
        std::fs::create_dir_all(&dir).unwrap();
        let dir = std::fs::canonicalize(&dir).unwrap();
        ToolCtx::new("s").with_root(dir)
    }

    #[test]
    fn no_root_denies_everything() {
        let p = Policy::new(&ToolCtx::new("s"));
        let err = p.resolve("a.txt").unwrap_err();
        assert!(err.contains("未配置工作区根目录"), "实际：{err}");
    }

    #[test]
    fn relative_path_lands_under_root() {
        let c = ctx("wpa-policy-rel");
        let p = Policy::new(&c);
        let got = p.resolve("sub/a.txt").unwrap();
        assert!(got.starts_with(c.workspace_root.as_ref().unwrap()));
        assert!(got.ends_with("sub/a.txt"));
    }

    #[test]
    fn dotdot_escape_is_rejected() {
        let c = ctx("wpa-policy-esc");
        let p = Policy::new(&c);
        let err = p.resolve("../../etc/passwd").unwrap_err();
        assert!(err.contains("越界"), "实际：{err}");
    }

    #[test]
    fn dotdot_inside_root_is_allowed() {
        let c = ctx("wpa-policy-inner");
        let p = Policy::new(&c);
        let got = p.resolve("sub/../a.txt").unwrap();
        assert!(got.starts_with(c.workspace_root.as_ref().unwrap()));
        assert!(got.ends_with("a.txt"));
    }

    #[test]
    fn read_only_blocks_writes() {
        let c = ctx("wpa-policy-ro");
        let mut c2 = c.clone();
        c2.read_only = true;
        let p = Policy::new(&c2);
        assert!(p.ensure_writable("写入").is_err());
    }

    #[test]
    fn empty_scope_does_not_require_target_rules() {
        let c = ctx("wpa-policy-noscope");
        let p = Policy::new(&c);
        assert!(p.resolve("a.txt").is_ok(), "未声明 scope 时只做根目录包含");
    }
}
