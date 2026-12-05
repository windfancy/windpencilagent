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
//! - 运行层（`wt` / `host` / `wasi_shim`）：wasmtime 实例化、linker 裁剪、限额。
//!
//! 契约是 `wt@1.0.0`（`wit-wt/`），能力一律经 `host.call` 申请。
//!
//! 安全前提：
//! - **不引入 `wasmtime-wasi`**：只自己实现组件 std 需要的时钟/轮询/随机，
//!   `cli` 与 `io/streams` 是资源桩；
//! - **不链 `wasi:filesystem` / `wasi:sockets`**：文件与网络只能走 `host.call`，
//!   由上层逐次做路径规范化、域名白名单与审批；
//! - `environment` 返回空表：组件读不到宿主环境变量（API key 无从泄漏）；
//! - linker 只注册契约里声明过的 import，未声明即未定义 → 实例化阶段失败。

#![forbid(unsafe_code)]

pub mod abi;
pub mod breaker;
pub mod hook;
pub mod host;
pub mod manifest;
pub mod services;
pub mod wasi_shim;
pub mod wt;

pub use breaker::{Breaker, BreakerConfig, BreakerState};
pub use hook::{Decision, EventKind, PluginEvent, Verdict};
pub use host::{
    tool_owners, AuditEvent, AuditKind, AuditSink, CallScope, ComponentHost,
    ComponentPromptSection, ComponentReply, ComponentRequest, ComponentView, DetailBody, FileRef,
    Health, HostConfig, HostError, Limits, NullAudit, ToolSpec, ViewBlock, ViewColumn, ViewField,
    ViewLane, ViewRow, ViewStat,
};
pub use wt::{HostCall, NoHostCall, WtComponent};
pub use services::{FsPolicy, HttpRequest, HttpResponse, ServiceError};
pub use manifest::{
    attach_manifest, read_manifest, scan_dir, sha256_hex, validate, ManifestError,
    PluginManifest, ScanItem, World, ABI_VERSION,
};

/// 契约版本：宿主接受 `wt@1.x`，与 `manifest::SUPPORTED_ABI_PREFIX` 同源。
pub const ABI_PREFIX: &str = manifest::SUPPORTED_ABI_PREFIX;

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
        assert_eq!(ABI_PREFIX, "wt@1.");
    }
}
