//! Fail-open HTTP adapter client, key/config resolution, and env toggle for `TypeSafe` Jev
//! (`POST https://openrouter.ai/api/alpha/decisions`).

use std::collections::BTreeMap;
use std::path::Path;

use crate::adapters::broker::{BrokerError, SwarmBroker};
use crate::core::error::CoreError;
use crate::core::jev::{
    DEFAULT_JEV_ENDPOINT, JevDecisionReceipt, JevPhase, JevPolicy, JevQuestion, LaunchOverrides,
    ResolvedLaunchPlan,
};

pub const OPENROUTER_API_KEY_ENV: &str = "OPENROUTER_API_KEY";
pub const SWARM_JEV_ENV: &str = "SWARM_JEV";

/// Parses `SWARM_JEV` env toggle (`false`/`0`/`off`/`no` -> `Some(false)`;
/// `true`/`1`/`on`/`yes` -> `Some(true)`; unset/empty -> `None`).
pub fn parse_swarm_jev_env(raw: Option<&str>) -> Option<bool> {
    let _ = raw;
    todo!("parse SWARM_JEV env value")
}

/// Resolves `OPENROUTER_API_KEY` from the Hub secrets vault first, then process env.
/// Returns `None` when absent or empty. Never logs the raw secret.
pub fn resolve_openrouter_api_key(hub_home: &Path) -> Option<String> {
    let _ = hub_home;
    todo!("resolve OPENROUTER_API_KEY from vault then env")
}

/// Parses `.swarm.toml` `[project]` and `[jev]` sections into `(JevPolicy, LaunchOverrides)`,
/// distinguishing omitted fields (`None`, auto-eligible for Jev) from explicitly configured
/// settings (`Some(...)`, strict user override in both directions).
pub fn parse_swarm_toml_jev_config(
    raw_toml: &str,
) -> Result<(JevPolicy, LaunchOverrides), CoreError> {
    let _ = raw_toml;
    todo!("parse .swarm.toml [project] and [jev] overrides")
}

/// Thin fail-open async HTTP client for `OpenRouter` Decisions (`POST /api/alpha/decisions`).
///
/// Strictly fail-open: missing key, disabled policy, HTTP 401/429/5xx, malformed JSON, transport
/// errors, or timeouts return a deterministic `JevDecisionReceipt` with `fallback_used: true` and
/// redacted reason. Never leaks the API key in `Debug`, logs, or returned receipts.
#[derive(Clone)]
pub struct JevDecisionClient {
    endpoint: String,
    api_key: Option<String>,
    policy: JevPolicy,
}

impl std::fmt::Debug for JevDecisionClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("JevDecisionClient")
            .field("endpoint", &self.endpoint)
            .field("api_key_configured", &self.api_key.is_some())
            .field("policy", &self.policy)
            .finish()
    }
}

impl JevDecisionClient {
    pub fn new(policy: JevPolicy, api_key: Option<String>) -> Self {
        Self::with_endpoint(policy, api_key, DEFAULT_JEV_ENDPOINT)
    }

    pub fn with_endpoint(
        policy: JevPolicy,
        api_key: Option<String>,
        endpoint: impl Into<String>,
    ) -> Self {
        let cleaned_key = api_key
            .map(|k| k.trim().to_owned())
            .filter(|k| !k.is_empty());
        Self {
            endpoint: endpoint.into(),
            api_key: cleaned_key,
            policy,
        }
    }

    pub fn from_hub_home(hub_home: &Path, mut policy: JevPolicy) -> Self {
        if parse_swarm_jev_env(std::env::var(SWARM_JEV_ENV).ok().as_deref()) == Some(false) {
            policy.enabled = false;
        }
        let api_key = resolve_openrouter_api_key(hub_home);
        Self::new(policy, api_key)
    }

    pub fn policy(&self) -> &JevPolicy {
        &self.policy
    }

    /// Sends a single batched decision request and returns an audited receipt.
    /// Never fails hard; returns `fallback_used: true` on any error or timeout.
    pub async fn decide(
        &self,
        phase: JevPhase,
        state: &str,
        questions: BTreeMap<String, JevQuestion>,
    ) -> JevDecisionReceipt {
        let _ = (&self.endpoint, &self.api_key, phase, state, questions);
        todo!("execute OpenRouter Decisions POST with strict timeout and fail-open fallback")
    }

    /// Executes the single batched `t=0` launch classification call.
    pub async fn classify_launch(&self, state: &str) -> JevDecisionReceipt {
        let _ = state;
        todo!("classify t=0 launch questions")
    }

    /// Executes the single batched `t=spec` PDD fault-matrix classification call.
    pub async fn classify_spec_fault_matrix(&self, state: &str) -> JevDecisionReceipt {
        let _ = state;
        todo!("classify t=spec fault-matrix questions")
    }

    /// Executes the `t=pr` PR review comment triage call (consumed by T3/C4).
    pub async fn classify_pr_comment(&self, state: &str) -> JevDecisionReceipt {
        let _ = state;
        todo!("classify t=pr PR review comment")
    }
}

/// Applies a [`ResolvedLaunchPlan`] to `broker`, persisting `proof_tier`, `workflow_mode`,
/// and `benchmark_required` into `run.db`.
pub fn apply_launch_plan(
    broker: &SwarmBroker,
    plan: &ResolvedLaunchPlan,
) -> Result<(), BrokerError> {
    let _ = (broker, plan);
    todo!("apply ResolvedLaunchPlan to SwarmBroker and persist to run.db")
}
