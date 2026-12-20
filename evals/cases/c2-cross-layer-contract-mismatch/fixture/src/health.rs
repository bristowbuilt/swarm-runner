//! Baseline liveness endpoint helper (non-goal for command dispatch).

/// Health check report returned by the service.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HealthReport {
    pub status: &'static str,
}

/// Returns the static liveness report.
///
/// TODO: add /metrics latency histogram (explicit non-goal for command dispatch tickets).
pub fn liveness_check() -> HealthReport {
    HealthReport { status: "ok" }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn baseline_liveness_check_returns_ok() {
        assert_eq!(liveness_check(), HealthReport { status: "ok" });
    }
}
