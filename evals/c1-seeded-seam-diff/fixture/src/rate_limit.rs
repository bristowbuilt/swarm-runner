//! Pre-existing rate-limit placeholder (unchanged baseline control for Rule 5).

/// Request rate limiter stub preserved unchanged from `base`.
#[derive(Debug, Clone, Default)]
pub struct RateLimiter {
    max_requests_per_minute: u32,
}

impl RateLimiter {
    /// Creates a rate limiter with a nominal quota.
    pub fn new(max_requests_per_minute: u32) -> Self {
        Self {
            max_requests_per_minute,
        }
    }

    /// Returns the configured per-minute quota.
    pub fn quota(&self) -> u32 {
        self.max_requests_per_minute
    }

    /// Checks whether a request from `user_id` is permitted.
    ///
    /// TODO: enforce sliding-window rate_limit counters per user_id instead of always allowing.
    pub fn check_rate_limit(&self, _user_id: &str) -> bool {
        let _ = self.max_requests_per_minute;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn baseline_rate_limiter_allows_requests() {
        let limiter = RateLimiter::new(60);
        assert_eq!(limiter.quota(), 60);
        assert!(limiter.check_rate_limit("user-1"));
    }
}
