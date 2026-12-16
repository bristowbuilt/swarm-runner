//! Limiter configuration and its validation.

/// Raw, unchecked limiter settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LimiterConfig {
    /// Most tokens the bucket can hold.
    pub capacity: u64,
    /// Tokens added per 1000 ms of elapsed clock time.
    pub refill_per_sec: u64,
    /// Most tokens a single `try_acquire` may take.
    pub max_burst: u64,
}

/// Why a `LimiterConfig` was rejected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigError {
    ZeroCapacity,
    ZeroRefill,
    ZeroBurst,
}

/// A config that passed `LimiterConfig::validate`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ValidConfig {
    capacity: u64,
    refill_per_sec: u64,
    max_burst: u64,
}

impl ValidConfig {
    pub fn capacity(&self) -> u64 {
        self.capacity
    }

    pub fn refill_per_sec(&self) -> u64 {
        self.refill_per_sec
    }

    pub fn max_burst(&self) -> u64 {
        self.max_burst
    }
}

impl LimiterConfig {
    /// Rejects zero capacity, refill or burst; clamps `max_burst` to `capacity`.
    pub fn validate(self) -> Result<ValidConfig, ConfigError> {
        if self.capacity == 0 {
            return Err(ConfigError::ZeroCapacity);
        }
        if self.refill_per_sec == 0 {
            return Err(ConfigError::ZeroRefill);
        }
        if self.max_burst == 0 {
            return Err(ConfigError::ZeroBurst);
        }
        Ok(ValidConfig {
            capacity: self.capacity,
            refill_per_sec: self.refill_per_sec,
            max_burst: self.max_burst.min(self.capacity),
        })
    }
}
