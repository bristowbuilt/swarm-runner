//! Pure `TypeSafe` Jev (`typesafe/jev-1.14`) decision classifier types, question builders,
//! confidence-gating, and strict override-precedence resolution.
//!
//! Zero I/O, zero network, zero async runtime, and zero adapter imports.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::core::types::{ProofTier, WorkflowMode};

pub const DEFAULT_JEV_MODEL: &str = "typesafe/jev-1.14";
pub const DEFAULT_JEV_CONFIDENCE_THRESHOLD: f64 = 0.80;
pub const DEFAULT_JEV_TIMEOUT_MS: u64 = 3_000;
pub const DEFAULT_JEV_ENDPOINT: &str = "https://openrouter.ai/api/alpha/decisions";

/// Lifecycle phase at which a Jev decision batch was queried.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JevPhase {
    /// `t=0` launch-time workflow/routing classification.
    Launch,
    /// `t=spec` PDD fault-matrix classification.
    Spec,
    /// `t=pr` PR review comment triage (consumed by T3/C4).
    PrTriage,
}

/// A single structured choice question sent to `OpenRouter` `/api/alpha/decisions`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JevQuestion {
    /// Wire primitive type (always `"choice"` for built-in questions).
    #[serde(rename = "type")]
    pub kind: String,
    pub instructions: String,
    pub criteria: BTreeMap<String, String>,
}

/// Request payload sent to `OpenRouter` `POST /api/alpha/decisions`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JevDecisionRequest {
    pub model: String,
    pub state: String,
    pub questions: BTreeMap<String, JevQuestion>,
}

/// Parsed answer for a single question returned by `OpenRouter` Decisions.
///
/// Note: `OpenRouter`'s `/api/alpha/decisions` wire response supplies `"value"` + `"probabilities"`
/// without a top-level `"confidence"` key. The HTTP adapter (`src/adapters/jev.rs`) should parse
/// the wire payload and populate `confidence` from `probabilities.get(&choice)` (or an explicit
/// `"confidence"`/`"probability"` field when present).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JevAnswer {
    #[serde(alias = "value")]
    pub choice: String,
    #[serde(default)]
    pub probabilities: BTreeMap<String, f64>,
    pub confidence: f64,
}

/// Audited receipt for a single Jev decision call, persisted in `run.db` and surfaced in
/// `plan.json` and `verify{action:"status"}`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JevDecisionReceipt {
    pub id: String,
    pub model: String,
    pub phase: JevPhase,
    #[serde(default)]
    pub answers: BTreeMap<String, JevAnswer>,
    pub latency_ms: u64,
    #[serde(default)]
    pub cost_usd: f64,
    pub fallback_used: bool,
    /// Optional redacted diagnostic note when `fallback_used == true`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback_reason: Option<String>,
}

/// Runtime policy controlling Jev classification.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JevPolicy {
    pub model: String,
    pub confidence_threshold: f64,
    pub timeout_ms: u64,
    pub enabled: bool,
}

impl Default for JevPolicy {
    fn default() -> Self {
        Self {
            model: DEFAULT_JEV_MODEL.to_owned(),
            confidence_threshold: DEFAULT_JEV_CONFIDENCE_THRESHOLD,
            timeout_ms: DEFAULT_JEV_TIMEOUT_MS,
            enabled: true,
        }
    }
}

/// Confidence-gated outcome of a single Jev question.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum JevGatedDecision {
    /// Confidence met or exceeded the threshold without fallback.
    Locked { choice: String, confidence: f64 },
    /// Confidence was below threshold, invalid, missing, or fallback occurred.
    Advisory {
        choice: Option<String>,
        confidence: f64,
        fallback: bool,
    },
}

/// Review gate strategy selected for a swarm run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewGateMode {
    #[default]
    SingleCrossFamilyReviewer,
    TwoJudgeCouncil,
}

/// Disposition for an incoming PR review comment (`t=pr`, consumed by T3/C4).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PrCommentDisposition {
    ActionableFix,
    NeedsHumanAnswer,
    NonBlockingNit,
    Resolved,
}

impl PrCommentDisposition {
    pub fn parse(raw: &str) -> Option<Self> {
        let _ = raw;
        todo!("parse PrCommentDisposition choice string")
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ActionableFix => "actionable_fix",
            Self::NeedsHumanAnswer => "needs_human_answer",
            Self::NonBlockingNit => "non_blocking_nit",
            Self::Resolved => "resolved",
        }
    }
}

/// Explicit user/CLI/config/brief overrides. Any `Some(...)` value ALWAYS overrides Jev in both
/// directions (force-ON and force-OFF), even when Jev returns the opposite answer at `1.00`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LaunchOverrides {
    pub proof_tier: Option<ProofTier>,
    pub workflow_mode: Option<WorkflowMode>,
    pub benchmark: Option<bool>,
    pub council: Option<bool>,
    pub no_jev: bool,
    pub needs_scouts: Option<bool>,
    pub needs_visual_critic: Option<bool>,
    pub needs_verify_pack_extension: Option<bool>,
    pub needs_exploratory_qa: Option<bool>,
}

/// Deterministic Rust git-diff triggers that ALWAYS override Jev (Jev may never downgrade them).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeterministicDiffTriggers {
    /// True when `.swarm/formal/**` changed in the run diff.
    pub formal_files_changed: bool,
    /// True when `.swarm/bench/**` changed in the run diff.
    pub bench_files_changed: bool,
}

/// Provenance recorded for each resolved launch field.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DecisionSource {
    ExplicitOverride,
    DeterministicDiffTrigger,
    JevLocked,
    DeterministicDefault,
}

/// Resolved `t=0` launch decisions with per-field provenance and confidence-gated audit map.
#[allow(
    clippy::struct_excessive_bools,
    reason = "models the independent boolean launch routing decisions returned by the Jev t=0 batch"
)]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ResolvedLaunchPlan {
    pub workflow_mode: WorkflowMode,
    pub workflow_mode_source: DecisionSource,
    pub proof_tier: ProofTier,
    pub proof_tier_source: DecisionSource,
    pub needs_formal: bool,
    pub needs_formal_source: DecisionSource,
    pub needs_benchmark: bool,
    pub needs_benchmark_source: DecisionSource,
    pub review_gate: ReviewGateMode,
    pub review_gate_source: DecisionSource,
    pub needs_scouts: bool,
    pub needs_scouts_source: DecisionSource,
    pub needs_visual_critic: bool,
    pub needs_visual_critic_source: DecisionSource,
    pub needs_verify_pack_extension: bool,
    pub needs_verify_pack_extension_source: DecisionSource,
    pub needs_exploratory_qa: bool,
    pub needs_exploratory_qa_source: DecisionSource,
    pub multi_ticket_batch: bool,
    pub multi_ticket_batch_source: DecisionSource,
    pub gated: BTreeMap<String, JevGatedDecision>,
}

/// Builds the 9 batched `t=0` launch routing questions.
pub fn build_launch_questions() -> BTreeMap<String, JevQuestion> {
    todo!("build t=0 launch Jev questions")
}

/// Builds the 3 batched `t=spec` PDD fault-matrix questions (`needs_concurrency_barrier`,
/// `needs_compound_fault`, `needs_reopen_persistence`) whose criteria explicitly distinguish
/// runtime code implementing the behavior from prompt/doc/policy rules describing it.
pub fn build_spec_fault_matrix_questions() -> BTreeMap<String, JevQuestion> {
    todo!("build t=spec fault-matrix Jev questions")
}

/// Builds the `t=pr` comment triage question (`pr_comment_disposition`).
pub fn build_pr_triage_questions() -> BTreeMap<String, JevQuestion> {
    todo!("build t=pr PR comment triage Jev question")
}

/// Applies confidence gating to a single Jev answer against `threshold` and `fallback_used`.
pub fn gate_answer(
    answer: Option<&JevAnswer>,
    threshold: f64,
    fallback_used: bool,
) -> JevGatedDecision {
    let _ = (answer, threshold, fallback_used);
    todo!("gate Jev answer against confidence threshold")
}

/// Resolves `t=0` launch decisions with strict deterministic precedence:
/// - Deterministic diff triggers (`formal_files_changed`, `bench_files_changed`) unconditionally
///   keep `needs_formal = true` / `needs_benchmark = true` with
///   `DecisionSource::DeterministicDiffTrigger` (matching the completion gate in
///   `src/core/verification/surface_evals.rs`), even if an explicit override or Jev says otherwise.
/// - Explicit user/CLI/config/brief overrides (`overrides`) ALWAYS win over Jev in both directions
///   (force-ON & force-OFF), even when Jev returns the opposite answer at `confidence == 1.00`.
/// - Jev `Locked` (`confidence >= policy.confidence_threshold`, `!fallback_used`, enabled) applies
///   only to unspecified/auto fields (`workflow_mode = "formal"` maps to
///   `WorkflowMode::Standard` + `ProofTier::Formal` + `needs_formal = true`).
/// - Borderline (`< threshold`) or fallback yields `Advisory` and deterministic Rust defaults.
pub fn resolve_launch_plan(
    overrides: &LaunchOverrides,
    diff_triggers: &DeterministicDiffTriggers,
    receipt: Option<&JevDecisionReceipt>,
    policy: &JevPolicy,
) -> ResolvedLaunchPlan {
    let _ = (overrides, diff_triggers, receipt, policy);
    todo!("resolve launch plan with strict override precedence")
}

/// Resolves a `t=pr` PR review comment disposition from a Jev receipt.
/// Returns `(Some(disposition), Locked)` only when enabled, non-fallback, confidence meets
/// threshold, and the choice is a valid `PrCommentDisposition`; otherwise `(None, Advisory)`.
pub fn resolve_pr_comment_disposition(
    receipt: Option<&JevDecisionReceipt>,
    policy: &JevPolicy,
) -> (Option<PrCommentDisposition>, JevGatedDecision) {
    let _ = (receipt, policy);
    todo!("resolve PR comment disposition from Jev receipt")
}
