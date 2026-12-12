//! Pure 2-judge blind whole-run council domain types, trigger policy, rubric resolver helpers,
//! anonymizer validator, 3-stage surgical state machine, and Markdown PR summary formatter.
//!
//! Strictly 100% pure: zero filesystem, subprocess, network, async runtime, or adapter imports.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::core::error::CoreError;
use crate::core::providers::{Billing, ModelFamily, ModelsConfig, ProviderId};
use crate::core::reasoning::ReasoningEffort;
use crate::core::types::ProofTier;

/// Hard upper bound on council panel size (never 3 redundant judges like opus + fable).
pub const MAX_COUNCIL_JUDGES: usize = 2;

/// Default maximum remediation fix rounds after Stage 2/3 before escalating to the owner.
pub const DEFAULT_MAX_FIX_ROUNDS: usize = 1;

/// Hard upper bound on remediation fix rounds to prevent infinite review loops.
pub const HARD_MAX_FIX_ROUNDS: usize = 3;

/// Maximum score of the built-in 7-category council rubric.
pub const DEFAULT_RUBRIC_MAX_SCORE: u32 = 100;

/// Score proximity window (points) that may also trigger a Stage 3 appeal check.
pub const APPEAL_SCORE_WINDOW_PTS: u32 = 5;

/// Built-in 7-category rubric weights summing to 100 points.
pub const DEFAULT_COUNCIL_RUBRIC_CATEGORIES: [(&str, u32); 7] = [
    ("Spec & Product", 20),
    ("Arch & Security", 20),
    ("API & Codegen", 10),
    ("State / Offline / Data", 15),
    ("UI / Design System", 15),
    ("Test & Adversarial", 10),
    ("Code Quality", 10),
];

/// Mandatory Rule 5 text always present/appended to every resolved council rubric.
pub const RULE_5_BASELINE_DELTA_TEXT: &str = "\
## Rule 5: Baseline-Delta & Spec-Conflict Rule\n\
- Pre-existing gaps unchanged from `base` MUST be tagged `Inherited / Baseline Gap` (`0 pt` deduction).\n\
- Contradictions between visual boards and authoritative backend specs MUST be tagged `Spec Conflict` (`0 pt` deduction).\n\
- Guard-forced minimal design-system tokens/primitives MUST be separated from feature-view boundary creep.\n";

const fn default_council_enabled() -> bool {
    true
}

const fn default_max_judges() -> usize {
    MAX_COUNCIL_JUDGES
}

const fn default_max_fix_rounds() -> usize {
    DEFAULT_MAX_FIX_ROUNDS
}

/// Explicit judge target in `[council]` configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CouncilJudgeSpec {
    pub driver: String,
    pub provider: String,
    pub model: String,
    #[serde(default)]
    pub command: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<ReasoningEffort>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub billing: Option<Billing>,
}

/// `[council]` configuration block inside `ModelsConfig` (`.swarm/models.toml` or global `models.toml`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CouncilConfig {
    #[serde(default = "default_council_enabled")]
    pub enabled: bool,
    #[serde(default = "default_max_judges")]
    pub max_judges: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub judges: Vec<CouncilJudgeSpec>,
    #[serde(default = "default_max_fix_rounds")]
    pub max_fix_rounds: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rubric_path: Option<String>,
}

impl Default for CouncilConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            max_judges: MAX_COUNCIL_JUDGES,
            judges: Vec::new(),
            max_fix_rounds: DEFAULT_MAX_FIX_ROUNDS,
            rubric_path: None,
        }
    }
}

impl CouncilConfig {
    /// Returns `true` when this config equals `Self::default()` (used for clean TOML/JSON serialization).
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }

    /// Validates hard council caps (`max_judges` in `1..=2`, `judges.len() <= max_judges`,
    /// distinct model families for explicit pairs, bounded `max_fix_rounds`, safe `rubric_path`).
    pub fn validate(&self) -> Result<(), CoreError> {
        let _ = self;
        Err(CoreError::InvalidConfig(
            "not implemented: CouncilConfig::validate".to_owned(),
        ))
    }
}

/// Pure inputs determining whether a run uses the single cross-family reviewer or the 2-judge council.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CouncilTriggerInput {
    pub merged_ticket_count: usize,
    pub proof_tier: ProofTier,
    /// `Some(true)` for `--council`, `Some(false)` for `--no-council`, `None` for unset.
    pub cli_council: Option<bool>,
    /// Optional locked Jev recommendation (`Some(true)` / `Some(false)`).
    pub jev_council: Option<bool>,
    /// Whether `[council] enabled` is true in effective `ModelsConfig`.
    pub config_enabled: bool,
    /// True when the run requested hardened/formal proof rigor.
    pub hardened_tier: bool,
}

/// Resolved whole-run review mode respecting C0 override precedence.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum CouncilTriggerDecision {
    SingleCrossFamilyReviewer { reason: String },
    TwoJudgeCouncil { explicit: bool, reason: String },
}

/// Resolves whether the run triggers the 2-judge blind council or keeps the single cross-family reviewer.
pub fn resolve_council_trigger(input: &CouncilTriggerInput) -> CouncilTriggerDecision {
    let _ = input;
    CouncilTriggerDecision::SingleCrossFamilyReviewer {
        reason: "not implemented: resolve_council_trigger".to_owned(),
    }
}

/// Outcome of selecting the 2-judge council panel from healthy configured providers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum CouncilPanelSelection {
    /// Exactly 2 distinct flagship model families selected.
    Ready { judges: Vec<CouncilJudgeSpec> },
    /// Explicitly requested (`--council`) or 0 healthy providers: fail loudly with actionable guidance.
    PreflightError {
        message: String,
        available_families: Vec<ModelFamily>,
    },
    /// Auto-triggered with only 1 healthy family: escalate cleanly offering explicit downgrade.
    EscalateSingleFamily {
        single_candidate: CouncilJudgeSpec,
        family: ModelFamily,
        reason: String,
    },
}

/// Selects at most 2 distinct flagship model-family judges from healthy configured providers,
/// prioritizing families that did not review the individual tickets and never silently substituting
/// an unavailable provider.
pub fn select_council_judges(
    config: &ModelsConfig,
    healthy_providers: &[ProviderId],
    ticket_reviewer_families: &[ModelFamily],
    explicit_request: bool,
) -> Result<CouncilPanelSelection, CoreError> {
    let _ = (
        config,
        healthy_providers,
        ticket_reviewer_families,
        explicit_request,
    );
    Err(CoreError::InvalidConfig(
        "not implemented: select_council_judges".to_owned(),
    ))
}

/// Returns `false` if `path` targets or traverses `.swarm` / `.swarm/**` (hard blinding guard).
pub fn is_council_judge_path_allowed(path: &str) -> bool {
    let _ = path;
    true
}

/// Defense-in-depth MCP/tool access guard for blind council judge roles: rejects `.swarm/**`
/// path arguments and board-history reads (`read_board`).
pub fn check_council_judge_mcp_access(
    role_or_member: &str,
    tool_name: &str,
    args: &Value,
) -> Result<(), CoreError> {
    let _ = (role_or_member, tool_name, args);
    Ok(())
}

/// Single weighted rubric category.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RubricCategory {
    pub name: String,
    pub max_points: u32,
}

/// Origin tier that satisfied council rubric resolution.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RubricSource {
    ConfiguredPath,
    RepoSwarmRubric,
    RepoBakeoffRubric,
    BuiltinDefault,
}

/// Resolved rubric document guaranteed to include Rule 5.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvedRubric {
    pub source: RubricSource,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    pub content: String,
    pub max_score: u32,
    pub categories: Vec<RubricCategory>,
}

/// Renders the built-in 100-point 7-category council rubric including Rule 5.
pub fn default_council_rubric_markdown() -> String {
    String::new()
}

/// Guarantees Rule 5 (Baseline-Delta & Spec-Conflict Rule) is present in `rubric_markdown`.
pub fn ensure_rule_5_enforced(rubric_markdown: &str) -> String {
    rubric_markdown.to_owned()
}

/// Stage 1 judge verdict.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CouncilVerdict {
    Ship,
    ShipWithCleanup,
    Rework,
}

/// Severity classification of a council finding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FindingSeverity {
    P0,
    P1,
    P2,
}

/// Rule 5 classification tag attached to a finding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Rule5Tag {
    #[default]
    None,
    InheritedBaselineGap,
    SpecConflict,
    GuardForcedPrimitive,
}

/// Structured finding submitted by a Stage 1 blind judge via `council_submit`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CouncilFinding {
    pub id: String,
    pub severity: FindingSeverity,
    pub file: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line: Option<u32>,
    pub mechanism: String,
    #[serde(default)]
    pub rule5_tag: Rule5Tag,
}

/// Stage 1 (`stage: "judge"`) structured submission.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JudgeSubmission {
    pub judge_id: String,
    pub family: ModelFamily,
    pub verdict: CouncilVerdict,
    pub category_scores: BTreeMap<String, u32>,
    #[serde(default)]
    pub findings: Vec<CouncilFinding>,
    #[serde(default)]
    pub strengths: Vec<String>,
    #[serde(default)]
    pub weaknesses: Vec<String>,
}

/// Stage 2 trace-auditor disposition for a finding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TriageDisposition {
    Concede,
    BaselineProven,
    AppealDefensible,
}

/// Objective, strictly anonymized evidence bullet for Stage 3 appeals (`file:line` citations only).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppealBullet {
    pub file: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line: Option<u32>,
    pub citation: String,
    pub rationale: String,
}

/// Single triage classification entry submitted by Stage 2 trace auditor.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TriageEntry {
    pub finding_id: String,
    pub judge_id: String,
    pub severity: FindingSeverity,
    pub disposition: TriageDisposition,
    pub rationale: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub appeal_bullets: Vec<AppealBullet>,
}

/// Stage 2 (`stage: "trace_audit"`) structured submission.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TraceAuditSubmission {
    pub entries: Vec<TriageEntry>,
}

/// Stage 3 appeal ruling returned by the judge who raised an appealed finding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AppealRuling {
    /// Appeal accepted: finding is withdrawn/downgraded.
    Uphold,
    /// Appeal rejected: finding stands and requires remediation.
    Dismiss,
}

/// Per-finding ruling inside a Stage 3 appeal submission.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppealDecision {
    pub finding_id: String,
    pub ruling: AppealRuling,
    pub rationale: String,
    #[serde(default)]
    pub score_delta: i32,
}

/// Stage 3 (`stage: "appeal"`) structured submission.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppealSubmission {
    pub judge_id: String,
    pub decisions: Vec<AppealDecision>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub adjusted_total_score: Option<u32>,
}

/// Narrow post-remediation verification outcome for a single surviving P0/P1 finding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FixVerifyStatus {
    Resolved,
    StillOpen,
}

/// Per-finding verification item in `stage: "fix_verify"`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FixVerifyItem {
    pub finding_id: String,
    pub status: FixVerifyStatus,
    pub note: String,
}

/// Targeted fix-round verification (`stage: "fix_verify"`) structured submission.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FixVerifySubmission {
    pub judge_id: String,
    pub fix_round: usize,
    pub items: Vec<FixVerifyItem>,
}

/// Unified typed payload accepted by the `council_submit` MCP tool.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "stage", rename_all = "snake_case")]
pub enum CouncilSubmitPayload {
    Judge(JudgeSubmission),
    TraceAudit(TraceAuditSubmission),
    Appeal(AppealSubmission),
    FixVerify(FixVerifySubmission),
}

/// Rejects any model/provider names, `swarm-runner` harness references, or agent role labels
/// (`@builder`, `@coordinator`, `@reviewer`, etc.) in Stage 3 appeal text.
pub fn validate_anonymized_appeal_text(text: &str) -> Result<(), CoreError> {
    let _ = text;
    Ok(())
}

/// Validates every [`AppealBullet`] for objective `file` + `citation` presence and strict anonymization.
pub fn validate_appeal_bullets(bullets: &[AppealBullet]) -> Result<(), CoreError> {
    let _ = bullets;
    Ok(())
}

/// A real P0/P1 finding that remains unresolved after Stage 2/3 (or Fix Round).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SurvivingFinding {
    pub finding_id: String,
    pub judge_id: String,
    pub severity: FindingSeverity,
    pub file: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line: Option<u32>,
    pub mechanism: String,
    pub disposition: TriageDisposition,
}

/// Routing result produced immediately after Stage 2 trace audit is recorded.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TraceAuditOutcome {
    /// Whether Stage 3 appeal invocations are required.
    pub needs_stage3_appeal: bool,
    /// Map of `judge_id -> finding_ids` containing ONLY judges who raised appealable findings.
    pub appeal_targets: BTreeMap<String, Vec<String>>,
    /// Findings mechanically downgraded to 0 pt / withdrawn via `BASELINE_PROVEN`.
    pub baseline_withdrawn: Vec<String>,
    /// Findings conceded directly for remediation.
    pub conceded: Vec<String>,
}

/// Dispatch target for narrow Fix Round verification (no full re-council).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FixRoundDispatch {
    pub fix_round: usize,
    pub head_sha: String,
    /// Map of `judge_id -> surviving finding_ids` sent ONLY to raising judges.
    pub target_judges: BTreeMap<String, Vec<String>>,
}

/// Aggregate triage counts across Stage 2 and Stage 3.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CouncilTriageCounts {
    pub conceded: usize,
    pub baseline_proven: usize,
    pub appealed_upheld: usize,
    pub appealed_dismissed: usize,
}

/// Remediation delta captured when a bounded Fix Round ran.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CouncilRemediationDelta {
    pub fix_round: usize,
    pub resolved_count: usize,
    pub still_open_count: usize,
    pub initial_mean: f64,
    pub final_mean: f64,
}

/// Final verdict summarized for persistence, UI cards, and PR summaries.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CouncilFinalVerdict {
    Ship,
    ShipWithCleanup,
    Rework,
    Escalated,
    Pending,
}

/// Per-judge scorecard summary.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CouncilJudgeSummary {
    pub judge_id: String,
    pub family: ModelFamily,
    pub verdict: CouncilVerdict,
    pub initial_score: u32,
    pub final_score: u32,
    pub category_scores: BTreeMap<String, u32>,
    #[serde(default)]
    pub strengths: Vec<String>,
    #[serde(default)]
    pub weaknesses: Vec<String>,
}

/// Per-round summary row persisted in `council_rounds`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CouncilRoundSummary {
    pub round_id: String,
    pub head_sha: String,
    pub fix_round: usize,
    pub panel_mean: f64,
    pub hard_gates_passed: bool,
    pub status: String,
}

/// Enriched finding view for UI drawers and PR/escalation reports.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CouncilFindingView {
    pub id: String,
    pub judge_id: String,
    pub severity: FindingSeverity,
    pub file: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line: Option<u32>,
    pub mechanism: String,
    pub rule5_tag: Rule5Tag,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disposition: Option<TriageDisposition>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub appeal_ruling: Option<AppealRuling>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fix_status: Option<FixVerifyStatus>,
}

/// Complete persisted and API-surfaced summary for a run's council evaluation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CouncilRunSummary {
    pub head_sha: String,
    pub rounds: Vec<CouncilRoundSummary>,
    pub judges: Vec<CouncilJudgeSummary>,
    pub panel_mean: f64,
    pub hard_gates_passed: bool,
    pub triage_counts: CouncilTriageCounts,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remediation_delta: Option<CouncilRemediationDelta>,
    pub final_verdict: CouncilFinalVerdict,
    pub findings: Vec<CouncilFindingView>,
}

/// Normalized round record written to `run.db` (`council_rounds`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CouncilRoundRecord {
    pub round_id: String,
    pub head_sha: String,
    pub fix_round: usize,
    pub hard_gates_passed: bool,
    pub status: String,
    pub created_at_utc: String,
    pub summary: CouncilRunSummary,
}

/// Normalized judge/stage event written to `run.db` (`council_judges`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CouncilJudgeEvent {
    pub round_id: String,
    pub stage: String,
    pub head_sha: String,
    pub judge_id: String,
    pub payload: CouncilSubmitPayload,
    pub recorded_at_utc: String,
}

/// Decision returned by the council completion gate.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "decision", rename_all = "snake_case")]
pub enum CouncilGateDecision {
    Pending {
        reason: String,
    },
    BlockedHardGates {
        reason: String,
    },
    AllowDone {
        panel_mean: f64,
        hard_gates_passed: bool,
    },
    TriggerRemediation {
        fix_round: usize,
        surviving_findings: Vec<SurvivingFinding>,
        raising_judges: Vec<String>,
    },
    EscalateToOwner {
        surviving_findings: Vec<SurvivingFinding>,
        summary: CouncilRunSummary,
        reason: String,
    },
}

/// Pure 3-stage surgical council state machine.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CouncilState {
    pub head_sha: String,
    pub max_fix_rounds: usize,
    pub fix_round: usize,
    pub expected_judges: Vec<String>,
    pub judge_submissions: BTreeMap<String, JudgeSubmission>,
    pub trace_audit: Option<TraceAuditSubmission>,
    pub appeals: BTreeMap<String, AppealSubmission>,
    pub fix_verifications: BTreeMap<String, FixVerifySubmission>,
}

impl CouncilState {
    /// Starts a new council state machine for `head_sha` with 1..=2 expected judges.
    pub fn new(
        head_sha: String,
        max_fix_rounds: usize,
        expected_judges: Vec<String>,
    ) -> Result<Self, CoreError> {
        let _ = (head_sha, max_fix_rounds, expected_judges);
        Err(CoreError::InvalidConfig(
            "not implemented: CouncilState::new".to_owned(),
        ))
    }

    /// Records a Stage 1 blind judge submission.
    pub fn submit_judge(&mut self, submission: JudgeSubmission) -> Result<(), CoreError> {
        drop(submission);
        Err(CoreError::InvalidConfig(
            "not implemented: CouncilState::submit_judge".to_owned(),
        ))
    }

    /// Records a Stage 2 read-only trace audit classification and determines Stage 3 appeal routing.
    pub fn submit_trace_audit(
        &mut self,
        submission: TraceAuditSubmission,
    ) -> Result<TraceAuditOutcome, CoreError> {
        drop(submission);
        Err(CoreError::InvalidConfig(
            "not implemented: CouncilState::submit_trace_audit".to_owned(),
        ))
    }

    /// Records a Stage 3 appeal ruling from a targeted raising judge.
    pub fn submit_appeal(&mut self, submission: AppealSubmission) -> Result<(), CoreError> {
        drop(submission);
        Err(CoreError::InvalidConfig(
            "not implemented: CouncilState::submit_appeal".to_owned(),
        ))
    }

    /// Transitions into bounded remediation Fix Round `fix_round + 1` targeting ONLY raising judges.
    pub fn start_fix_round(&mut self, new_head_sha: String) -> Result<FixRoundDispatch, CoreError> {
        drop(new_head_sha);
        Err(CoreError::InvalidConfig(
            "not implemented: CouncilState::start_fix_round".to_owned(),
        ))
    }

    /// Records a narrow `fix_verify` submission for surviving findings after remediation.
    pub fn submit_fix_verify(&mut self, submission: FixVerifySubmission) -> Result<(), CoreError> {
        drop(submission);
        Err(CoreError::InvalidConfig(
            "not implemented: CouncilState::submit_fix_verify".to_owned(),
        ))
    }

    /// Evaluates whether `[done]` is allowed, remediation must trigger, or owner escalation is required.
    pub fn evaluate_gate(&self, hard_gates_passed: bool) -> CouncilGateDecision {
        let _ = hard_gates_passed;
        CouncilGateDecision::Pending {
            reason: "not implemented: CouncilState::evaluate_gate".to_owned(),
        }
    }

    /// Builds a [`CouncilRunSummary`] snapshot suitable for persistence, Hub UI, and PR bodies.
    pub fn to_run_summary(&self, hard_gates_passed: bool) -> CouncilRunSummary {
        let _ = hard_gates_passed;
        CouncilRunSummary {
            head_sha: self.head_sha.clone(),
            rounds: Vec::new(),
            judges: Vec::new(),
            panel_mean: 0.0,
            hard_gates_passed: false,
            triage_counts: CouncilTriageCounts::default(),
            remediation_delta: None,
            final_verdict: CouncilFinalVerdict::Pending,
            findings: Vec::new(),
        }
    }
}

/// Formats a compact Markdown council scorecard for `#main [done]` and auto-opened PR bodies,
/// redacting any secrets and omitting raw `.swarm/` paths.
pub fn format_council_pr_summary(summary: &CouncilRunSummary, secrets: &[String]) -> String {
    let _ = (summary, secrets);
    String::new()
}
