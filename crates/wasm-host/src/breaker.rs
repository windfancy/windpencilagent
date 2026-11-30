//! 熔断状态机：从 `plugin-host::load` 移植的算法，语义保持不变。
//!
//! 为什么组件也需要熔断：一个 panic 循环的组件会在每轮被调用，宿主不能靠
//! "调用失败就报错"把整轮对话拖成重试地狱。连续失败即摘除，冷却后半开探测。

use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BreakerState {
    /// 正常放行。
    Closed,
    /// 熔断中，拒绝调用并给出剩余冷却时间。
    Open,
    /// 冷却结束，允许一次探测：成功则闭合，失败则加倍冷却。
    HalfOpen,
}

#[derive(Debug, Clone)]
pub struct BreakerConfig {
    /// 连续失败多少次触发熔断。
    pub threshold: u32,
    /// 首次冷却时长。
    pub base_backoff: Duration,
    /// 冷却上限（指数退避的封顶）。
    pub max_backoff: Duration,
}

impl Default for BreakerConfig {
    fn default() -> Self {
        Self {
            threshold: 3,
            base_backoff: Duration::from_secs(60),
            max_backoff: Duration::from_secs(600),
        }
    }
}

#[derive(Debug)]
pub struct Breaker {
    cfg: BreakerConfig,
    failures: u32,
    /// None = 从未熔断（闭合）。
    opened_at: Option<Instant>,
    backoff: Duration,
}

impl Breaker {
    pub fn new(cfg: BreakerConfig) -> Self {
        let backoff = cfg.base_backoff;
        Self {
            cfg,
            failures: 0,
            opened_at: None,
            backoff,
        }
    }

    pub fn with_defaults() -> Self {
        Self::new(BreakerConfig::default())
    }

    pub fn state(&self, now: Instant) -> BreakerState {
        match self.opened_at {
            None => BreakerState::Closed,
            Some(at) => {
                if now.saturating_duration_since(at) >= self.backoff {
                    BreakerState::HalfOpen
                } else {
                    BreakerState::Open
                }
            }
        }
    }

    /// 是否允许这次调用。HalfOpen 允许（探测），Open 拒绝。
    pub fn allows(&self, now: Instant) -> bool {
        !matches!(self.state(now), BreakerState::Open)
    }

    /// 冷却剩余时间（Open 时给 UI/日志用）。
    pub fn retry_after(&self, now: Instant) -> Option<Duration> {
        if self.state(now) != BreakerState::Open {
            return None;
        }
        let at = self.opened_at?;
        Some(self.backoff.saturating_sub(now.saturating_duration_since(at)))
    }

    pub fn record_ok(&mut self) {
        self.failures = 0;
        self.opened_at = None;
        self.backoff = self.cfg.base_backoff;
    }

    pub fn record_failure(&mut self, now: Instant) {
        self.failures = self.failures.saturating_add(1);
        match self.state(now) {
            // 半开探测失败：加倍冷却重新开闸。
            BreakerState::HalfOpen => {
                self.backoff = (self.backoff * 2).min(self.cfg.max_backoff);
                self.opened_at = Some(now);
            }
            BreakerState::Closed => {
                if self.failures >= self.cfg.threshold {
                    self.opened_at = Some(now);
                }
            }
            // 已开闸期间又失败（并发调用），只累加计数，不重置冷却起点，
            // 否则高频失败会让组件永远无法进入半开。
            BreakerState::Open => {}
        }
    }

    pub fn failure_count(&self) -> u32 {
        self.failures
    }

    pub fn backoff(&self) -> Duration {
        self.backoff
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fast() -> BreakerConfig {
        BreakerConfig {
            threshold: 3,
            base_backoff: Duration::ZERO, // 立刻可半开，便于测试状态迁移
            max_backoff: Duration::from_secs(600),
        }
    }

    #[test]
    fn closes_after_threshold_failures() {
        let mut b = Breaker::new(BreakerConfig {
            threshold: 3,
            ..Default::default()
        });
        let now = Instant::now();
        b.record_failure(now);
        b.record_failure(now);
        assert_eq!(b.state(now), BreakerState::Closed, "未到阈值不该熔断");
        b.record_failure(now);
        assert_eq!(b.state(now), BreakerState::Open);
        assert!(!b.allows(now));
    }

    #[test]
    fn half_open_allows_probe_and_success_closes() {
        let mut b = Breaker::new(fast());
        let now = Instant::now();
        for _ in 0..3 {
            b.record_failure(now);
        }
        assert_eq!(b.state(now), BreakerState::HalfOpen, "base_backoff=0 应立即半开");
        assert!(b.allows(now), "半开必须允许探测");
        b.record_ok();
        assert_eq!(b.state(now), BreakerState::Closed);
        assert_eq!(b.failure_count(), 0);
    }

    #[test]
    fn half_open_failure_doubles_backoff_and_caps() {
        let mut b = Breaker::new(BreakerConfig {
            threshold: 3,
            base_backoff: Duration::from_secs(10),
            max_backoff: Duration::from_secs(25),
        });
        let now = Instant::now();
        for _ in 0..3 {
            b.record_failure(now);
        }
        // 手动推进到半开：用 saturating 语义构造一个"很久以后"的时间点
        let later = now + Duration::from_secs(11);
        assert_eq!(b.state(later), BreakerState::HalfOpen);
        b.record_failure(later);
        assert_eq!(b.backoff(), Duration::from_secs(20), "半开失败应翻倍");
        let again = later + Duration::from_secs(21);
        assert_eq!(b.state(again), BreakerState::HalfOpen);
        b.record_failure(again);
        assert_eq!(b.backoff(), Duration::from_secs(25), "封顶 25s");
    }

    #[test]
    fn failures_while_open_do_not_extend_cooldown() {
        let mut b = Breaker::new(BreakerConfig {
            threshold: 1,
            base_backoff: Duration::from_secs(60),
            max_backoff: Duration::from_secs(600),
        });
        let now = Instant::now();
        b.record_failure(now);
        let at = now + Duration::from_secs(10);
        b.record_failure(at);
        // 冷却起点仍是 now，剩余 ~50s，而不是从 at 重新算 60s
        let left = b.retry_after(at).unwrap();
        assert!(left <= Duration::from_secs(50), "剩余冷却不应被续期：{left:?}");
    }

    #[test]
    fn retry_after_only_when_open() {
        let mut b = Breaker::with_defaults();
        assert!(b.retry_after(Instant::now()).is_none(), "闭合时无冷却");
        let now = Instant::now();
        for _ in 0..3 {
            b.record_failure(now);
        }
        assert!(b.retry_after(now).is_some(), "熔断后应给出剩余冷却");
    }
}
