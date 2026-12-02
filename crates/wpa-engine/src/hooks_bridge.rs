//! 把组件宿主包成内核的 [`wpa_core::Hooks`]。
//!
//! 这是 `wpa-core` 与 `wasm-host` 之间**唯一**的连接点（R20 之前它散落在
//! `agent.rs` 里，导致内核直接依赖 wasmtime）。整层只有两个方法，都能一眼看完，
//! 出问题时定位成本接近于零。

use std::sync::Arc;

use wasm_host::ComponentHost;
use wpa_api::hooks::{Decision, PluginEvent};

/// 组件宿主作为流程干涉钩子。
///
/// 用 newtype 而不是给 `ComponentHost` 直接 `impl Hooks`（孤儿规则不允许，
/// 两个类型都在别的 crate）。
pub struct ComponentHooks(pub Arc<ComponentHost>);

impl wpa_core::Hooks for ComponentHooks {
    fn checkpoint(&self, ev: &PluginEvent) -> Decision {
        self.0.emit(ev)
    }

    fn drain_notes(&self) -> Vec<String> {
        self.0.drain_notes()
    }
}

/// 便捷构造：装配层只需持有 `Arc<ComponentHost>`。
pub fn hooks_of(host: Arc<ComponentHost>) -> wpa_core::HooksRef {
    Arc::new(ComponentHooks(host))
}
