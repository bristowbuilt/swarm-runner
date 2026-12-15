//! Pure `TypeSafe` Jev (`typesafe/jev-1.14`) decision classifier types, question builders,
//! confidence-gating, and strict override-precedence resolution.
//!
//! Zero I/O, zero network, zero async runtime, and zero adapter imports.

use std::collections::BTreeMap;
use std::fmt::Write as _;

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
/// without a top-level `"confidence"` key. The HTTP adapter (`src/adapters/jev.rs`) parses
/// the wire payload and populates `confidence` from `probabilities.get(&choice)` (or an explicit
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

/// A `t=spec` receipt together with the PDD spec it classified, as `pdd{action:"submit_spec"}`
/// (`jev_receipt`) and `pdd{action:"status"}` (`jev_spec_receipts`) return it. `spec_id` is
/// `None` for a receipt recorded before specs and receipts were linked.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JevSpecReceipt {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spec_id: Option<String>,
    #[serde(flatten)]
    pub receipt: JevDecisionReceipt,
}

/// Compact summary of one persisted Jev receipt for `plan.json` and `verify{action:"status"}`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JevReceiptSummary {
    pub id: String,
    pub model: String,
    pub phase: JevPhase,
    pub latency_ms: u64,
    pub cost_usd: f64,
    pub fallback_used: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback_reason: Option<String>,
    pub decisions: BTreeMap<String, JevGatedDecision>,
}

/// Compact Jev status payload surfaced in `plan.json` and `verify{action:"status"}`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JevStatusSummary {
    pub receipts: Vec<JevReceiptSummary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launch_plan: Option<ResolvedLaunchPlan>,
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
        match raw.trim().to_ascii_lowercase().as_str() {
            "actionable_fix" => Some(Self::ActionableFix),
            "needs_human_answer" => Some(Self::NeedsHumanAnswer),
            "non_blocking_nit" => Some(Self::NonBlockingNit),
            "resolved" => Some(Self::Resolved),
            _ => None,
        }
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spec_council: Option<bool>,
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

fn choice_question(instructions: &str, options: &[(&str, &str)]) -> JevQuestion {
    let criteria = options
        .iter()
        .map(|&(k, v)| (k.to_owned(), v.to_owned()))
        .collect();
    JevQuestion {
        kind: "choice".to_owned(),
        instructions: instructions.to_owned(),
        criteria,
    }
}

type QuestionSpec<'a> = (&'a str, &'a str, &'a [(&'a str, &'a str)]);

const LAUNCH_QUESTION_SPECS: &[QuestionSpec<'static>] = &[
    (
        "workflow_mode",
        "Select the primary swarm workflow mode for this run based on scope, UI iteration needs, and formal protocol rigor.",
        &[
            (
                "quick_fix",
                "Small localized bug fix, typo, config tweak, or trivial single-file change that does not need full PDD ceremony.",
            ),
            (
                "standard",
                "Standard feature, refactor, or bug fix needing PDD spec + implementation + independent review.",
            ),
            (
                "design_iteration",
                "Visual, layout, CSS, or interactive UI redesign requiring iterative visual inspection and owner design checks.",
            ),
            (
                "formal",
                "Concurrency protocol, state machine, distributed consensus, lock ordering, or safety-critical invariant requiring TLA+/TLC formal verification.",
            ),
        ],
    ),
    (
        "needs_scouts",
        "Decide whether read-only codebase scouts should map unfamiliar seams before spec authoring.",
        &[
            (
                "yes",
                "Task spans multiple modules, unfamiliar subsystems, or cross-layer seams where upfront codebase mapping prevents wrong assumptions.",
            ),
            (
                "no",
                "Task is self-contained with explicit file paths or trivial scope that does not benefit from dedicated scout exploration.",
            ),
        ],
    ),
    (
        "ticket_shape",
        "Decide whether the goal should execute as one builder slice or decompose into a multi-ticket parallel batch.",
        &[
            (
                "single_builder",
                "Cohesive single deliverable best owned end-to-end by one builder without parallel ticket coordination overhead.",
            ),
            (
                "multi_ticket_batch",
                "Multiple independent deliverables, numbered tickets (T1/T2/T3), or clearly separable feature tracks that benefit from parallel builders.",
            ),
        ],
    ),
    (
        "review_gate",
        "Select the review gate structure appropriate for the risk and architectural blast radius of this run.",
        &[
            (
                "single_cross_family_reviewer",
                "Standard run adequately verified by one independent cross-family reviewer.",
            ),
            (
                "two_judge_council",
                "High-risk architectural, security, or multi-ticket cross-seam change warranting a two-judge review council.",
            ),
        ],
    ),
    (
        "needs_formal",
        "Decide whether this task requires TLA+/TLC formal model checking.",
        &[
            (
                "yes",
                "Task modifies runtime state-machine transitions, lock/lease protocols, merge queues, or explicitly requests formal TLA+/TLC verification.",
            ),
            (
                "no",
                "Task does not require formal TLA+/TLC model checking.",
            ),
        ],
    ),
    (
        "needs_visual_critic",
        "Decide whether this task modifies visible UI layout, styling, or rendered screens needing a visual critic.",
        &[
            (
                "yes",
                "Task creates or changes visible web, desktop, or mobile/SwiftUI screens, styling, layout, or visual components.",
            ),
            (
                "no",
                "Task is backend, CLI, core logic, docs, or non-visual refactoring with no visible UI impact.",
            ),
        ],
    ),
    (
        "needs_verify_pack_extension",
        "Decide whether this task adds a major end-to-end subsystem or user-facing workflow that should extend the repository verification pack.",
        &[
            (
                "yes",
                "Task introduces a new end-to-end subsystem, CLI command, API flow, or lifecycle invariant that should be covered by the repo verification pack.",
            ),
            (
                "no",
                "Existing verification pack and unit/PDD tests are sufficient without extending pack features.",
            ),
        ],
    ),
    (
        "needs_exploratory_qa",
        "Decide whether this task warrants dedicated live exploratory QA beyond automated spec and unit tests.",
        &[
            (
                "yes",
                "Task alters interactive user flows, multi-step UI state, live server behavior, or complex integration boundaries benefiting from exploratory QA.",
            ),
            (
                "no",
                "Deterministic unit, property, and PDD spec tests fully cover the change without exploratory QA.",
            ),
        ],
    ),
    (
        "needs_benchmark",
        "Decide whether this task targets performance, latency, throughput, or explicitly requests benchmarking.",
        &[
            (
                "yes",
                "Task optimizes latency, throughput, memory, caching, or hot-path performance, or explicitly requests benchmark verification.",
            ),
            (
                "no",
                "Task is functional or structural without performance claims or benchmark requirements.",
            ),
        ],
    ),
];

fn build_questions_from_specs(specs: &[QuestionSpec<'_>]) -> BTreeMap<String, JevQuestion> {
    specs
        .iter()
        .map(|&(key, instructions, options)| {
            (key.to_owned(), choice_question(instructions, options))
        })
        .collect()
}

/// Builds the 9 batched `t=0` launch routing questions.
pub fn build_launch_questions() -> BTreeMap<String, JevQuestion> {
    build_questions_from_specs(LAUNCH_QUESTION_SPECS)
}

/// Builds the 3 batched `t=spec` PDD fault-matrix questions (`needs_concurrency_barrier`,
/// `needs_compound_fault`, `needs_reopen_persistence`) whose criteria explicitly distinguish
/// runtime code implementing the behavior from prompt/doc/policy rules describing it.
pub fn build_spec_fault_matrix_questions() -> BTreeMap<String, JevQuestion> {
    BTreeMap::from([
        (
            "needs_concurrency_barrier".to_owned(),
            choice_question(
                "Decide whether the PDD spec must include deterministic concurrency-barrier tests for runtime code implementing concurrent execution, locks, queues, or shared mutable state (NOT prompt, doc, markdown, or policy rules describing concurrency).",
                &[
                    (
                        "yes",
                        "The ticket changes runtime code implementing concurrent workers, async tasks, mutexes/locks, atomic state transitions, queues, or race-sensitive I/O where interleaving bugs can occur.",
                    ),
                    (
                        "no",
                        "Changes only touch prompt, doc, markdown, or policy rules describing concurrency, or pure single-threaded/stateless logic without runtime concurrent state.",
                    ),
                ],
            ),
        ),
        (
            "needs_compound_fault".to_owned(),
            choice_question(
                "Decide whether the PDD spec must include compound-fault tests for runtime code implementing auth/session renewal, offline outbox/sync, or multi-step mutations (NOT prompt, doc, markdown, or policy rules describing fault handling).",
                &[
                    (
                        "yes",
                        "The ticket changes runtime code implementing auth/token refresh, retries, offline outbox/sync, or multi-step network/storage mutations where compound failures (e.g., 401 + 503 outage, cancel mid-flight) can occur.",
                    ),
                    (
                        "no",
                        "Changes only touch prompt, doc, markdown, or policy rules describing compound faults, or simple pure/single-step code without multi-step runtime fault paths.",
                    ),
                ],
            ),
        ),
        (
            "needs_reopen_persistence".to_owned(),
            choice_question(
                "Decide whether the PDD spec must include cold-reopen persistence tests for runtime code implementing SQLite/disk storage, local caches, or persisted pagination state (NOT prompt, doc, markdown, or policy rules describing persistence).",
                &[
                    (
                        "yes",
                        "The ticket changes runtime code implementing durable SQLite/file persistence, local cache hydration, or persisted pagination cursors/queues that must survive teardown and cold reopen from disk.",
                    ),
                    (
                        "no",
                        "Changes only touch prompt, doc, markdown, or policy rules describing persistence, or ephemeral in-memory/stateless runtime logic with no durable storage.",
                    ),
                ],
            ),
        ),
    ])
}

/// Builds the `t=pr` comment triage question (`pr_comment_disposition`).
pub fn build_pr_triage_questions() -> BTreeMap<String, JevQuestion> {
    BTreeMap::from([(
        "pr_comment_disposition".to_owned(),
        choice_question(
            "Classify the incoming pull request review comment to determine whether automated babysit should dispatch a fix, escalate to a human, ignore a non-blocking nit, or treat it as resolved.",
            &[
                (
                    "actionable_fix",
                    "Comment identifies a concrete bug, correctness gap, missing test, security issue, or required code change that a builder should fix.",
                ),
                (
                    "needs_human_answer",
                    "Comment asks a product, architectural, or design question requiring human judgment or clarification before editing code.",
                ),
                (
                    "non_blocking_nit",
                    "Comment is purely stylistic, praise, an optional future suggestion, or explicitly marked non-blocking/nit.",
                ),
                (
                    "resolved",
                    "Comment confirms the issue is already addressed, acknowledged as fixed, or closed without further action.",
                ),
            ],
        ),
    )])
}

/// Applies confidence gating to a single Jev answer against `threshold` and `fallback_used`.
pub fn gate_answer(
    answer: Option<&JevAnswer>,
    threshold: f64,
    fallback_used: bool,
) -> JevGatedDecision {
    let Some(ans) = answer else {
        return JevGatedDecision::Advisory {
            choice: None,
            confidence: 0.0,
            fallback: true,
        };
    };

    if fallback_used {
        return JevGatedDecision::Advisory {
            choice: Some(ans.choice.clone()),
            confidence: ans.confidence,
            fallback: true,
        };
    }

    let confidence_valid = ans.confidence.is_finite() && (0.0..=1.0).contains(&ans.confidence);
    let threshold_valid = threshold.is_finite() && (0.0..=1.0).contains(&threshold);
    let trimmed = ans.choice.trim();
    if !confidence_valid || !threshold_valid || trimmed.is_empty() {
        return JevGatedDecision::Advisory {
            choice: (!trimmed.is_empty()).then(|| ans.choice.clone()),
            confidence: if confidence_valid {
                ans.confidence
            } else {
                0.0
            },
            fallback: false,
        };
    }

    if ans.confidence >= threshold {
        JevGatedDecision::Locked {
            choice: ans.choice.clone(),
            confidence: ans.confidence,
        }
    } else {
        JevGatedDecision::Advisory {
            choice: Some(ans.choice.clone()),
            confidence: ans.confidence,
            fallback: false,
        }
    }
}

fn locked_choice<'a>(gated: &'a BTreeMap<String, JevGatedDecision>, key: &str) -> Option<&'a str> {
    match gated.get(key) {
        Some(JevGatedDecision::Locked { choice, .. }) => Some(choice.as_str()),
        _ => None,
    }
}

fn resolve_bool_field(
    override_val: Option<bool>,
    jev_locked: Option<&str>,
) -> (bool, DecisionSource) {
    if let Some(val) = override_val {
        (val, DecisionSource::ExplicitOverride)
    } else if let Some(choice) = jev_locked {
        match choice {
            "yes" => (true, DecisionSource::JevLocked),
            "no" => (false, DecisionSource::JevLocked),
            _ => (false, DecisionSource::DeterministicDefault),
        }
    } else {
        (false, DecisionSource::DeterministicDefault)
    }
}

fn resolve_workflow_mode(
    override_mode: Option<WorkflowMode>,
    jev_locked: Option<&str>,
) -> (WorkflowMode, DecisionSource) {
    if let Some(mode) = override_mode {
        (mode, DecisionSource::ExplicitOverride)
    } else if let Some(choice) = jev_locked {
        match choice {
            "quick_fix" => (WorkflowMode::QuickFix, DecisionSource::JevLocked),
            "design_iteration" => (WorkflowMode::DesignIteration, DecisionSource::JevLocked),
            "standard" | "formal" => (WorkflowMode::Standard, DecisionSource::JevLocked),
            _ => (WorkflowMode::Standard, DecisionSource::DeterministicDefault),
        }
    } else {
        (WorkflowMode::Standard, DecisionSource::DeterministicDefault)
    }
}

fn resolve_review_gate(
    override_council: Option<bool>,
    jev_locked: Option<&str>,
) -> (ReviewGateMode, DecisionSource) {
    if let Some(council) = override_council {
        let mode = if council {
            ReviewGateMode::TwoJudgeCouncil
        } else {
            ReviewGateMode::SingleCrossFamilyReviewer
        };
        (mode, DecisionSource::ExplicitOverride)
    } else if let Some(choice) = jev_locked {
        match choice {
            "two_judge_council" => (ReviewGateMode::TwoJudgeCouncil, DecisionSource::JevLocked),
            "single_cross_family_reviewer" => (
                ReviewGateMode::SingleCrossFamilyReviewer,
                DecisionSource::JevLocked,
            ),
            _ => (
                ReviewGateMode::SingleCrossFamilyReviewer,
                DecisionSource::DeterministicDefault,
            ),
        }
    } else {
        (
            ReviewGateMode::SingleCrossFamilyReviewer,
            DecisionSource::DeterministicDefault,
        )
    }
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
    let effective_fallback =
        overrides.no_jev || !policy.enabled || receipt.is_none_or(|r| r.fallback_used);

    let mut gated = BTreeMap::new();
    for &(key, _, _) in LAUNCH_QUESTION_SPECS {
        let answer = receipt.and_then(|r| r.answers.get(key));
        gated.insert(
            key.to_owned(),
            gate_answer(answer, policy.confidence_threshold, effective_fallback),
        );
    }

    let (workflow_mode, workflow_mode_source) = resolve_workflow_mode(
        overrides.workflow_mode,
        locked_choice(&gated, "workflow_mode"),
    );

    let jev_wants_formal = locked_choice(&gated, "needs_formal") == Some("yes")
        || locked_choice(&gated, "workflow_mode") == Some("formal");

    let (proof_tier, proof_tier_source) = if let Some(tier) = overrides.proof_tier {
        (tier, DecisionSource::ExplicitOverride)
    } else if diff_triggers.formal_files_changed {
        (ProofTier::Formal, DecisionSource::DeterministicDiffTrigger)
    } else if jev_wants_formal {
        (ProofTier::Formal, DecisionSource::JevLocked)
    } else {
        (ProofTier::Standard, DecisionSource::DeterministicDefault)
    };

    let (needs_formal, needs_formal_source) = if diff_triggers.formal_files_changed {
        (true, DecisionSource::DeterministicDiffTrigger)
    } else if let Some(tier) = overrides.proof_tier {
        (tier == ProofTier::Formal, DecisionSource::ExplicitOverride)
    } else if jev_wants_formal {
        (true, DecisionSource::JevLocked)
    } else {
        (false, DecisionSource::DeterministicDefault)
    };

    let (needs_benchmark, needs_benchmark_source) = if diff_triggers.bench_files_changed {
        (true, DecisionSource::DeterministicDiffTrigger)
    } else {
        resolve_bool_field(
            overrides.benchmark,
            locked_choice(&gated, "needs_benchmark"),
        )
    };

    let (review_gate, review_gate_source) =
        resolve_review_gate(overrides.council, locked_choice(&gated, "review_gate"));

    let (needs_scouts, needs_scouts_source) = resolve_bool_field(
        overrides.needs_scouts,
        locked_choice(&gated, "needs_scouts"),
    );
    let (needs_visual_critic, needs_visual_critic_source) = resolve_bool_field(
        overrides.needs_visual_critic,
        locked_choice(&gated, "needs_visual_critic"),
    );
    let (needs_verify_pack_extension, needs_verify_pack_extension_source) = resolve_bool_field(
        overrides.needs_verify_pack_extension,
        locked_choice(&gated, "needs_verify_pack_extension"),
    );
    let (needs_exploratory_qa, needs_exploratory_qa_source) = resolve_bool_field(
        overrides.needs_exploratory_qa,
        locked_choice(&gated, "needs_exploratory_qa"),
    );

    let (multi_ticket_batch, multi_ticket_batch_source) =
        match locked_choice(&gated, "ticket_shape") {
            Some("multi_ticket_batch") => (true, DecisionSource::JevLocked),
            Some("single_builder") => (false, DecisionSource::JevLocked),
            _ => (false, DecisionSource::DeterministicDefault),
        };

    ResolvedLaunchPlan {
        workflow_mode,
        workflow_mode_source,
        proof_tier,
        proof_tier_source,
        needs_formal,
        needs_formal_source,
        needs_benchmark,
        needs_benchmark_source,
        review_gate,
        review_gate_source,
        needs_scouts,
        needs_scouts_source,
        needs_visual_critic,
        needs_visual_critic_source,
        needs_verify_pack_extension,
        needs_verify_pack_extension_source,
        needs_exploratory_qa,
        needs_exploratory_qa_source,
        multi_ticket_batch,
        multi_ticket_batch_source,
        gated,
    }
}

/// Resolves a `t=pr` PR review comment disposition from a Jev receipt.
/// Returns `(Some(disposition), Locked)` only when enabled, non-fallback, confidence meets
/// threshold, and the choice is a valid [`PrCommentDisposition`]; otherwise `(None, Advisory)`.
pub fn resolve_pr_comment_disposition(
    receipt: Option<&JevDecisionReceipt>,
    policy: &JevPolicy,
) -> (Option<PrCommentDisposition>, JevGatedDecision) {
    let fallback = !policy.enabled || receipt.is_none_or(|r| r.fallback_used);
    let answer = receipt.and_then(|r| r.answers.get("pr_comment_disposition"));
    let gated = gate_answer(answer, policy.confidence_threshold, fallback);
    match &gated {
        JevGatedDecision::Locked { choice, confidence } => {
            if let Some(disp) = PrCommentDisposition::parse(choice) {
                (Some(disp), gated)
            } else {
                (
                    None,
                    JevGatedDecision::Advisory {
                        choice: Some(choice.clone()),
                        confidence: *confidence,
                        fallback: false,
                    },
                )
            }
        }
        JevGatedDecision::Advisory { .. } => (None, gated),
    }
}

/// Builds a compact status summary of persisted Jev receipts (and optional resolved launch plan)
/// for `plan.json` and `verify{action:"status"}`.
pub fn summarize_jev_receipts(
    receipts: &[JevDecisionReceipt],
    threshold: f64,
    launch_plan: Option<ResolvedLaunchPlan>,
) -> JevStatusSummary {
    let summaries = receipts
        .iter()
        .map(|r| {
            let decisions = r
                .answers
                .iter()
                .map(|(k, ans)| {
                    (
                        k.clone(),
                        gate_answer(Some(ans), threshold, r.fallback_used),
                    )
                })
                .collect();
            JevReceiptSummary {
                id: r.id.clone(),
                model: r.model.clone(),
                phase: r.phase,
                latency_ms: r.latency_ms,
                cost_usd: r.cost_usd,
                fallback_used: r.fallback_used,
                fallback_reason: r.fallback_reason.clone(),
                decisions,
            }
        })
        .collect();
    JevStatusSummary {
        receipts: summaries,
        launch_plan,
    }
}

/// Redacts all known secret values and strips raw `.swarm/` paths from report Markdown.
pub(crate) fn sanitize_report_markdown(text: &str, secrets: &[String]) -> String {
    let refs: Vec<&str> = secrets.iter().map(String::as_str).collect();
    let redacted = crate::core::secrets::redact_text_with_secrets(text, &refs);
    strip_dot_swarm_paths(&redacted)
}

fn is_path_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'/' | b'\\' | b'.' | b'_' | b'-' | b':' | b'~' | b'@')
}

fn strip_dot_swarm_paths(text: &str) -> String {
    let mut current = text.to_owned();
    loop {
        let lower = current.to_ascii_lowercase();
        let needle_pos = lower
            .find(".swarm/")
            .into_iter()
            .chain(lower.find(".swarm\\"))
            .min();
        let Some(pos) = needle_pos else {
            break;
        };
        let bytes = current.as_bytes();
        let mut start = pos;
        while start > 0 && is_path_char(bytes[start - 1]) {
            start -= 1;
        }
        let mut end = pos + ".swarm/".len();
        while end < bytes.len() && is_path_char(bytes[end]) {
            end += 1;
        }
        while end > pos + ".swarm/".len() && matches!(bytes[end - 1], b'.' | b':') {
            end -= 1;
        }
        current.replace_range(start..end, "[internal]");
    }
    current
}

fn jev_phase_label(phase: JevPhase) -> &'static str {
    match phase {
        JevPhase::Launch => "`t=0` (launch)",
        JevPhase::Spec => "`t=spec` (spec)",
        JevPhase::PrTriage => "`t=pr` (pr_triage)",
    }
}

fn collect_explicit_override_fields(plan: &ResolvedLaunchPlan) -> Vec<&'static str> {
    let checks: [(&'static str, DecisionSource); 10] = [
        ("workflow_mode", plan.workflow_mode_source),
        ("proof_tier", plan.proof_tier_source),
        ("needs_formal", plan.needs_formal_source),
        ("needs_benchmark", plan.needs_benchmark_source),
        ("review_gate", plan.review_gate_source),
        ("needs_scouts", plan.needs_scouts_source),
        ("needs_visual_critic", plan.needs_visual_critic_source),
        (
            "needs_verify_pack_extension",
            plan.needs_verify_pack_extension_source,
        ),
        ("needs_exploratory_qa", plan.needs_exploratory_qa_source),
        ("multi_ticket_batch", plan.multi_ticket_batch_source),
    ];
    checks
        .into_iter()
        .filter_map(|(name, src)| (src == DecisionSource::ExplicitOverride).then_some(name))
        .collect()
}

/// Formats a compact Markdown Jev routing & classifier summary for `#main [done]` and
/// auto-opened PR bodies, redacting any secrets and omitting raw `.swarm/` paths.
pub fn format_jev_pr_summary(summary: &JevStatusSummary, secrets: &[String]) -> String {
    if summary.receipts.is_empty() && summary.launch_plan.is_none() {
        return String::new();
    }

    let mut out = String::new();
    let _ = writeln!(out, "### Jev Routing & Classifier Summary\n");

    let total_latency: u64 = summary.receipts.iter().map(|r| r.latency_ms).sum();
    let total_cost: f64 = summary.receipts.iter().map(|r| r.cost_usd).sum();
    let _ = writeln!(
        out,
        "- **Receipts:** {} · **Total Latency:** {}ms · **Total Cost:** ${:.5}",
        summary.receipts.len(),
        total_latency,
        total_cost
    );

    if let Some(ref plan) = summary.launch_plan {
        let overrides = collect_explicit_override_fields(plan);
        if !overrides.is_empty() {
            let _ = writeln!(
                out,
                "- **Explicit Overrides:** {}",
                overrides
                    .iter()
                    .map(|f| format!("`{f}`"))
                    .collect::<Vec<_>>()
                    .join(", ")
            );
        }
    }

    if !summary.receipts.is_empty() {
        let _ = writeln!(
            out,
            "\n| Phase | Status | Decisions | Latency | Cost |\n| --- | --- | --- | ---: | ---: |"
        );
        for receipt in &summary.receipts {
            let mut locked = 0usize;
            let mut advisory = 0usize;
            for dec in receipt.decisions.values() {
                match dec {
                    JevGatedDecision::Locked { .. } => locked += 1,
                    JevGatedDecision::Advisory { .. } => advisory += 1,
                }
            }
            let status = if receipt.fallback_used {
                "Fallback"
            } else {
                "OK"
            };
            let detail = if receipt.fallback_used {
                match receipt.fallback_reason.as_deref() {
                    Some(reason) if !reason.trim().is_empty() => {
                        let clean = reason.replace('|', "/").replace('\n', " ");
                        format!("fallback ({clean})")
                    }
                    _ => "fallback".to_owned(),
                }
            } else {
                format!("{locked} locked, {advisory} advisory")
            };
            let _ = writeln!(
                out,
                "| {} | {} | {} | {}ms | ${:.5} |",
                jev_phase_label(receipt.phase),
                status,
                detail,
                receipt.latency_ms,
                receipt.cost_usd
            );
        }
    }

    sanitize_report_markdown(out.trim_end(), secrets)
}
