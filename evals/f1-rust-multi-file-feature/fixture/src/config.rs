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
    /// Checks the settings. See `brief.md` for the rules.
    pub fn validate(self) -> Result<ValidConfig, ConfigError> {
        todo!("validate LimiterConfig")
    }
}
