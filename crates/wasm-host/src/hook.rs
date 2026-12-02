//! 事件与裁决的类型定义（**已上移到 `wpa-api::hooks`**）。
//!
//! 为什么搬走：这些类型是内核与组件共用的"动词表"——`wpa-core` 要消费
//! `Decision`，`wasm-host` 要产生 `Decision`，两边都不该为了它去依赖对方的
//! 实现 crate。放在契约层后：
//!
//! - `wpa-core` 只依赖 `wpa-api`，不再背 wasmtime；
//! - `wasm-host` 只依赖 `wpa-api`，不反向依赖内核；
//! - 字段只有一份定义，不会漂移。
//!
//! 本模块保留这层 re-export，是为了让宿主的 40+ 处 `crate::hook::Xxx`
//! 引用一行都不用改。新代码请直接 `use wpa_api::hooks::...`。

pub use wpa_api::hooks::{
    Decision, EventKind, PluginEvent, Verdict, MAX_FOLLOW_UPS, MAX_MODIFIES, MAX_STEERS,
};
