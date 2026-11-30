//! 能力策略：组件能碰到什么，由它的 world 给出**上限**，用户侧配置在其内**裁剪**。
//!
//! 四条铁律：
//! 1. **fail-closed**：未识别的一律不给（`unknown` 名字只记录、不生效）；
//! 2. **不合并提权**：配置只能在 world 上限内裁剪，不能把 base 提升到 full；
//! 3. **配置即全集**：一旦为某组件写了配置，能力集就等于"配置 ∩ 上限"，
//!    没列出的能力就是**关闭**——这样才能做到"装 full 但只开 http"；
//! 4. **session 是结构件**：standard/full 组件必然 import 它，不受配置影响，
//!    否则组件连实例化都过不去（关掉它等于关掉整个组件，不是"关一项能力"）。
//!
//! 注意 3 的边界：**没写配置 ≠ 写空配置**。没写表示"按 world 默认全给"
//! （向后兼容，也是绝大多数组件的形态）；写空表示"除结构件外全关"。

use crate::manifest::World;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Capability {
    /// 读写回合上下文（session 接口）。
    Session,
    Log,
    Kv,
    Http,
    Fs,
    Process,
    /// 回调核心工具（tools.invoke）。
    Tools,
}

impl Capability {
    pub const ALL: [Capability; 7] = [
        Capability::Session,
        Capability::Log,
        Capability::Kv,
        Capability::Http,
        Capability::Fs,
        Capability::Process,
        Capability::Tools,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Session => "session",
            Self::Log => "log",
            Self::Kv => "kv",
            Self::Http => "http",
            Self::Fs => "fs",
            Self::Process => "process",
            Self::Tools => "tools",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim() {
            "session" => Some(Self::Session),
            "log" => Some(Self::Log),
            "kv" => Some(Self::Kv),
            "http" => Some(Self::Http),
            "fs" | "filesystem" => Some(Self::Fs),
            "process" => Some(Self::Process),
            "tools" => Some(Self::Tools),
            _ => None,
        }
    }

    /// 结构件：由 world 决定、不可配置。
    ///
    /// `session` 不是"一项能力"，而是 standard/full 组件的运行前提：
    /// 组件类型里写死了要 import 它，关掉就等于关掉整个组件。
    pub fn is_structural(self) -> bool {
        matches!(self, Self::Session)
    }

    /// 可在配置面板里勾选的能力（即除结构件外的全部），供 UI 生成开关。
    pub const CONFIGURABLE: [Capability; 6] = [
        Capability::Log,
        Capability::Kv,
        Capability::Http,
        Capability::Fs,
        Capability::Process,
        Capability::Tools,
    ];
}

/// 能力集合（位集，7 个能力足够）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CapabilitySet(u32);

impl CapabilitySet {
    pub const fn none() -> Self {
        Self(0)
    }

    fn bit(c: Capability) -> u32 {
        1u32 << (c as u32)
    }

    pub fn is_empty(self) -> bool {
        self.0 == 0
    }

    pub fn insert(&mut self, c: Capability) {
        self.0 |= Self::bit(c);
    }

    pub fn remove(&mut self, c: Capability) {
        self.0 &= !Self::bit(c);
    }

    pub fn contains(self, c: Capability) -> bool {
        self.0 & Self::bit(c) != 0
    }

    pub fn iter(self) -> impl Iterator<Item = Capability> {
        Capability::ALL.into_iter().filter(move |c| self.contains(*c))
    }

    /// world 声明的能力上限。用户配置只能在此范围内裁剪。
    pub fn ceiling(world: World) -> Self {
        let mut s = Self::none();
        match world {
            World::Base => {}
            World::Standard => {
                s.insert(Capability::Session);
            }
            World::Full => {
                for c in Capability::ALL {
                    s.insert(c);
                }
            }
        }
        s
    }

    /// 该 world 下**可配置**的能力（上限去掉结构件）。UI 用它生成开关列表，
    /// 避免把 `session` 也画成一个可勾选项（勾掉它只会让组件无法装载）。
    pub fn optional_ceiling(world: World) -> Self {
        let mut s = Self::ceiling(world);
        for c in Capability::ALL {
            if c.is_structural() {
                s.remove(c);
            }
        }
        s
    }

    /// 解析配置，得到真正生效的能力集与"被忽略的非法项"。
    ///
    /// `granted` 的三种取值语义严格区分：
    /// - `None`：从未配置过 → 按 world 默认（等于上限），向后兼容；
    /// - `Some([])`：显式全关 → 只剩结构件；
    /// - `Some([...])`：**配置即全集** → 生效集 = 列表 ∩ 上限（+ 结构件）。
    ///
    /// 越界项（world 不允许的）与无法识别的名字都进 `ignored`，不做静默提权。
    pub fn resolve(world: World, granted: Option<&[String]>) -> (Self, Vec<String>) {
        let ceiling = Self::ceiling(world);
        let mut ignored = Vec::new();
        let mut out = match granted {
            // 未配置：world 给多少就是多少。
            None => ceiling,
            // 配置过：从空集开始，只有列出的才开。
            Some(list) => {
                let mut s = Self::none();
                for raw in list {
                    match Capability::parse(raw) {
                        Some(c) if ceiling.contains(c) => s.insert(c),
                        // 结构件写进配置里是冗余（本来就会补上），不当作错误。
                        Some(c) if c.is_structural() => {}
                        Some(c) => ignored.push(format!(
                            "{}（world={} 不允许，需升级组件 world）",
                            c.as_str(),
                            world.as_str()
                        )),
                        None => ignored.push(raw.clone()),
                    }
                }
                s
            }
        };

        // 结构件始终补齐：它由 world 决定，不属于"能力开关"。
        if ceiling.contains(Capability::Session) {
            out.insert(Capability::Session);
        }
        (out, ignored)
    }
}

/// 配置来源：`None` = 未配置（走 world 默认），`Some` = 显式配置（覆盖式）。
pub type Grant<'a> = Option<&'a [String]>;

impl std::fmt::Display for CapabilitySet {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.is_empty() {
            return write!(f, "(none)");
        }
        let names: Vec<_> = self.iter().map(|c| c.as_str()).collect();
        write!(f, "{}", names.join(","))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(list: &[&str]) -> Vec<String> {
        list.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn base_world_has_zero_capabilities() {
        for g in [None, Some(s(&[]))] {
            let (set, ignored) = CapabilitySet::resolve(World::Base, g.as_deref());
            assert!(set.is_empty(), "base 必须零权限面");
            assert!(ignored.is_empty());
        }
    }

    #[test]
    fn standard_only_gets_session() {
        let (set, _) = CapabilitySet::resolve(World::Standard, None);
        assert!(set.contains(Capability::Session));
        assert!(!set.contains(Capability::Http));
    }

    #[test]
    fn unconfigured_full_gets_everything() {
        // 没写配置 = 按 world 默认全给，这是绝大多数组件的形态。
        let (set, _) = CapabilitySet::resolve(World::Full, None);
        assert_eq!(set.iter().count(), Capability::ALL.len());
    }

    #[test]
    fn configured_full_is_narrowed_not_augmented() {
        // 关键用例：装 full 但只开 http —— 配置即全集，其余一律关闭。
        let (set, ignored) = CapabilitySet::resolve(World::Full, Some(&s(&["http"])));
        assert!(set.contains(Capability::Http));
        assert!(set.contains(Capability::Session), "结构件必须保留");
        assert!(!set.contains(Capability::Fs), "没列出 fs 就必须关掉");
        assert!(!set.contains(Capability::Kv));
        assert!(!set.contains(Capability::Process));
        assert!(!set.contains(Capability::Tools));
        assert!(!set.contains(Capability::Log));
        assert!(ignored.is_empty());
    }

    #[test]
    fn explicitly_empty_config_closes_everything_but_structural() {
        let (set, _) = CapabilitySet::resolve(World::Full, Some(&s(&[])));
        assert_eq!(set.iter().collect::<Vec<_>>(), vec![Capability::Session]);
    }

    #[test]
    fn empty_config_differs_from_no_config() {
        // 两条路径必须给出不同结果，否则"全关"这个动作无法表达。
        let (none, _) = CapabilitySet::resolve(World::Full, None);
        let (empty, _) = CapabilitySet::resolve(World::Full, Some(&s(&[])));
        assert_ne!(none, empty);
        assert_eq!(none.iter().count(), Capability::ALL.len());
        assert_eq!(empty.iter().count(), 1);
    }

    #[test]
    fn user_config_cannot_exceed_world_ceiling() {
        let (set, ignored) =
            CapabilitySet::resolve(World::Standard, Some(&s(&["http", "fs"])));
        assert!(!set.contains(Capability::Http), "standard 不得被配置出 http");
        assert_eq!(ignored.len(), 2, "越界配置必须回报，不能静默提权");
    }

    #[test]
    fn unknown_capability_is_ignored_not_guessed() {
        let (set, ignored) = CapabilitySet::resolve(World::Full, Some(&s(&["root"])));
        assert!(set.is_empty() || set.iter().all(|c| c.is_structural()));
        assert_eq!(ignored, vec!["root".to_string()]);
    }

    #[test]
    fn structural_capability_in_config_is_redundant_not_error() {
        // 用户把 session 也勾上不算错：它本来就会被补齐。
        let (set, ignored) = CapabilitySet::resolve(World::Standard, Some(&s(&["session"])));
        assert!(set.contains(Capability::Session));
        assert!(ignored.is_empty());
    }

    #[test]
    fn optional_ceiling_excludes_structural() {
        let full = CapabilitySet::optional_ceiling(World::Full);
        assert_eq!(full.iter().count(), Capability::CONFIGURABLE.len());
        assert!(!full.contains(Capability::Session));
        assert!(full.contains(Capability::Http));

        assert!(CapabilitySet::optional_ceiling(World::Base).is_empty());
    }

    #[test]
    fn parse_accepts_filesystem_alias() {
        assert_eq!(Capability::parse("filesystem"), Some(Capability::Fs));
        assert_eq!(Capability::parse("fs"), Some(Capability::Fs));
    }
}
