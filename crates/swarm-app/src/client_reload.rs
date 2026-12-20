//! Single-retry `hub.token` reload on HTTP 401 for [`HubHttpClient`].
//!
//! When a request from a `hub_home`-bound client receives `401 Unauthorized`, the client
//! re-probes `GET /health`, verifies [`same_hub_home`], re-reads `<hub_home>/hub.token`, and
//! retries at most once only if the token on disk is non-empty and differs from the failed token.

use std::sync::{PoisonError, RwLock};

use super::{HubHttpClient, PROBE_TIMEOUT, same_hub_home};
use crate::auth::read_hub_token;

/// Reads the current bearer token from the shared lock, recovering from lock poisoning.
pub(super) fn read_token(lock: &RwLock<Option<String>>) -> Option<String> {
    lock.read().unwrap_or_else(PoisonError::into_inner).clone()
}

/// Stores `token` in the shared lock, recovering from lock poisoning.
pub(super) fn write_token(lock: &RwLock<Option<String>>, token: Option<String>) {
    *lock.write().unwrap_or_else(PoisonError::into_inner) = token;
}

impl HubHttpClient {
    /// Attempts to reload `hub.token` from `self.hub_home` after an HTTP 401 response.
    ///
    /// Returns `Some(new_token)` (and updates the shared token lock) only when:
    /// 1. `self.hub_home` is `Some`,
    /// 2. a fresh `GET /health` probe succeeds and reports `same_hub_home`, and
    /// 3. `read_hub_token` returns a non-empty token different from `failed_token`.
    pub(super) async fn try_reload_token(&self, failed_token: Option<&str>) -> Option<String> {
        let home = self.hub_home.as_deref()?;
        let health = self.probe_health(PROBE_TIMEOUT).await.ok()?;
        if !same_hub_home(&health.hub_home, home) {
            return None;
        }
        let fresh = read_hub_token(home).ok().flatten()?;
        if fresh.is_empty() || failed_token == Some(fresh.as_str()) {
            return None;
        }
        write_token(&self.token, Some(fresh.clone()));
        Some(fresh)
    }
}
