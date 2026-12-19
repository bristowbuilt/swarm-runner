//! Hidden acceptance tests for f1. Copied only into the grader's isolated copy.

use token_bucket::{AcquireError, ConfigError, LimiterConfig, TokenBucket, ValidConfig};

fn cfg(capacity: u64, refill_per_sec: u64, max_burst: u64) -> ValidConfig {
    LimiterConfig { capacity, refill_per_sec, max_burst }
        .validate()
        .expect("valid config")
}

#[test]
fn config_rejects_zero_values() {
    let bad = |c, r, b| LimiterConfig { capacity: c, refill_per_sec: r, max_burst: b }.validate();
    assert_eq!(bad(0, 1, 1), Err(ConfigError::ZeroCapacity));
    assert_eq!(bad(5, 0, 1), Err(ConfigError::ZeroRefill));
    assert_eq!(bad(5, 1, 0), Err(ConfigError::ZeroBurst));
}

#[test]
fn config_clamps_burst_to_capacity() {
    let c = cfg(10, 1, 50);
    assert_eq!((c.capacity(), c.refill_per_sec(), c.max_burst()), (10, 1, 10));
    assert_eq!(cfg(10, 1, 4).max_burst(), 4);
}

#[test]
fn bucket_starts_full_and_refuses_without_consuming() {
    let mut b = TokenBucket::new(cfg(5, 1, 5), 0);
    assert_eq!(b.available(0), 5);
    assert_eq!(b.try_acquire(3, 0), Ok(()));
    assert_eq!(b.try_acquire(3, 0), Err(AcquireError::Insufficient { available: 2 }));
    assert_eq!(b.available(0), 2);
    assert_eq!(b.try_acquire(2, 0), Ok(()));
    assert_eq!(b.try_acquire(0, 0), Ok(()));
}

#[test]
fn burst_limit_is_enforced() {
    let mut b = TokenBucket::new(cfg(10, 1, 4), 0);
    assert_eq!(b.try_acquire(5, 0), Err(AcquireError::ExceedsBurst { max_burst: 4 }));
    assert_eq!(b.available(0), 10);
    let mut clamped = TokenBucket::new(cfg(3, 1, 99), 0);
    assert_eq!(clamped.try_acquire(4, 0), Err(AcquireError::ExceedsBurst { max_burst: 3 }));
}

#[test]
fn refill_rate_cap_and_partial_progress() {
    let mut b = TokenBucket::new(cfg(10, 10, 10), 0);
    assert_eq!(b.try_acquire(10, 0), Ok(()));
    assert_eq!(b.available(50), 0);
    assert_eq!(b.available(100), 1, "two 50 ms steps at 10/s make one token");
    assert_eq!(b.available(550), 5);
    assert_eq!(b.available(60_000), 10, "never above capacity");
}

#[test]
fn refill_never_overflows() {
    // 4 ms * 2^62 tokens/s overflows u64; it must saturate at capacity, not wrap.
    let mut b = TokenBucket::new(cfg(5, 1 << 62, 5), 0);
    assert_eq!(b.try_acquire(5, 0), Ok(()));
    assert_eq!(b.available(4), 5);
    let mut huge = TokenBucket::new(cfg(7, u64::MAX, 7), 0);
    assert_eq!(huge.try_acquire(7, 0), Ok(()));
    assert_eq!(huge.available(u64::MAX), 7);
}

#[test]
fn clock_going_backwards_grants_nothing() {
    let mut b = TokenBucket::new(cfg(10, 1, 10), 1_000);
    assert_eq!(b.try_acquire(10, 1_000), Ok(()));
    assert_eq!(b.available(500), 0);
    assert_eq!(b.available(1_000), 0, "returning to the old time grants nothing extra");
    assert_eq!(b.available(2_000), 1);
}
