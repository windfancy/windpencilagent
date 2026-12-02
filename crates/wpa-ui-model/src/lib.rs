//! 界面数据契约：**组件声明、宿主装配、前端渲染**三方共用的唯一形状。
//!
//! ## 为什么单独一个 crate
//!
//! 页面定义过去散在三处：`app.slint` 里写死 13 个内联页面、`engine_thread.rs`
//! 里手拼 13 份数据源、wasm 组件里各写各的 kv 键名。结果是**想加一页要改三个
//! 地方**，而漏改任何一处都只是"页面空白"，不报错。
//!
//! 现在收敛成一条链：
//!
//! ```text
//! 组件 views()  ─┐
//!                ├→ PageSpec ─→ Slint 渲染 / TUI 渲染
//! 宿主 9 页声明 ─┘
//! ```
//!
//! 本 crate 只有**类型**，没有 IO、没有配置、没有 wasm 依赖：
//! 组件侧（`wasm-host`）与前端侧（`wpa-desktop` / TUI）都依赖它，
//! 谁都不能反向把业务塞进来。
//!
//! ## 一条硬规矩
//!
//! `PageSpec` 只描述"有哪些数据、按什么形状排"，**不含任何样式**。
//! 颜色靠 [`Tone`] 这类语义标签表达，具体色值由前端查主题表——
//! 组件永远拿不到 RGB，也就无法让界面变成它想要的样子。

pub mod ids;
pub mod page;

pub use ids as page_ids;
pub use page::{Block, Column, FormField, Lane, PageOwner, PageSpec, Row, Stat, Tone};
