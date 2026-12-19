//! The token bucket itself.

use crate::config::ValidConfig;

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
}

impl TokenBucket {
    /// A full bucket whose clock starts at `now_ms`.
    pub fn new(cfg: ValidConfig, now_ms: u64) -> Self {
        let _ = now_ms;
        let _ = cfg;
        todo!("TokenBucket::new")
    }

    /// Whole tokens available at `now_ms` (after refilling).
    pub fn available(&mut self, now_ms: u64) -> u64 {
        let _ = (now_ms, &self.cfg);
        todo!("TokenBucket::available")
    }

    /// Takes `n` tokens at `now_ms`, or refuses without taking any.
    pub fn try_acquire(&mut self, n: u64, now_ms: u64) -> Result<(), AcquireError> {
        let _ = (n, now_ms);
        todo!("TokenBucket::try_acquire")
    }
}
