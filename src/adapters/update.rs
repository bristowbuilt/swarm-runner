//! Cached, fail-open GitHub release update checker adapter.
//!
//! Fetches the latest release metadata with a short HTTP timeout (3s) and caches
//! results in memory for 6 hours (overridable via `?refresh=1`). Any network,
//! timeout, rate-limit, or payload error fails open to `UpdateStatus::Offline`
//! and never blocks boot or returns HTTP 500.

use std::time::{Duration, Instant};

use reqwest::header;
use tokio::sync::Mutex;

use crate::core::update::{
    UpdateCheckResult, UpdateStatus, compare_release_version, offline_update_result,
    parse_github_latest_release,
};

/// Default GitHub Releases API endpoint for update checks.
pub const DEFAULT_UPDATE_URL: &str =
    "https://api.github.com/repos/bristowbuilt/swarm-runner/releases/latest";

/// Optional environment variable overriding the release API URL.
pub const UPDATE_URL_ENV: &str = "SWARM_UPDATE_URL";

/// Default in-memory TTL for cached successful update check results (6 hours).
pub const DEFAULT_CACHE_TTL: Duration = Duration::from_secs(6 * 60 * 60);

/// Shorter in-memory TTL for `Offline` results so devices that boot offline recover quickly (5 minutes).
pub const DEFAULT_OFFLINE_CACHE_TTL: Duration = Duration::from_secs(5 * 60);

/// Default bounded HTTP timeout so offline/slow networks never block boot (3 seconds).
pub const DEFAULT_HTTP_TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Debug, Clone)]
struct CachedUpdate {
    checked_at: Instant,
    result: UpdateCheckResult,
}

/// Fail-open, TTL-cached release update checker.
#[derive(Debug)]
pub struct UpdateChecker {
    current_version: String,
    release_api_url: String,
    ttl: Duration,
    offline_ttl: Duration,
    client: Option<reqwest::Client>,
    cache: Mutex<Option<CachedUpdate>>,
}

impl UpdateChecker {
    /// Builds an [`UpdateChecker`] using `SWARM_UPDATE_URL` if set and non-empty,
    /// falling back to [`DEFAULT_UPDATE_URL`], with a 6-hour TTL (5-minute offline TTL)
    /// and 3-second HTTP timeout.
    pub fn from_env(current_version: impl Into<String>) -> Self {
        let release_api_url = std::env::var(UPDATE_URL_ENV)
            .ok()
            .map(|v| v.trim().to_owned())
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| DEFAULT_UPDATE_URL.to_owned());
        Self::with_config(
            current_version,
            release_api_url,
            DEFAULT_CACHE_TTL,
            DEFAULT_HTTP_TIMEOUT,
        )
    }

    /// Builds an [`UpdateChecker`] with explicit endpoint URL, cache TTL, and HTTP timeout
    /// for deterministic testing and custom deployments.
    pub fn with_config(
        current_version: impl Into<String>,
        release_api_url: impl Into<String>,
        ttl: Duration,
        timeout: Duration,
    ) -> Self {
        Self::with_ttls(
            current_version,
            release_api_url,
            ttl,
            ttl.min(DEFAULT_OFFLINE_CACHE_TTL),
            timeout,
        )
    }

    /// Builds an [`UpdateChecker`] with separate TTLs for normal and `Offline` results.
    pub fn with_ttls(
        current_version: impl Into<String>,
        release_api_url: impl Into<String>,
        ttl: Duration,
        offline_ttl: Duration,
        timeout: Duration,
    ) -> Self {
        let current_version = current_version.into();
        let user_agent = format!("swarm-runner/{current_version}");
        let client = reqwest::Client::builder()
            .timeout(timeout)
            .user_agent(user_agent)
            .build()
            .ok();
        Self {
            current_version,
            release_api_url: release_api_url.into(),
            ttl,
            offline_ttl,
            client,
            cache: Mutex::new(None),
        }
    }

    /// Returns the running version string configured on this checker.
    pub fn current_version(&self) -> &str {
        &self.current_version
    }

    /// Checks whether a newer release is available, returning a cached result when
    /// within TTL unless `force_refresh` is `true`.
    ///
    /// Strictly fail-open: network errors, timeouts, non-2xx statuses (including
    /// GitHub rate limits), or malformed/draft payloads always yield
    /// [`offline_update_result`] rather than erroring.
    pub async fn check(&self, force_refresh: bool) -> UpdateCheckResult {
        if !force_refresh {
            let guard = self.cache.lock().await;
            if let Some(cached) = guard.as_ref() {
                let effective_ttl = if cached.result.status == UpdateStatus::Offline {
                    self.offline_ttl
                } else {
                    self.ttl
                };
                if cached.checked_at.elapsed() < effective_ttl {
                    return cached.result.clone();
                }
            }
        }

        let result = self.fetch_uncached().await;

        let mut guard = self.cache.lock().await;
        *guard = Some(CachedUpdate {
            checked_at: Instant::now(),
            result: result.clone(),
        });

        result
    }

    async fn fetch_uncached(&self) -> UpdateCheckResult {
        let Some(client) = self.client.as_ref() else {
            return offline_update_result(&self.current_version);
        };

        let Ok(response) = client
            .get(&self.release_api_url)
            .header(header::ACCEPT, "application/vnd.github+json")
            .send()
            .await
        else {
            return offline_update_result(&self.current_version);
        };

        if !response.status().is_success() {
            return offline_update_result(&self.current_version);
        }

        let Ok(body) = response.text().await else {
            return offline_update_result(&self.current_version);
        };

        let Some((tag_name, html_url)) = parse_github_latest_release(&body) else {
            return offline_update_result(&self.current_version);
        };

        compare_release_version(&self.current_version, &tag_name, Some(html_url))
    }
}
