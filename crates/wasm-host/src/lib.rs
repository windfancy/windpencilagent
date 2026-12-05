//! WASM 组件宿主（`wasm-host`）。
//!
//! 职责边界（依赖方向铁律）：**只认 WIT 契约，不认识任何业务词汇**。
//! 它不懂"文件""端口""计划"这些概念，只懂"组件声明了什么工具、要什么能力、
//! 该在什么限额下被调用"。
//!
//! 本 crate 分三层：
//! - 静态层（`manifest` / `policy` / `breaker`）：纯逻辑，读清单、算权限、判熔断，
//!   零 wasmtime 依赖，可被单测完整覆盖；
//! - 语义层（`hook`）：事件与裁决合并规则，纯函数，同样零 wasmtime 依赖；
//! - 运行层（`host`）：wasmtime 实例化、linker 裁剪、fuel/epoch/内存限额。
//!
//! 安全前提（见设计文档 §10.2，S1/S3 已随"不引 WASI"彻底消除）：
//! - **完全不引入 `wasmtime-wasi`**：组件是 `no_std`、零 import 的，
//!   宿主 linker 为空。没有 `wasi:sockets` 可链，组件就不可能绕过 `http` 白名单；
//! - 没有 `wasi:filesystem`，也就没有 preopen 越权；文件能力将来走自定义
//!   `filesystem` import，由宿主逐次做路径规范化与前缀校验；
//! - 没有 `wasi:cli` 的 env/stdio，组件读不到宿主环境变量（API key 无从泄漏）；
//! - linker 只注册该 world 声明过的 import，未声明即未定义 → 实例化阶段失败
//!   （fail-closed，而不是运行时查权限表）。

#![forbid(unsafe_code)]

pub mod abi;
pub mod breaker;
pub mod hook;
pub mod host;
pub mod manifest;
pub mod policy;
pub mod services;
pub mod wasi_shim;
pub mod wt;

pub use breaker::{Breaker, BreakerConfig, BreakerState};
pub use hook::{Decision, EventKind, PluginEvent, Verdict};
pub use host::{
    AuditEvent, AuditKind, AuditSink, CallScope, ComponentHost, ComponentPromptSection,
    ComponentReply, ComponentRequest, ComponentView, DetailBody, FileRef, Health, HostConfig,
    NullAudit, ToolSpec, ViewBlock, ViewColumn, ViewField, ViewRow, ViewStat,
};
pub use services::{
    ComponentServices, Composite, ExecRequest, ExecResult, FsPolicy, HttpRequest, HttpResponse,
    InvokeCtx, NoServices, ServiceError,
};
pub use manifest::{
    attach_manifest, read_manifest, scan_dir, sha256_hex, validate, ManifestError,
    PluginManifest, ScanItem, World, ABI_VERSION,
};
pub use policy::{Capability, CapabilitySet};

/// 契约版本：宿主接受 `wpa@1.x`，与 `manifest::SUPPORTED_ABI_PREFIX` 同源。
pub const ABI_PREFIX: &str = manifest::SUPPORTED_ABI_PREFIX;

/// 默认限额。可在 `HostConfig` 里按组件覆盖。
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    /// fuel 总量：约等于指令条数上限，防死循环。
    pub fuel: u64,
    /// 线性内存上限（字节）。默认 128MiB。
    pub max_memory_bytes: usize,
    /// 单次工具调用墙钟上限（毫秒），靠 epoch 中断实现，不强杀线程。
    pub call_timeout_ms: u64,
    /// 单次钩子上限（毫秒）。钩子在主循环内同步执行，必须比工具调用更短。
    pub hook_timeout_ms: u64,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            fuel: 100_000_000,
            max_memory_bytes: 128 * 1024 * 1024,
            call_timeout_ms: 30_000,
            hook_timeout_ms: 2_000,
        }
    }
}

/// 宿主错误。刻意不含任何业务语义，便于上层转换成 `tool-error`。
#[derive(Debug, thiserror::Error)]
pub enum HostError {
    #[error("组件未安装或未启用：{0}")]
    NotLoaded(String),
    #[error("清单非法：{0}")]
    Manifest(#[from] ManifestError),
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
    #[error("运行时未启用（feature `runtime`）")]
    RuntimeDisabled,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_limits_are_sane() {
        let l = Limits::default();
        assert!(l.fuel > 0);
        assert_eq!(l.max_memory_bytes, 128 * 1024 * 1024);
        assert!(
            l.hook_timeout_ms < l.call_timeout_ms,
            "钩子在主循环内跑，必须比工具调用更短"
        );
    }

    #[test]
    fn abi_prefix_matches_supported() {
        assert_eq!(ABI_PREFIX, "wpa@1.");
    }
}
