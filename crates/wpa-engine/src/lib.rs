//! windpencilagent 基座引擎：配置、组件装配、会话落盘、UI 快照。
//!
//! 本 crate 是 `windpencilagent`（CLI）与 `wpa-desktop`（Slint 桌面）的**共同底座**：
//! 两个前端都只是"驱动引擎"，不含业务判断。
//!
//! ## 边界（2026-12-02 R19 重划）
//!
//! 旧链路（`agent-core` / `plugin-host` / 树 / dll 插件）已整体移除。现在只有一条路：
//!
//! ```text
//! wpa-desktop / wpa-tui
//!        ↓
//!   wpa-engine（本 crate：配置 + 装配 + 落盘 + 快照）
//!        ↓
//!   wpa-core（Agent 循环 + 4 个内置工具）  +  wasm-host（组件运行时）
//! ```
//!
//! 内核不认识业务词；专业能力全部来自 `components/` 下的 wasm 组件。
//! 本 crate 也不认识行业词汇——它只负责把配置翻译成一次装配。

pub mod actions;
pub mod approval_ui;
pub mod component_tool;
pub mod components_admin;
pub mod config;
pub mod config_schema;
pub mod domain;
pub mod external_tool;
pub mod hooks_bridge;
pub mod host_call;
pub mod host_dns;
pub mod host_job;
pub mod host_net;
pub mod host_state;
pub mod llm;
pub mod minimal;
pub mod pages;
pub mod prompt_files;
pub mod session_persist;
pub mod skills;
pub mod snapshot;
pub mod wasm_services;

pub use actions::{is_destructive, route, ActionCtx, ActionError, Effect, Reload, SessionCmd};

pub use approval_ui::{ApprovalBridge, ApprovalChoice, ApprovalMode, PendingApproval};
pub use component_tool::{install_component_tools, ComponentTool};
pub use external_tool::{install_external_use, ExternalTool, UseInstall};
pub use config::{AppConfig, ChangeSet, ConfigSection};
pub use config_schema::{cards, field, fields, Card, ConfigPage, Field, FieldKind};
pub use hooks_bridge::{hooks_of, ComponentHooks};
pub use minimal::{
    attach, install_components, load_components, minimal_agent, minimal_agent_report, Components,
    InstallReport, LoadedComponent, MinimalOpts,
};
pub use prompt_files::{agents_md_sections, refresh_prompt_files};
pub use session_persist::{sessions_dir, SessionMeta, SessionPersist};
pub use snapshot::{
    list_workspace_files, ComponentRow, DomainCardRow, FileRow, ModelRow, PageSel, SessionRow,
    SkillRow, Snapshot, SpaceRow, ToolRow,
};

/// 打包链路（CLI / 桌面端共用）：给裸组件烧清单、读清单。
///
/// 之所以在这里 re-export 而不是让前端直接依赖 `wasm-host`：清单格式与校验
/// 规则是引擎的契约，前端只该看到"打包"这个动作，不该自己去拼 custom section。
pub use wasm_host::{
    attach_manifest, read_manifest,
    ManifestError as ComponentManifestError, PluginManifest as ComponentManifest, ABI_VERSION,
};

/// 清单校验（打包链路用）。返回组件所属的沙箱层字符串，非法即拒绝。
pub fn validate_component_manifest(
    m: &wasm_host::PluginManifest,
) -> Result<&'static str, wasm_host::ManifestError> {
    wasm_host::validate(m).map(|w| w.as_str())
}
