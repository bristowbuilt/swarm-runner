//! Deterministic [`DriverExecutor`] test double for engine and GitHub integration tests.

use std::collections::VecDeque;
use std::fmt;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use swarm_core::ports::{TurnOutcome, TurnRequest, TurnStatus};
use swarm_core::types::UsageMetrics;
use tokio::sync::watch;

use crate::error::DriverError;
use crate::{BoxFuture, DriverExecutor};

/// Computes a reply from the request.
pub type MockHandler = Arc<dyn Fn(&TurnRequest) -> Result<TurnOutcome, DriverError> + Send + Sync>;

/// Replies from a FIFO script first, then a handler, then a default echo; records every request.
///
/// A turn whose cancel flag is already set returns `TurnStatus::Cancelled` without consuming
/// the script.
#[derive(Default)]
pub struct MockDriverExecutor {
    script: Mutex<VecDeque<Result<TurnOutcome, DriverError>>>,
    handler: Option<MockHandler>,
    requests: Mutex<Vec<TurnRequest>>,
}

impl fmt::Debug for MockDriverExecutor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MockDriverExecutor")
            .field("scripted", &lock(&self.script).len())
            .field("requests", &lock(&self.requests).len())
            .field("has_handler", &self.handler.is_some())
            .finish()
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl MockDriverExecutor {
    pub fn new() -> Self {
        Self::default()
    }

    /// Unscripted turns are answered by `handler`.
    pub fn with_handler(
        handler: impl Fn(&TurnRequest) -> Result<TurnOutcome, DriverError> + Send + Sync + 'static,
    ) -> Self {
        Self {
            handler: Some(Arc::new(handler)),
            ..Self::default()
        }
    }

    /// Queues `outcome` for the next unanswered turn.
    pub fn push_outcome(&self, outcome: TurnOutcome) -> &Self {
        lock(&self.script).push_back(Ok(outcome));
        self
    }

    /// Queues `error` for the next unanswered turn.
    pub fn push_error(&self, error: DriverError) -> &Self {
        lock(&self.script).push_back(Err(error));
        self
    }

    /// Every request seen so far, in order.
    pub fn requests(&self) -> Vec<TurnRequest> {
        lock(&self.requests).clone()
    }

    /// A completed outcome with `text` and injected token/cost `usage`.
    pub fn completed(session_id: &str, text: &str, usage: UsageMetrics) -> TurnOutcome {
        TurnOutcome {
            session_id: Some(session_id.to_owned()),
            final_text: text.to_owned(),
            status: TurnStatus::Completed,
            usage,
            error: None,
        }
    }

    /// A quota-exhausted outcome.
    pub fn quota_exhausted() -> TurnOutcome {
        TurnOutcome {
            session_id: None,
            final_text: String::new(),
            status: TurnStatus::QuotaExhausted,
            usage: UsageMetrics::default(),
            error: None,
        }
    }

    fn answer(
        &self,
        request: &TurnRequest,
        cancel: &watch::Receiver<bool>,
    ) -> Result<TurnOutcome, DriverError> {
        lock(&self.requests).push(request.clone());
        if *cancel.borrow() {
            return Ok(TurnOutcome {
                session_id: request.session_id.clone(),
                final_text: String::new(),
                status: TurnStatus::Cancelled,
                usage: UsageMetrics::default(),
                error: None,
            });
        }
        if let Some(scripted) = lock(&self.script).pop_front() {
            return scripted;
        }
        if let Some(handler) = &self.handler {
            return handler(request);
        }
        let session = request
            .session_id
            .clone()
            .unwrap_or_else(|| format!("mock-{}", request.member));
        let echo = format!("mock {}: {}", request.member, request.prompt);
        Ok(Self::completed(&session, &echo, UsageMetrics::default()))
    }
}

impl DriverExecutor for MockDriverExecutor {
    fn execute_turn<'a>(
        &'a self,
        request: &'a TurnRequest,
        _timeout: Duration,
        cancel: watch::Receiver<bool>,
    ) -> BoxFuture<'a, Result<TurnOutcome, DriverError>> {
        let result = self.answer(request, &cancel);
        Box::pin(async move { result })
    }
}
