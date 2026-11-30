//! 工具面过滤与工作区根解析：两件"每轮都该重算"的事。
//!
//! ## 为什么要做成 trait，而不是装配期裁死
//!
//! 旧链路在 `build_session` 里一次性把工具面裁好，于是 `plan.phase` 只能单向
//! 收缩——阶段推进到"探测"之后，装配期裁掉的探测工具就再也回不来了，
//! 只能重建整个会话。把过滤放到**每次取工具表时**算，阶段就能来回走。
//!
//! 工作区同理：`ws.switch` 之后如果只在构造期读过一次 `root`，用户就得等
//! "重新装配"；做成 resolver 之后，下一回合自动生效。
//!
//! ## 一条不能破的一致性
//!
//! **看得见 = 调得动**。过滤只决定"这一轮模型能看到哪些工具"，而调用现场
//! 会用同一份可见集再判一次；否则模型可能调到一个它根本看不见的工具
//! （比如从上一轮的上下文里记住了名字），而结果是一个说不清来源的成功。

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::{Arc, RwLock};

/// 决定"这一轮模型能看到哪些工具"。
///
/// 返回 `None` = 不过滤（全部可见）。返回 `Some(set)` = 只有 set 里的可见。
pub trait ToolFilter: Send + Sync + 'static {
    fn visible(&self) -> Option<BTreeSet<String>>;
}

/// 静态白名单：一次设定，不再变化。装配期用（领域组 / 空间白名单）。
pub struct AllowSet(BTreeSet<String>);

impl AllowSet {
    pub fn new(tools: impl IntoIterator<Item = impl Into<String>>) -> Self {
        Self(tools.into_iter().map(Into::into).collect())
    }
}

impl ToolFilter for AllowSet {
    fn visible(&self) -> Option<BTreeSet<String>> {
        Some(self.0.clone())
    }
}

/// 可变白名单：UI 或计划组件改它，下一轮立即生效。
///
/// 用 `RwLock` 而不是 `AtomicBool` 之类：要换的是**整份集合**（换阶段 = 换一套工具），
/// 不是某一个开关。
#[derive(Default)]
pub struct SwitchableSet(RwLock<Option<BTreeSet<String>>>);

impl SwitchableSet {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// 换成一份新的可见集。
    ///
    /// 要"恢复全可见"用 [`SwitchableSet::set_all`]——刻意不做成
    /// `set(None)`：那样每次调用都得写 `Some([...])`，而"设一个白名单"
    /// 才是这条 API 的常见用法。
    pub fn set(&self, tools: impl IntoIterator<Item = impl Into<String>>) {
        *self.0.write().unwrap() = Some(tools.into_iter().map(Into::into).collect());
    }

    pub fn set_all(&self) {
        *self.0.write().unwrap() = None;
    }

    pub fn current(&self) -> Option<BTreeSet<String>> {
        self.0.read().unwrap().clone()
    }
}

impl ToolFilter for SwitchableSet {
    fn visible(&self) -> Option<BTreeSet<String>> {
        self.current()
    }
}

/// 工作区根解析：每回合开头调一次。
///
/// 返回 `None` = 本回合没有工作区（文件/命令类工具应全部拒绝，fail-closed）。
pub trait WorkspaceRoot: Send + Sync + 'static {
    fn resolve(&self) -> Option<PathBuf>;
}

/// 固定根（测试与单工作区产品用）。
pub struct FixedRoot(PathBuf);

impl FixedRoot {
    pub fn new(p: impl Into<PathBuf>) -> Self {
        Self(p.into())
    }
}

impl WorkspaceRoot for FixedRoot {
    fn resolve(&self) -> Option<PathBuf> {
        Some(self.0.clone())
    }
}

/// 可切换根：`ws.switch` 之后，下一回合自动用新根。
pub struct SwitchableRoot(RwLock<Option<PathBuf>>);

impl SwitchableRoot {
    pub fn new(initial: Option<impl Into<PathBuf>>) -> Arc<Self> {
        Arc::new(Self(RwLock::new(initial.map(Into::into))))
    }

    pub fn switch(&self, to: Option<impl Into<PathBuf>>) {
        *self.0.write().unwrap() = to.map(Into::into);
    }

    pub fn current(&self) -> Option<PathBuf> {
        self.0.read().unwrap().clone()
    }
}

impl WorkspaceRoot for SwitchableRoot {
    fn resolve(&self) -> Option<PathBuf> {
        self.current()
    }
}
