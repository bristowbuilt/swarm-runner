//! Host-wide and per-provider limits on concurrently running agent turns.

use std::collections::HashMap;
use std::sync::Arc;

use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use crate::error::DriverError;

/// Default `max_concurrent_agent_turns` (matches `swarm_core::types::BudgetConfig`).
pub const DEFAULT_MAX_CONCURRENT_AGENT_TURNS: usize = 8;

/// Caps concurrent turns globally and, for providers given a limit, per provider.
#[derive(Debug, Clone)]
pub struct TurnLimiter {
    global: Arc<Semaphore>,
    max_turns: usize,
    providers: HashMap<String, Arc<Semaphore>>,
}

/// RAII slot for one running turn; dropping it frees the provider and global slots.
#[derive(Debug)]
pub struct TurnPermit {
    _provider: Option<OwnedSemaphorePermit>,
    _global: OwnedSemaphorePermit,
}

impl Default for TurnLimiter {
    fn default() -> Self {
        Self::new(DEFAULT_MAX_CONCURRENT_AGENT_TURNS)
    }
}

impl TurnLimiter {
    /// A limiter allowing `max_concurrent_agent_turns` turns at once (a zero limit is raised to 1).
    pub fn new(max_concurrent_agent_turns: usize) -> Self {
        let max_turns = max_concurrent_agent_turns.max(1);
        Self {
            global: Arc::new(Semaphore::new(max_turns)),
            max_turns,
            providers: HashMap::new(),
        }
    }

    /// Adds a per-provider cap (a zero limit is raised to 1). Providers without one share only
    /// the global limit.
    #[must_use]
    pub fn with_provider_limit(mut self, provider: &str, limit: usize) -> Self {
        self.providers.insert(
            provider.trim().to_ascii_lowercase(),
            Arc::new(Semaphore::new(limit.max(1))),
        );
        self
    }

    /// The global turn limit.
    pub const fn max_turns(&self) -> usize {
        self.max_turns
    }

    /// Free global slots right now.
    pub fn available(&self) -> usize {
        self.global.available_permits()
    }

    /// Waits for a provider slot, then a global slot, so a saturated provider never holds global
    /// slots while it waits.
    pub async fn acquire(&self, provider: &str) -> Result<TurnPermit, DriverError> {
        let closed = |err: tokio::sync::AcquireError| {
            DriverError::Protocol(format!("turn limiter closed: {err}"))
        };
        let provider_permit = match self.providers.get(&provider.trim().to_ascii_lowercase()) {
            Some(sem) => Some(Arc::clone(sem).acquire_owned().await.map_err(closed)?),
            None => None,
        };
        let global = Arc::clone(&self.global)
            .acquire_owned()
            .await
            .map_err(closed)?;
        Ok(TurnPermit {
            _provider: provider_permit,
            _global: global,
        })
    }
}
