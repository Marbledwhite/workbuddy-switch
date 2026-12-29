//! 短窗连续吊销**止损熔断门**（借鉴 workbuddy2api-panel v1.16 的 12153 熔断设计）。
//!
//! ## 为什么需要
//!
//! CN 上游的吊销具有「连坐」特征：一个账号在对话后才被作废（裸 401 → 12153），
//! 若池里还有其它健康账号，网关会立刻换下一个号继续发 —— 实测同机同出口下
//! 往往**一个接一个**被吊销（2026-12-27 / 12-28 两次批量事故）。
//!
//! 单号隔离只能保证「不重试同一个坏号」，挡不住「把剩下的好号挨个试死」。
//! 本模块是请求级别的**止损门**：
//!
//! - 短窗（默认 120s）内，**不同账号**（按 uid 去重）出现 ≥2 次吊销型鉴权失败
//!   （裸 401 / 12153 会话失效）；
//! - 立即熔断 **120s**：期间对话请求一次都不发上游，直接 503（带 `Retry-After`）；
//! - 窗口与熔断时长均可配；`open_ms <= 0` 或 `threshold == 0` 即关闭（行为与旧版一致）。
//!
//! ## 纪律
//!
//! - 纯内存状态：重启即清零（不落陈旧熔断）。
//! - 同一账号重复 401 只算 1 个（避免单个坏号误触发）。
//! - 只在「吊销型」失败上记账（由调用方判定），限流/余额不足/5xx 不触发。

use std::collections::VecDeque;
use std::sync::Mutex;

/// 熔断窗口内保留的最近事件（防御性上限，避免极长窗口无限增长）。
const MAX_EVENTS: usize = 64;

#[derive(Debug, Default)]
struct Inner {
    /// `(记账时间毫秒, 账号 uid)`，按时间升序。
    events: VecDeque<(i64, String)>,
    /// 熔断截止时刻（毫秒）；`<= now` 视为未熔断。
    open_until_ms: i64,
    /// 累计触发次数（诊断用）。
    trips: u32,
    /// 最近一次触发时窗口里的不同账号数。
    last_trip_accounts: usize,
}

/// 连续吊销止损熔断门。
pub struct RevocationBreaker {
    window_ms: i64,
    threshold: usize,
    open_ms: i64,
    inner: Mutex<Inner>,
}

/// [`RevocationBreaker::record`] 的返回值。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RecordOutcome {
    /// 本次记账是否**刚刚**触发了熔断。
    pub tripped: bool,
    /// 当前窗口内出现过的不同账号数。
    pub distinct_accounts: usize,
}

impl RevocationBreaker {
    /// `open_ms <= 0` 或 `threshold == 0` ⇒ 关闭（不记账、不熔断）。
    pub fn new(window_ms: i64, threshold: usize, open_ms: i64) -> Self {
        Self {
            window_ms: window_ms.max(1),
            threshold,
            open_ms,
            inner: Mutex::new(Inner::default()),
        }
    }

    /// 是否启用。
    pub fn enabled(&self) -> bool {
        self.open_ms > 0 && self.threshold > 0
    }

    /// 熔断时长（毫秒，原始配置值）。
    pub fn open_ms(&self) -> i64 {
        self.open_ms
    }

    /// 记账一次吊销型鉴权失败；返回是否刚刚触发熔断（已在熔断期内不重复触发）。
    pub fn record(&self, uid: &str, now_ms: i64) -> RecordOutcome {
        if !self.enabled() {
            return RecordOutcome {
                tripped: false,
                distinct_accounts: 0,
            };
        }
        let mut inner = match self.inner.lock() {
            Ok(guard) => guard,
            // 锁中毒：放弃记账比把 panic 传染给请求更安全。
            Err(poisoned) => poisoned.into_inner(),
        };
        // 已在熔断期内：不再累计/续期（熔断从首次触发起算，固定时长后自动恢复）。
        if inner.open_until_ms > now_ms {
            return RecordOutcome {
                tripped: false,
                distinct_accounts: inner.last_trip_accounts,
            };
        }
        let cutoff = now_ms.saturating_sub(self.window_ms);
        while inner
            .events
            .front()
            .is_some_and(|(at, _)| *at < cutoff)
        {
            inner.events.pop_front();
        }
        let uid = uid.trim();
        if !uid.is_empty() {
            inner.events.push_back((now_ms, uid.to_string()));
            while inner.events.len() > MAX_EVENTS {
                inner.events.pop_front();
            }
        }
        // 去重计数（事件上限 64，线性扫描足够）。
        let mut seen: Vec<&str> = Vec::new();
        for (_, event_uid) in inner.events.iter() {
            if !seen.contains(&event_uid.as_str()) {
                seen.push(event_uid.as_str());
            }
        }
        let distinct = seen.len();
        if distinct >= self.threshold {
            inner.open_until_ms = now_ms.saturating_add(self.open_ms);
            inner.trips = inner.trips.saturating_add(1);
            inner.last_trip_accounts = distinct;
            inner.events.clear();
            return RecordOutcome {
                tripped: true,
                distinct_accounts: distinct,
            };
        }
        RecordOutcome {
            tripped: false,
            distinct_accounts: distinct,
        }
    }

    /// 熔断剩余毫秒（`0` = 未熔断）。
    pub fn remaining_ms(&self, now_ms: i64) -> i64 {
        if !self.enabled() {
            return 0;
        }
        let inner = match self.inner.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        inner.open_until_ms.saturating_sub(now_ms).max(0)
    }

    /// 当前状态快照：`(是否熔断, 剩余毫秒, 累计触发次数)`。
    pub fn status(&self, now_ms: i64) -> (bool, i64, u32) {
        if !self.enabled() {
            return (false, 0, 0);
        }
        let inner = match self.inner.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        let remain = inner.open_until_ms.saturating_sub(now_ms).max(0);
        (remain > 0, remain, inner.trips)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn two_distinct_accounts_within_window_trip_the_breaker() {
        let breaker = RevocationBreaker::new(120_000, 2, 120_000);
        let first = breaker.record("uid-a", 1_000);
        assert!(!first.tripped);
        assert_eq!(first.distinct_accounts, 1);
        assert_eq!(breaker.remaining_ms(1_000), 0);

        let second = breaker.record("uid-b", 2_000);
        assert!(second.tripped);
        assert_eq!(second.distinct_accounts, 2);
        assert_eq!(breaker.remaining_ms(2_000), 120_000);
        assert_eq!(breaker.remaining_ms(2_000 + 119_999), 1);
        assert_eq!(breaker.remaining_ms(2_000 + 120_000), 0);
        assert_eq!(breaker.status(2_001), (true, 119_999, 1));
    }

    #[test]
    fn repeated_failures_of_the_same_account_do_not_trip() {
        let breaker = RevocationBreaker::new(120_000, 2, 120_000);
        for offset in [0, 100, 200, 300] {
            let out = breaker.record("uid-a", 1_000 + offset);
            assert!(!out.tripped, "同一账号重复 401 不应触发熔断");
            assert_eq!(out.distinct_accounts, 1);
        }
        assert_eq!(breaker.remaining_ms(1_500), 0);
    }

    #[test]
    fn events_outside_the_window_are_forgotten() {
        let breaker = RevocationBreaker::new(120_000, 2, 120_000);
        assert!(!breaker.record("uid-a", 1_000).tripped);
        // 超过窗口（120s）后 uid-a 的事件过期，只剩 uid-b 一个不同账号 ⇒ 不熔断。
        let out = breaker.record("uid-b", 1_000 + 120_001);
        assert!(!out.tripped);
        assert_eq!(out.distinct_accounts, 1);
    }

    #[test]
    fn already_open_breaker_does_not_extend_or_double_trip() {
        let breaker = RevocationBreaker::new(120_000, 2, 120_000);
        assert!(breaker.record("uid-a", 0).tripped == false);
        assert!(breaker.record("uid-b", 1_000).tripped);
        // 熔断期内再次记账：不触发、不续期。
        let again = breaker.record("uid-c", 60_000);
        assert!(!again.tripped);
        assert_eq!(breaker.remaining_ms(60_000), 61_000);
        // 熔断到期后重新计数：再来两个不同账号可再次触发。
        assert!(!breaker.record("uid-c", 121_001).tripped);
        assert!(breaker.record("uid-d", 121_002).tripped);
        assert_eq!(breaker.status(121_002).2, 2);
    }

    #[test]
    fn disabled_when_open_or_threshold_is_non_positive() {
        for breaker in [
            RevocationBreaker::new(120_000, 2, 0),
            RevocationBreaker::new(120_000, 0, 120_000),
        ] {
            assert!(!breaker.enabled());
            let out = breaker.record("uid-a", 0);
            assert!(!out.tripped);
            assert!(!breaker.record("uid-b", 1).tripped);
            assert_eq!(breaker.remaining_ms(1), 0);
        }
    }
}
