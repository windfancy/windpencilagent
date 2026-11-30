//! 能力策略：组件能碰到什么，由它的 world 静态决定，再叠加用户侧的显式授权。
//!
//! 三条铁律：
//! 1. **fail-closed**：未识别的一律不给（`unknown` 名字只记录、不生效）；
//! 2. **不合并提权**：用户授权只能在 world 允许的上限内加，不能把 base 提升到 full；
//! 3. **linker 只注册授权过的接口**：没注册的 import 在实例化阶段就失败，
//!    不需要运行时逐次查表（查表只作纵深防御）。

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

    /// world 声明的能力上限。用户授权只能在此范围内生效。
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

    /// 按 world 上限解析用户授权：返回（生效集，被忽略的非法名）。
    ///
    /// `granted` 里出现 world 不允许的能力时**忽略并回报**，不做静默提权。
    pub fn resolve(world: World, granted: &[String]) -> (Self, Vec<String>) {
        let ceiling = Self::ceiling(world);
        let mut out = ceiling; // world 声明的能力是默认授予的
        let mut ignored = Vec::new();
        for raw in granted {
            match Capability::parse(raw) {
                Some(c) if ceiling.contains(c) => out.insert(c),
                Some(c) => ignored.push(format!(
                    "{}（world={} 不允许，需升级组件 world）",
                    c.as_str(),
                    world.as_str()
                )),
                None => ignored.push(raw.clone()),
            }
        }
        (out, ignored)
    }
}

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

    #[test]
    fn base_world_has_zero_capabilities() {
        let (set, ignored) = CapabilitySet::resolve(World::Base, &[]);
        assert!(set.is_empty(), "base 必须零权限面");
        assert!(ignored.is_empty());
    }

    #[test]
    fn standard_only_gets_session() {
        let (set, _) = CapabilitySet::resolve(World::Standard, &[]);
        assert!(set.contains(Capability::Session));
        assert!(!set.contains(Capability::Http));
    }

    #[test]
    fn full_gets_everything() {
        let (set, _) = CapabilitySet::resolve(World::Full, &[]);
        assert_eq!(set.iter().count(), Capability::ALL.len());
    }

    #[test]
    fn user_grant_cannot_exceed_world_ceiling() {
        let (set, ignored) =
            CapabilitySet::resolve(World::Standard, &["http".into(), "fs".into()]);
        assert!(!set.contains(Capability::Http), "standard 不得被授权 http");
        assert_eq!(ignored.len(), 2, "越界授权必须回报，不能静默提权");
    }

    #[test]
    fn unknown_capability_is_ignored_not_guessed() {
        let (set, ignored) = CapabilitySet::resolve(World::Full, &["root".into()]);
        assert_eq!(set.iter().count(), Capability::ALL.len());
        assert_eq!(ignored, vec!["root".to_string()]);
    }

    #[test]
    fn parse_accepts_filesystem_alias() {
        assert_eq!(Capability::parse("filesystem"), Some(Capability::Fs));
        assert_eq!(Capability::parse("fs"), Some(Capability::Fs));
    }
}
