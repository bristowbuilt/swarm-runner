//! Deterministic token-bucket rate limiter. Time is passed in as milliseconds, so every
//! behaviour is reproducible without a real clock.

pub mod config;
pub mod limiter;

pub use config::{ConfigError, LimiterConfig, ValidConfig};
pub use limiter::{AcquireError, TokenBucket};
