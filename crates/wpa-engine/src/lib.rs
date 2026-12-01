//! windpencilagent 基座引擎：配置、契约宿主、工具装配、会话构建、UI 快照。
//!
//! 本 crate 是 `windpencilagent`（CLI）与 `wpa-desktop`（Slint 桌面）的**共同底座**：
//! 两个前端都只是"驱动引擎"，不含业务判断。
//!
//! 边界：本 crate 不认识任何专业领域词汇。业务能力全部来自
//! `wpa-api` 契约下的群组插件（专业智能树以数据包形式装入 `trees/`）。

pub mod base;
pub mod approval_ui;
pub mod catalog;
pub mod components;
pub mod registry;
pub mod config;
pub mod config_schema;
pub mod context;
pub mod host;
pub mod plugin_rt;
pub mod llm;
pub mod snapshot;
pub mod skill_tool;
pub mod task_tool;
pub mod wasm_services;
pub mod tools;
pub mod domain;
pub mod embedder;
pub mod minimal;
pub mod prompt_files;
pub mod session_persist;

pub use base::{
    apply_net_settings, assemble, build_session, Base, SessionInfo, SessionOpts,
};
pub use config::{AppConfig, ChangeSet, ConfigSection};
pub use config_schema::{cards, field, fields, Card, ConfigPage, Field, FieldKind};
pub use context::{fit_text, Budget, ContextPlan};
pub use host::{BaseRuntime, TreeReport};
pub use minimal::{
    attach, install_components, load_components, minimal_agent, Components, InstallReport,
    LoadedComponent, MinimalOpts,
};
pub use components::{GroupIndex, GroupMember, GroupView, UNASSIGNED_GROUP};
pub use session_persist::{sessions_dir, SessionMeta, SessionPersist};
pub use prompt_files::{agents_md_sections, refresh_prompt_files};
pub use approval_ui::{
    ApprovalBridge, ApprovalChoice, ApprovalMode, PendingApproval,
};

/// 打包链路（CLI / 桌面端共用）：给裸组件烧清单、读清单。
///
/// 之所以在这里 re-export 而不是让前端直接依赖 `wasm-host`：清单格式与校验
/// 规则是引擎的契约，前端只该看到"打包"这个动作，不该自己去拼 custom section。
pub use wasm_host::{
    attach_manifest, read_manifest, GroupSpec as ComponentGroupSpec,
    ManifestError as ComponentManifestError, PluginManifest as ComponentManifest,
};

/// 清单校验（打包链路用）。返回组件所属的沙箱层字符串，非法即拒绝。
pub fn validate_component_manifest(
    m: &wasm_host::PluginManifest,
) -> Result<&'static str, wasm_host::ManifestError> {
    wasm_host::validate(m).map(|w| w.as_str())
}
pub use registry::{EntryRecord, GroupRecord, ToolRegistry};
pub use plugin_rt::{factory as plugin_host_factory, PluginEnv};
pub use snapshot::{CapGroupRow, DomainCardRow, ModelRow, SkillRow, Snapshot, SpaceRow, ToolRow};

/// 授权范围/拒绝清单条目的自检提示（UI 保存前、CLI `check` 共用同一套判据）。
///
/// 返回空 = 全部条目可用。非空时：授权条目写错只丢自己，拒绝条目写错会拒绝一切带目标操作。
pub fn scope_notes(authorized: &[String], denylist: &[String]) -> Vec<String> {
    kern_core::ScopeGuard::from_lists_lenient(authorized, denylist).1
}
