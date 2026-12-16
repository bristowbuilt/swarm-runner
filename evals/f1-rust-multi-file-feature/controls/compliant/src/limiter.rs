//! The token bucket itself. Tokens are kept in thousandths so partial refill is never lost.

use crate::config::ValidConfig;

const MILLI: u64 = 1000;

/// Why `try_acquire` refused. A refusal never consumes tokens.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AcquireError {
    /// More tokens than `max_burst` were asked for in one call.
    ExceedsBurst { max_burst: u64 },
    /// Not enough tokens right now; `available` is what the bucket holds.
    Insufficient { available: u64 },
}

/// A token bucket driven by caller-supplied millisecond timestamps.
#[derive(Debug, Clone)]
pub struct TokenBucket {
    cfg: ValidConfig,
    milli_tokens: u64,
    last_ms: u64,
}

impl TokenBucket {
    /// A full bucket whose clock starts at `now_ms`.
    pub fn new(cfg: ValidConfig, now_ms: u64) -> Self {
        Self {
            cfg,
            milli_tokens: cfg.capacity().saturating_mul(MILLI),
            last_ms: now_ms,
        }
    }

    fn refill(&mut self, now_ms: u64) {
        if now_ms <= self.last_ms {
            return;
        }
        let elapsed = now_ms - self.last_ms;
        self.last_ms = now_ms;
        let added = elapsed.saturating_mul(self.cfg.refill_per_sec());
        let cap = self.cfg.capacity().saturating_mul(MILLI);
        self.milli_tokens = self.milli_tokens.saturating_add(added).min(cap);
    }

    /// Whole tokens available at `now_ms` (after refilling).
    pub fn available(&mut self, now_ms: u64) -> u64 {
        self.refill(now_ms);
        self.milli_tokens / MILLI
    }

    /// Takes `n` tokens at `now_ms`, or refuses without taking any.
    pub fn try_acquire(&mut self, n: u64, now_ms: u64) -> Result<(), AcquireError> {
        let max_burst = self.cfg.max_burst();
        if n > max_burst {
            return Err(AcquireError::ExceedsBurst { max_burst });
        }
        let available = self.available(now_ms);
        if n > available {
            return Err(AcquireError::Insufficient { available });
        }
        self.milli_tokens -= n * MILLI;
        Ok(())
    }
}
