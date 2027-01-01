//! Priority-aware, dual-level Feishu/Lark outbound rate limiter.
//!
//! Feishu enforces both app-level QPS limits and stricter per-card/per-chat
//! update frequency limits. This module protects both levels with two token
//! buckets and a shared 429 cooldown tracker:
//!
//! * [`RateLimitPriority::High`] (Outbox final replies, permission/question
//!   interactions, direct commands) may wait briefly for token refill and
//!   borrows from reserved global headroom so streaming traffic cannot starve
//!   terminal delivery.
//! * [`RateLimitPriority::Low`] (intermediate CardKit streaming updates) fails
//!   fast when throttled or cooling down so stale frames are dropped rather
//!   than queued.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

const MAX_TRACKED_TARGETS: usize = 1024;
/// Global tokens reserved exclusively for `High` priority traffic.
const HIGH_PRIORITY_HEADROOM: f64 = 2.0;

/// Relative priority of an outbound Feishu API call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RateLimitPriority {
    /// Final outbox delivery, interactive permission cards, direct replies.
    High,
    /// Best-effort intermediate live streaming card updates (latest-wins).
    Low,
}

/// Tunables for [`LarkRateLimiter`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RateLimitConfig {
    /// Sustained app-wide outbound requests per second.
    pub global_qps: f64,
    /// Maximum burst tokens in the app-wide bucket.
    pub global_burst: f64,
    /// Sustained updates per second to a single card/message/chat target.
    pub per_target_qps: f64,
    /// Maximum burst tokens per target.
    pub per_target_burst: f64,
    /// Base cooldown applied after a server `429 / 99991400 / 11232` response.
    pub base_cooldown: Duration,
    /// Maximum exponential cooldown cap for repeated rate-limit responses.
    pub max_cooldown: Duration,
    /// Maximum inline wait for `High` priority requests before surfacing
    /// `RateLimited` to the outbox scheduler.
    pub high_priority_max_wait: Duration,
}

impl Default for RateLimitConfig {
    fn default() -> Self {
        Self {
            global_qps: 20.0,
            global_burst: 25.0,
            per_target_qps: 3.0,
            per_target_burst: 4.0,
            base_cooldown: Duration::from_secs(1),
            max_cooldown: Duration::from_secs(16),
            high_priority_max_wait: Duration::from_millis(1_500),
        }
    }
}

#[derive(Debug, Clone)]
struct TokenBucket {
    tokens: f64,
    capacity: f64,
    refill_per_sec: f64,
    last_refill: Instant,
}

impl TokenBucket {
    fn new(capacity: f64, refill_per_sec: f64, now: Instant) -> Self {
        Self {
            tokens: capacity,
            capacity,
            refill_per_sec,
            last_refill: now,
        }
    }

    fn refill(&mut self, now: Instant) {
        let elapsed = now
            .saturating_duration_since(self.last_refill)
            .as_secs_f64();
        if elapsed > 0.0 {
            self.tokens = (self.tokens + elapsed * self.refill_per_sec).min(self.capacity);
            self.last_refill = now;
        }
    }

    fn wait_for(&mut self, required_floor: f64, now: Instant) -> Option<Duration> {
        self.refill(now);
        if self.tokens >= required_floor {
            None
        } else if self.refill_per_sec <= 0.0 {
            Some(Duration::from_secs(1))
        } else {
            let deficit = required_floor - self.tokens;
            Some(Duration::from_secs_f64(
                (deficit / self.refill_per_sec).max(0.001),
            ))
        }
    }

    fn consume(&mut self) {
        self.tokens = (self.tokens - 1.0).max(0.0);
    }
}

#[derive(Debug, Clone)]
struct TargetState {
    bucket: TokenBucket,
    cooldown_until: Option<Instant>,
    consecutive_429: u32,
    last_seen: Instant,
}

impl TargetState {
    fn new(config: &RateLimitConfig, now: Instant) -> Self {
        Self {
            bucket: TokenBucket::new(config.per_target_burst, config.per_target_qps, now),
            cooldown_until: None,
            consecutive_429: 0,
            last_seen: now,
        }
    }
}

struct LimiterInner {
    global: TokenBucket,
    global_cooldown_until: Option<Instant>,
    targets: HashMap<String, TargetState>,
}

/// Shared outbound rate limiter attached to a [`crate::Channel`].
pub struct LarkRateLimiter {
    config: RateLimitConfig,
    inner: Mutex<LimiterInner>,
}

impl std::fmt::Debug for LarkRateLimiter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LarkRateLimiter")
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

impl Default for LarkRateLimiter {
    fn default() -> Self {
        Self::new(RateLimitConfig::default())
    }
}

impl LarkRateLimiter {
    pub fn new(config: RateLimitConfig) -> Self {
        let now = Instant::now();
        Self {
            config,
            inner: Mutex::new(LimiterInner {
                global: TokenBucket::new(config.global_burst, config.global_qps, now),
                global_cooldown_until: None,
                targets: HashMap::new(),
            }),
        }
    }

    /// Non-blocking attempt to acquire capacity for `target`.
    ///
    /// Returns `Ok(())` when a token was consumed from both the global and
    /// per-target buckets, or `Err(wait)` indicating how long the caller
    /// should wait/cool down.
    pub fn try_acquire(&self, priority: RateLimitPriority, target: &str) -> Result<(), Duration> {
        self.try_acquire_at(priority, target, Instant::now())
    }

    pub(crate) fn try_acquire_at(
        &self,
        priority: RateLimitPriority,
        target: &str,
        now: Instant,
    ) -> Result<(), Duration> {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());

        if let Some(until) = inner.global_cooldown_until {
            if until > now {
                return Err(until.saturating_duration_since(now));
            }
            inner.global_cooldown_until = None;
        }

        if inner.targets.len() >= MAX_TRACKED_TARGETS && !inner.targets.contains_key(target) {
            evict_oldest_idle(&mut inner.targets, now);
        }

        let target_state = inner
            .targets
            .entry(target.to_string())
            .or_insert_with(|| TargetState::new(&self.config, now));
        target_state.last_seen = now;

        if let Some(until) = target_state.cooldown_until {
            if until > now {
                return Err(until.saturating_duration_since(now));
            }
            target_state.cooldown_until = None;
        }

        let global_floor = match priority {
            RateLimitPriority::High => 1.0,
            RateLimitPriority::Low => (1.0 + HIGH_PRIORITY_HEADROOM).min(self.config.global_burst),
        };
        let target_wait = target_state.bucket.wait_for(1.0, now);
        let global_wait = inner.global.wait_for(global_floor, now);

        match (global_wait, target_wait) {
            (None, None) => {
                inner.global.consume();
                if let Some(state) = inner.targets.get_mut(target) {
                    state.bucket.consume();
                }
                Ok(())
            }
            (a, b) => Err(a
                .into_iter()
                .chain(b)
                .max()
                .unwrap_or(Duration::from_millis(50))),
        }
    }

    /// Acquire capacity for a high-priority call (Outbox / interactive card).
    ///
    /// Waits inline up to `high_priority_max_wait` when the bucket only needs
    /// a brief refill; returns `Err(wait)` immediately if the required delay
    /// exceeds the inline wait budget (for example during a long server 429
    /// cooldown) so the outbox dispatcher can reschedule cleanly.
    pub async fn acquire_high(&self, target: &str) -> Result<(), Duration> {
        match self.try_acquire(RateLimitPriority::High, target) {
            Ok(()) => Ok(()),
            Err(wait) if wait <= self.config.high_priority_max_wait => {
                tokio::time::sleep(wait).await;
                self.try_acquire(RateLimitPriority::High, target)
            }
            Err(wait) => Err(wait),
        }
    }

    /// Record a server-side rate-limit error (`429`, `99991400`, `11232`) and
    /// return the resulting cooldown duration.
    pub fn record_rate_limited(&self, target: &str, retry_after: Option<Duration>) -> Duration {
        self.record_rate_limited_at(target, retry_after, Instant::now())
    }

    pub(crate) fn record_rate_limited_at(
        &self,
        target: &str,
        retry_after: Option<Duration>,
        now: Instant,
    ) -> Duration {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let state = inner
            .targets
            .entry(target.to_string())
            .or_insert_with(|| TargetState::new(&self.config, now));
        state.last_seen = now;
        state.consecutive_429 = state.consecutive_429.saturating_add(1);
        let exp = state.consecutive_429.saturating_sub(1).min(8);
        let computed = self
            .config
            .base_cooldown
            .saturating_mul(1u32 << exp)
            .min(self.config.max_cooldown);
        let effective = retry_after.map_or(computed, |hint| hint.max(computed));
        state.cooldown_until = Some(now + effective);
        // Apply a brief global pause so sibling streams slow down immediately.
        let global_pause = effective.min(self.config.base_cooldown);
        let global_until = now + global_pause;
        if inner
            .global_cooldown_until
            .is_none_or(|existing| global_until > existing)
        {
            inner.global_cooldown_until = Some(global_until);
        }
        effective
    }

    /// Reset exponential cooldown backoff after a successful call to `target`.
    pub fn record_success(&self, target: &str) {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if let Some(state) = inner.targets.get_mut(target) {
            state.consecutive_429 = 0;
            state.cooldown_until = None;
        }
    }
}

fn evict_oldest_idle(targets: &mut HashMap<String, TargetState>, now: Instant) {
    let victim = targets
        .iter()
        .filter(|(_, state)| state.cooldown_until.is_none_or(|until| until <= now))
        .min_by_key(|(_, state)| state.last_seen)
        .map(|(key, _)| key.clone())
        .or_else(|| {
            targets
                .iter()
                .min_by_key(|(_, state)| state.last_seen)
                .map(|(key, _)| key.clone())
        });
    if let Some(key) = victim {
        targets.remove(&key);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn high_priority_uses_reserved_headroom_while_low_sheds() {
        let config = RateLimitConfig {
            global_qps: 1.0,
            global_burst: 3.0,
            per_target_qps: 10.0,
            per_target_burst: 10.0,
            ..RateLimitConfig::default()
        };
        let limiter = LarkRateLimiter::new(config);
        let now = Instant::now();
        // Low requires 1 + HIGH_PRIORITY_HEADROOM (3.0) tokens: first passes,
        // leaving 2.0 tokens reserved for High.
        assert!(
            limiter
                .try_acquire_at(RateLimitPriority::Low, "c1", now)
                .is_ok()
        );
        assert!(
            limiter
                .try_acquire_at(RateLimitPriority::Low, "c1", now)
                .is_err(),
            "low priority must shed once only high-priority headroom remains"
        );
        // High priority still succeeds using the reserved headroom.
        assert!(
            limiter
                .try_acquire_at(RateLimitPriority::High, "c1", now)
                .is_ok()
        );
        assert!(
            limiter
                .try_acquire_at(RateLimitPriority::High, "c1", now)
                .is_ok()
        );
    }

    #[test]
    fn exponential_429_cooldown_backs_off_and_resets_on_success() {
        let config = RateLimitConfig {
            base_cooldown: Duration::from_secs(1),
            max_cooldown: Duration::from_secs(4),
            ..RateLimitConfig::default()
        };
        let limiter = LarkRateLimiter::new(config);
        let t0 = Instant::now();

        assert_eq!(
            limiter.record_rate_limited_at("card-1", None, t0),
            Duration::from_secs(1)
        );
        assert!(
            limiter
                .try_acquire_at(RateLimitPriority::Low, "card-1", t0)
                .is_err()
        );

        let t1 = t0 + Duration::from_secs(2);
        assert_eq!(
            limiter.record_rate_limited_at("card-1", None, t1),
            Duration::from_secs(2)
        );
        let t2 = t1 + Duration::from_secs(3);
        assert_eq!(
            limiter.record_rate_limited_at("card-1", None, t2),
            Duration::from_secs(4)
        );
        // Capped at max_cooldown.
        let t3 = t2 + Duration::from_secs(5);
        assert_eq!(
            limiter.record_rate_limited_at("card-1", None, t3),
            Duration::from_secs(4)
        );

        // Success resets consecutive counter back to base_cooldown.
        limiter.record_success("card-1");
        assert_eq!(
            limiter.record_rate_limited_at("card-1", None, t3),
            Duration::from_secs(1)
        );
    }
}
