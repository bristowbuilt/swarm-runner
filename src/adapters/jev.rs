//! Fail-open HTTP adapter client, key/config resolution, and env toggle for `TypeSafe` Jev
//! (`POST https://openrouter.ai/api/alpha/decisions`).

mod openai;

use std::collections::BTreeMap;
use std::path::Path;
use std::time::{Duration, Instant};

use serde::Deserialize;

use crate::adapters::broker::{BrokerError, SwarmBroker};
use crate::adapters::secrets::load_secret_env_map;
use crate::core::error::CoreError;
use crate::core::jev::{
    DEFAULT_JEV_ENDPOINT, DeterministicDiffTriggers, JevAnswer, JevDecisionReceipt,
    JevDecisionRequest, JevPhase, JevPolicy, JevQuestion, LaunchOverrides, ResolvedLaunchPlan,
    build_launch_questions, build_pr_triage_questions, build_spec_fault_matrix_questions,
    resolve_launch_plan,
};
use crate::core::secrets::redact_text_with_secrets;
use crate::core::types::{ProofTier, WorkflowMode};

pub const OPENROUTER_API_KEY_ENV: &str = "OPENROUTER_API_KEY";
pub const SWARM_JEV_ENV: &str = "SWARM_JEV";

/// Parses `SWARM_JEV` env toggle (`false`/`0`/`off`/`no` -> `Some(false)`;
/// `true`/`1`/`on`/`yes` -> `Some(true)`; unset/empty -> `None`).
pub fn parse_swarm_jev_env(raw: Option<&str>) -> Option<bool> {
    let trimmed = raw?.trim();
    if trimmed.is_empty() {
        return None;
    }
    match trimmed.to_ascii_lowercase().as_str() {
        "false" | "0" | "off" | "no" => Some(false),
        "true" | "1" | "on" | "yes" => Some(true),
        _ => None,
    }
}

/// Resolves `OPENROUTER_API_KEY` from the Hub secrets vault first, then process env.
/// Returns `None` when absent or empty. Never logs the raw secret.
pub fn resolve_openrouter_api_key(hub_home: &Path) -> Option<String> {
    let vault = load_secret_env_map(hub_home);
    if let Some(val) = vault
        .get(OPENROUTER_API_KEY_ENV)
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
    {
        return Some(val.to_owned());
    }
    std::env::var(OPENROUTER_API_KEY_ENV)
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
}

#[derive(Debug, Default, Deserialize)]
struct RawSwarmToml {
    #[serde(default)]
    project: Option<RawProjectOverrides>,
    #[serde(default)]
    jev: Option<RawJevSection>,
}

#[derive(Debug, Default, Deserialize)]
struct RawProjectOverrides {
    #[serde(default)]
    proof_tier: Option<String>,
    #[serde(default)]
    benchmarks: Option<bool>,
    #[serde(default)]
    workflow_mode: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct RawJevSection {
    #[serde(default)]
    enabled: Option<bool>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    confidence_threshold: Option<f64>,
    #[serde(default)]
    timeout_ms: Option<u64>,
    #[serde(default)]
    council: Option<bool>,
    #[serde(default)]
    needs_scouts: Option<bool>,
    #[serde(default)]
    needs_visual_critic: Option<bool>,
    #[serde(default)]
    needs_verify_pack_extension: Option<bool>,
    #[serde(default)]
    needs_exploratory_qa: Option<bool>,
}

/// Parses `.swarm.toml` `[project]` and `[jev]` sections into `(JevPolicy, LaunchOverrides)`,
/// distinguishing omitted fields (`None`, auto-eligible for Jev) from explicitly configured
/// settings (`Some(...)`, strict user override in both directions).
pub fn parse_swarm_toml_jev_config(
    raw_toml: &str,
) -> Result<(JevPolicy, LaunchOverrides), CoreError> {
    let parsed: RawSwarmToml = toml::from_str(raw_toml)
        .map_err(|err| CoreError::InvalidConfig(format!("invalid .swarm.toml: {err}")))?;

    let mut policy = JevPolicy::default();
    let mut overrides = LaunchOverrides::default();

    if let Some(project) = parsed.project {
        if let Some(raw_tier) = project.proof_tier {
            let tier = ProofTier::parse(&raw_tier).ok_or_else(|| {
                CoreError::InvalidConfig(format!(
                    "unknown [project].proof_tier '{raw_tier}' (expected fast|standard|formal)"
                ))
            })?;
            overrides.proof_tier = Some(tier);
        }
        overrides.benchmark = project.benchmarks;
        if let Some(raw_mode) = project.workflow_mode {
            let mode = WorkflowMode::parse(&raw_mode).ok_or_else(|| {
                CoreError::InvalidConfig(format!(
                    "unknown [project].workflow_mode '{raw_mode}' (expected standard|design_iteration|quick_fix)"
                ))
            })?;
            overrides.workflow_mode = Some(mode);
        }
    }

    if let Some(jev) = parsed.jev {
        if let Some(enabled) = jev.enabled {
            policy.enabled = enabled;
            if !enabled {
                overrides.no_jev = true;
            }
        }
        if let Some(model) = jev
            .model
            .map(|m| m.trim().to_owned())
            .filter(|m| !m.is_empty())
        {
            policy.model = model;
        }
        if let Some(threshold) = jev.confidence_threshold {
            if !threshold.is_finite() || !(0.0..=1.0).contains(&threshold) {
                return Err(CoreError::InvalidConfig(format!(
                    "invalid [jev].confidence_threshold '{threshold}' (expected 0.0..=1.0)"
                )));
            }
            policy.confidence_threshold = threshold;
        }
        if let Some(timeout_ms) = jev.timeout_ms {
            policy.timeout_ms = timeout_ms.max(1);
        }
        overrides.council = jev.council;
        overrides.needs_scouts = jev.needs_scouts;
        overrides.needs_visual_critic = jev.needs_visual_critic;
        overrides.needs_verify_pack_extension = jev.needs_verify_pack_extension;
        overrides.needs_exploratory_qa = jev.needs_exploratory_qa;
    }

    Ok((policy, overrides))
}

/// Loads `.swarm.toml` (or `.swarm/project.toml`) Jev configuration fail-open.
pub fn load_repo_jev_config(repo_root: &Path) -> (JevPolicy, LaunchOverrides) {
    let candidates = [
        repo_root.join(".swarm.toml"),
        repo_root.join(".swarm/project.toml"),
    ];
    for path in candidates {
        if let Ok(raw) = std::fs::read_to_string(&path)
            && let Ok(parsed) = parse_swarm_toml_jev_config(&raw)
        {
            return parsed;
        }
    }
    (JevPolicy::default(), LaunchOverrides::default())
}

/// Merges two [`LaunchOverrides`] layers where `high_priority` (e.g. CLI flags or explicit brief
/// overrides) takes precedence over `base` (e.g. `.swarm.toml`).
pub fn merge_launch_overrides(
    base: &LaunchOverrides,
    high_priority: &LaunchOverrides,
) -> LaunchOverrides {
    LaunchOverrides {
        proof_tier: high_priority.proof_tier.or(base.proof_tier),
        workflow_mode: high_priority.workflow_mode.or(base.workflow_mode),
        benchmark: high_priority.benchmark.or(base.benchmark),
        council: high_priority.council.or(base.council),
        spec_council: high_priority.spec_council.or(base.spec_council),
        no_jev: high_priority.no_jev || base.no_jev,
        needs_scouts: high_priority.needs_scouts.or(base.needs_scouts),
        needs_visual_critic: high_priority
            .needs_visual_critic
            .or(base.needs_visual_critic),
        needs_verify_pack_extension: high_priority
            .needs_verify_pack_extension
            .or(base.needs_verify_pack_extension),
        needs_exploratory_qa: high_priority
            .needs_exploratory_qa
            .or(base.needs_exploratory_qa),
    }
}

#[derive(Debug, Deserialize)]
struct WireDecisionResponse {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    answers: Option<BTreeMap<String, WireDecisionAnswer>>,
    #[serde(default)]
    usage: Option<WireDecisionUsage>,
}

#[derive(Debug, Deserialize)]
struct WireDecisionAnswer {
    #[serde(default, alias = "choice")]
    value: Option<String>,
    #[serde(default)]
    probabilities: BTreeMap<String, f64>,
    #[serde(default, alias = "probability")]
    confidence: Option<f64>,
}

#[derive(Debug, Deserialize)]
struct WireDecisionUsage {
    #[serde(default)]
    cost: Option<f64>,
}

/// Thin fail-open async HTTP client for `OpenRouter` Decisions (`POST /api/alpha/decisions`).
///
/// Strictly fail-open: missing key, disabled policy, HTTP 401/429/5xx, malformed JSON, transport
/// errors, or timeouts return a deterministic [`JevDecisionReceipt`] with `fallback_used: true` and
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
        if let Some(key) =
            load_secret_env_map(hub_home).remove(crate::core::secrets::OPENAI_ROUTING_KEY)
        {
            openai::MODEL.clone_into(&mut policy.model);
            return Self::with_endpoint(policy, Some(key), openai::ENDPOINT);
        }
        let api_key = resolve_openrouter_api_key(hub_home);
        Self::new(policy, api_key)
    }

    pub(crate) fn configured(&self) -> bool {
        self.policy.enabled && self.api_key.is_some()
    }

    pub fn policy(&self) -> &JevPolicy {
        &self.policy
    }

    fn redact(&self, text: &str) -> String {
        match self.api_key.as_deref() {
            Some(key) if !key.is_empty() => redact_text_with_secrets(text, &[key]),
            _ => text.to_owned(),
        }
    }

    fn fallback_receipt(
        &self,
        phase: JevPhase,
        started: Instant,
        reason: &str,
        warn_stderr: bool,
    ) -> JevDecisionReceipt {
        let redacted = self.redact(reason);
        if warn_stderr {
            eprintln!("[swarm-runner] Jev classifier fallback ({phase:?}): {redacted}");
        }
        let latency_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        JevDecisionReceipt {
            id: format!("jev_fallback_{}", uuid::Uuid::new_v4().simple()),
            model: self.policy.model.clone(),
            phase,
            answers: BTreeMap::new(),
            latency_ms,
            cost_usd: 0.0,
            fallback_used: true,
            fallback_reason: Some(redacted),
        }
    }

    /// Sends a single batched decision request and returns an audited receipt.
    /// Never fails hard; returns `fallback_used: true` on any error or timeout.
    pub async fn decide(
        &self,
        phase: JevPhase,
        state: &str,
        questions: BTreeMap<String, JevQuestion>,
    ) -> JevDecisionReceipt {
        let started = Instant::now();
        if !self.policy.enabled {
            return self.fallback_receipt(phase, started, "Jev disabled by policy", false);
        }
        let Some(api_key) = self.api_key.as_deref() else {
            return self.fallback_receipt(
                phase,
                started,
                "OPENROUTER_API_KEY not configured",
                false,
            );
        };

        let raw_body = match self.send_decision_request(api_key, state, questions).await {
            Ok(body) => body,
            Err(reason) => return self.fallback_receipt(phase, started, &reason, true),
        };

        match self.parse_wire_response(phase, started, &raw_body) {
            Ok(receipt) => receipt,
            Err(reason) => self.fallback_receipt(phase, started, &reason, true),
        }
    }

    async fn send_decision_request(
        &self,
        api_key: &str,
        state: &str,
        questions: BTreeMap<String, JevQuestion>,
    ) -> Result<String, String> {
        let timeout = Duration::from_millis(self.policy.timeout_ms.max(1));
        let client = reqwest::Client::builder()
            .timeout(timeout)
            .connect_timeout(timeout)
            .build()
            .map_err(|err| format!("HTTP client build error: {}", err.without_url()))?;

        let payload = JevDecisionRequest {
            model: self.policy.model.clone(),
            state: state.to_owned(),
            questions,
        };

        let direct = self.endpoint == openai::ENDPOINT;
        let request_fut = async {
            let request = client.post(&self.endpoint).bearer_auth(api_key);
            let request = if direct {
                request.json(&openai::payload(&payload))
            } else {
                request
                    .header(
                        "HTTP-Referer",
                        "https://github.com/bristowbuilt/swarm-runner",
                    )
                    .header("X-Title", "swarm-runner")
                    .json(&payload)
            };
            let resp = request
                .send()
                .await
                .map_err(|err| format!("request failed: {}", err.without_url()))?;

            let status = resp.status();
            let body = resp
                .text()
                .await
                .map_err(|err| format!("response read failed: {}", err.without_url()))?;

            if !status.is_success() {
                if direct {
                    return Err(format!("OpenAI HTTP {}", status.as_u16()));
                }
                let snippet: String = body.chars().take(240).collect();
                return Err(format!("HTTP {}: {}", status.as_u16(), snippet.trim()));
            }
            if direct {
                openai::normalize(&body, &payload)
            } else {
                Ok(body)
            }
        };

        tokio::time::timeout(timeout, request_fut)
            .await
            .unwrap_or_else(|_elapsed| {
                Err(format!(
                    "request timed out after {}ms",
                    self.policy.timeout_ms
                ))
            })
    }

    fn parse_wire_response(
        &self,
        phase: JevPhase,
        started: Instant,
        raw_body: &str,
    ) -> Result<JevDecisionReceipt, String> {
        let parsed: WireDecisionResponse = serde_json::from_str(raw_body)
            .map_err(|err| format!("malformed JSON response: {err}"))?;
        let raw_answers = parsed
            .answers
            .filter(|m| !m.is_empty())
            .ok_or_else(|| "response missing non-empty 'answers' map".to_owned())?;

        let mut answers = BTreeMap::new();
        for (key, wire) in raw_answers {
            let choice = wire
                .value
                .map(|v| v.trim().to_owned())
                .filter(|v| !v.is_empty())
                .ok_or_else(|| format!("answer '{key}' missing choice value"))?;
            let confidence = wire
                .confidence
                .or_else(|| wire.probabilities.get(&choice).copied())
                .unwrap_or(0.0);
            answers.insert(
                key,
                JevAnswer {
                    choice,
                    probabilities: wire.probabilities,
                    confidence,
                },
            );
        }

        let id = parsed
            .id
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| format!("jev_{}", uuid::Uuid::new_v4().simple()));
        let model = parsed
            .model
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| self.policy.model.clone());
        let cost_usd = parsed
            .usage
            .and_then(|u| u.cost)
            .filter(|c| c.is_finite() && *c >= 0.0)
            .unwrap_or(0.0);
        let latency_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);

        Ok(JevDecisionReceipt {
            id,
            model,
            phase,
            answers,
            latency_ms,
            cost_usd,
            fallback_used: false,
            fallback_reason: None,
        })
    }

    /// Executes the single batched `t=0` launch classification call.
    pub async fn classify_launch(&self, state: &str) -> JevDecisionReceipt {
        self.decide(JevPhase::Launch, state, build_launch_questions())
            .await
    }

    /// Executes the single batched `t=spec` PDD fault-matrix classification call.
    pub async fn classify_spec_fault_matrix(&self, state: &str) -> JevDecisionReceipt {
        self.decide(JevPhase::Spec, state, build_spec_fault_matrix_questions())
            .await
    }

    /// Executes the `t=pr` PR review comment triage call (consumed by T3/C4).
    pub async fn classify_pr_comment(&self, state: &str) -> JevDecisionReceipt {
        self.decide(JevPhase::PrTriage, state, build_pr_triage_questions())
            .await
    }
}

/// Applies a [`ResolvedLaunchPlan`] to `broker`, persisting `proof_tier`, `workflow_mode`,
/// `benchmark_required`, and the resolved launch plan summary into `run.db`.
pub fn apply_launch_plan(
    broker: &SwarmBroker,
    plan: &ResolvedLaunchPlan,
) -> Result<(), BrokerError> {
    broker.set_proof_tier(plan.proof_tier)?;
    broker.set_workflow_mode(plan.workflow_mode)?;
    broker.set_benchmark_required(plan.needs_benchmark)?;
    broker.set_jev_launch_plan(plan)?;
    Ok(())
}

/// Runs `t=0` Jev launch classification, persists the receipt into `run.db`, resolves strict
/// override precedence, and applies the resulting [`ResolvedLaunchPlan`] to `broker`.
pub async fn classify_and_apply_launch(
    broker: &SwarmBroker,
    hub_home: &Path,
    goal: &str,
    explicit_overrides: &LaunchOverrides,
    diff_triggers: &DeterministicDiffTriggers,
) -> Result<ResolvedLaunchPlan, BrokerError> {
    let (mut policy, toml_overrides) = load_repo_jev_config(broker.repo_root());
    let overrides = merge_launch_overrides(&toml_overrides, explicit_overrides);
    if overrides.spec_council.is_some() {
        broker.set_spec_council_override(overrides.spec_council)?;
    }
    if overrides.no_jev
        || parse_swarm_jev_env(std::env::var(SWARM_JEV_ENV).ok().as_deref()) == Some(false)
    {
        policy.enabled = false;
    }

    if !policy.enabled {
        broker.set_jev_disabled(true)?;
        let plan = resolve_launch_plan(&overrides, diff_triggers, None, &policy);
        apply_launch_plan(broker, &plan)?;
        return Ok(plan);
    }

    let client = JevDecisionClient::from_hub_home(hub_home, policy);
    let receipt = client.classify_launch(goal).await;
    broker.append_jev_receipt(&receipt)?;
    let plan = resolve_launch_plan(&overrides, diff_triggers, Some(&receipt), client.policy());
    apply_launch_plan(broker, &plan)?;
    Ok(plan)
}

/// Runs `t=0` Jev launch classification from synchronous callers (e.g. `prepare_campaign_broker`),
/// bridging safely onto Tokio without panicking under current-thread, multi-thread, or non-Tokio
/// contexts. Strictly fail-open on runtime errors.
pub fn classify_and_apply_launch_blocking(
    broker: &SwarmBroker,
    hub_home: &Path,
    goal: &str,
    explicit_overrides: &LaunchOverrides,
    diff_triggers: &DeterministicDiffTriggers,
) -> Result<ResolvedLaunchPlan, BrokerError> {
    let (mut policy, toml_overrides) = load_repo_jev_config(broker.repo_root());
    let overrides = merge_launch_overrides(&toml_overrides, explicit_overrides);
    if overrides.spec_council.is_some() {
        broker.set_spec_council_override(overrides.spec_council)?;
    }
    if overrides.no_jev
        || parse_swarm_jev_env(std::env::var(SWARM_JEV_ENV).ok().as_deref()) == Some(false)
    {
        policy.enabled = false;
    }

    if !policy.enabled {
        broker.set_jev_disabled(true)?;
        let plan = resolve_launch_plan(&overrides, diff_triggers, None, &policy);
        apply_launch_plan(broker, &plan)?;
        return Ok(plan);
    }

    let client = JevDecisionClient::from_hub_home(hub_home, policy);
    let receipt = run_jev_future_blocking(
        {
            let client = client.clone();
            let goal_owned = goal.to_owned();
            async move { client.classify_launch(&goal_owned).await }
        },
        &client,
        JevPhase::Launch,
    );
    broker.append_jev_receipt(&receipt)?;
    let plan = resolve_launch_plan(&overrides, diff_triggers, Some(&receipt), client.policy());
    apply_launch_plan(broker, &plan)?;
    Ok(plan)
}

/// Fail-open `t=spec` fault-matrix classification when a PDD spec is submitted.
/// Persists the receipt into `run.db` and never fails spec submission.
pub fn classify_and_record_spec_fault_matrix_blocking(
    broker: &SwarmBroker,
    hub_home: &Path,
    spec_id: &str,
    invariants_summary: &[String],
    locked_paths: &[String],
) -> Option<JevDecisionReceipt> {
    if broker.is_jev_disabled().unwrap_or(false) {
        return None;
    }
    let (mut policy, toml_overrides) = load_repo_jev_config(broker.repo_root());
    if toml_overrides.no_jev
        || parse_swarm_jev_env(std::env::var(SWARM_JEV_ENV).ok().as_deref()) == Some(false)
    {
        policy.enabled = false;
    }
    if !policy.enabled {
        return None;
    }

    let client = JevDecisionClient::from_hub_home(hub_home, policy);
    let goal = broker.get_goal().ok().flatten().unwrap_or_default();
    let state = format!(
        "Goal: {goal}\nSpec ID: {spec_id}\nLocked paths: {}\nInvariants:\n{}",
        locked_paths.join(", "),
        invariants_summary.join("\n")
    );
    let receipt = run_jev_future_blocking(
        {
            let client = client.clone();
            async move { client.classify_spec_fault_matrix(&state).await }
        },
        &client,
        JevPhase::Spec,
    );
    let _ = broker.record_jev_spec_receipt(spec_id, &receipt);
    Some(receipt)
}

fn run_jev_future_blocking<F>(
    fut: F,
    client: &JevDecisionClient,
    phase: JevPhase,
) -> JevDecisionReceipt
where
    F: std::future::Future<Output = JevDecisionReceipt> + Send + 'static,
{
    use tokio::runtime::{Handle, RuntimeFlavor};
    let started = Instant::now();
    match Handle::try_current() {
        Ok(handle) if handle.runtime_flavor() == RuntimeFlavor::MultiThread => {
            tokio::task::block_in_place(|| handle.block_on(fut))
        }
        Ok(_) => std::thread::spawn(move || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .ok()
                .map(|rt| rt.block_on(fut))
        })
        .join()
        .ok()
        .flatten()
        .unwrap_or_else(|| {
            client.fallback_receipt(phase, started, "async bridge runtime unavailable", true)
        }),
        Err(_) => tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_or_else(
                |err| {
                    client.fallback_receipt(
                        phase,
                        started,
                        &format!("tokio runtime unavailable: {err}"),
                        true,
                    )
                },
                |rt| rt.block_on(fut),
            ),
    }
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "unit tests for Jev launch/spec broker wiring"
)]
mod tests {
    use super::*;
    use crate::core::types::{MemberName, PlanGoal, SwarmPlan};
    use tempfile::TempDir;

    fn init_git_repo(dir: &Path) {
        for args in [
            &["init", "-q", "-b", "main"][..],
            &["config", "core.autocrlf", "false"][..],
            &["config", "core.eol", "lf"][..],
            &["config", "user.email", "jev-unit@example.com"][..],
            &["config", "user.name", "Jev Unit"][..],
        ] {
            let out = std::process::Command::new("git")
                .args(args)
                .current_dir(dir)
                .output()
                .expect("git init/config");
            assert!(out.status.success());
        }
        std::fs::write(dir.join("README.md"), "# jev unit\n").expect("write README");
        for args in [
            &["add", "README.md"][..],
            &["commit", "-q", "-m", "init"][..],
        ] {
            let out = std::process::Command::new("git")
                .args(args)
                .current_dir(dir)
                .output()
                .expect("git commit");
            assert!(out.status.success());
        }
    }

    #[tokio::test]
    async fn launch_and_spec_wiring_persists_receipts_and_refreshes_plan_json() {
        let tmp = TempDir::new().expect("tempdir");
        let repo = tmp.path().join("repo");
        let run_dir = tmp.path().join("run");
        let hub_home = tmp.path().join("hub");
        std::fs::create_dir_all(&repo).expect("mkdir repo");
        std::fs::create_dir_all(&run_dir).expect("mkdir run");
        std::fs::create_dir_all(&hub_home).expect("mkdir hub");
        init_git_repo(&repo);

        let (broker, _tok) =
            SwarmBroker::open_for_hub(repo.clone(), run_dir.clone(), &hub_home).expect("broker");
        let overrides = LaunchOverrides {
            proof_tier: Some(ProofTier::Standard),
            benchmark: Some(true),
            ..LaunchOverrides::default()
        };
        let plan = classify_and_apply_launch(
            &broker,
            &hub_home,
            "Implement Jev launch wiring",
            &overrides,
            &DeterministicDiffTriggers::default(),
        )
        .await
        .expect("classify_and_apply_launch");
        assert_eq!(plan.proof_tier, ProofTier::Standard);
        assert!(plan.needs_benchmark);
        assert!(broker.get_benchmark_required().expect("bench required"));

        let initial_plan = SwarmPlan {
            goal: PlanGoal {
                title: "Test".to_owned(),
                line: "Verify mid-run plan.json refresh".to_owned(),
            },
            tasks: BTreeMap::new(),
            threads: Vec::new(),
            tracks: Vec::new(),
        };
        broker
            .set_plan(&MemberName::coordinator(), initial_plan)
            .expect("set_plan");

        let spec_author = MemberName::parse_any("spec-author").expect("member");
        broker
            .submit_pdd_spec(
                &spec_author,
                "s-jev-wiring".to_owned(),
                vec!["INV-1: persist receipts".to_owned()],
                vec!["README.md".to_owned()],
                Some(ProofTier::Standard),
                Some("true".to_owned()),
                None,
            )
            .expect("submit_pdd_spec");

        let receipts = broker.get_jev_receipts().expect("receipts");
        assert!(
            receipts.iter().any(|r| r.phase == JevPhase::Launch),
            "expected Launch receipt in run.db: {receipts:?}"
        );
        assert!(
            receipts.iter().any(|r| r.phase == JevPhase::Spec),
            "expected Spec receipt in run.db: {receipts:?}"
        );

        let plan_raw = std::fs::read_to_string(run_dir.join("plan.json")).expect("read plan.json");
        let plan_val: serde_json::Value = serde_json::from_str(&plan_raw).expect("parse plan.json");
        let jev_receipts = plan_val["jev"]["receipts"]
            .as_array()
            .expect("plan.json jev.receipts array");
        assert!(
            jev_receipts.len() >= 2,
            "plan.json must reflect both Launch and Spec receipts after mid-run append"
        );
    }

    #[test]
    fn blocking_launch_respects_no_jev_and_toml_overrides() {
        let tmp = TempDir::new().expect("tempdir");
        let repo = tmp.path().join("repo");
        let run_dir = tmp.path().join("run");
        let hub_home = tmp.path().join("hub");
        std::fs::create_dir_all(&repo).expect("mkdir repo");
        std::fs::create_dir_all(&run_dir).expect("mkdir run");
        std::fs::create_dir_all(&hub_home).expect("mkdir hub");
        init_git_repo(&repo);
        std::fs::write(
            repo.join(".swarm.toml"),
            "[project]\nproof_tier = \"formal\"\nbenchmarks = false\n\n[jev]\nenabled = false\n",
        )
        .expect("write .swarm.toml");

        let (broker, _tok) =
            SwarmBroker::open_for_hub(repo, run_dir, &hub_home).expect("open broker");
        let resolved = classify_and_apply_launch_blocking(
            &broker,
            &hub_home,
            "Sync launch test",
            &LaunchOverrides::default(),
            &DeterministicDiffTriggers::default(),
        )
        .expect("classify_and_apply_launch_blocking");
        assert_eq!(resolved.proof_tier, ProofTier::Formal);
        assert!(!resolved.needs_benchmark);
        assert!(broker.is_jev_disabled().expect("jev disabled"));
        assert!(
            broker.get_jev_receipts().expect("receipts").is_empty(),
            "disabled Jev should not record receipts or make network calls"
        );
    }
}
