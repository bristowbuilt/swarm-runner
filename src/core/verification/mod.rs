//! Unified Verification v2 ledger (`ProofRecord`) and pure orthogonal obligation engine.
//!
//! Strictly 100% pure: zero filesystem, subprocess, network, async runtime, or adapter imports.

mod ledger_queries;
mod legacy;
mod obligations;
mod surface_evals;

use serde::{Deserialize, Serialize};

use crate::core::benchmark::BenchmarkRun;
use crate::core::check_mode::CheckMode;
use crate::core::error::CoreError;
use crate::core::formal::FormalCheckRun;
use crate::core::pdd::PddSpec;
use crate::core::types::{MemberName, ProofTier, RoleId, WorkflowMode};
use crate::core::verify_pack::VerificationPackRun;

use ledger_queries::{is_builder_member, matches_head};
use legacy::VerificationLedgerWire;

pub use ledger_queries::{
    approved_commits, is_independent_qa_role, latest_word, standing_whole_run_safety_proofs,
};
pub use obligations::{compute_obligations, evaluate_obligations};

/// Minimum length for an explicit `[done]` completion gate escape-hatch justification.
pub const MIN_GATE_OVERRIDE_LEN: usize = 10;

/// Domain profiles that activate default `@visual-critic` verification when UI files change.
pub const UI_PROFILE_DOMAINS: [&str; 5] =
    ["frontend-ui", "ios", "swiftui", "mobile-ui", "desktop-ui"];

/// Returns `true` when `domain` names one of the UI/mobile/desktop profiles (`frontend-ui`,
/// `ios`, `swiftui`, `mobile-ui`, `desktop-ui`), case-insensitively.
#[must_use]
pub fn is_ui_profile(domain: &str) -> bool {
    let trimmed = domain.trim();
    UI_PROFILE_DOMAINS
        .iter()
        .any(|profile| trimmed.eq_ignore_ascii_case(profile))
}

/// Returns `true` when any configured project domain is a UI profile.
#[must_use]
pub fn has_ui_profile(domains: &[String]) -> bool {
    domains.iter().any(|domain| is_ui_profile(domain))
}

/// Returns `true` when `path` is a UI/screen/view file across web, iOS/SwiftUI, mobile, or
/// desktop projects.
#[must_use]
pub fn is_ui_file(path: &str) -> bool {
    let norm = path.replace('\\', "/");
    let norm = norm.trim().trim_start_matches("./");
    if norm.is_empty() {
        return false;
    }

    let segments: Vec<&str> = norm.split('/').filter(|seg| !seg.is_empty()).collect();
    if segments.is_empty() {
        return false;
    }

    // Apple asset catalogs (e.g. `Resources/Assets.xcassets/Icon.imageset/Contents.json`).
    if segments
        .iter()
        .any(|seg| seg.to_ascii_lowercase().ends_with(".xcassets"))
    {
        return true;
    }

    // Dedicated root `ui/` or `UI/` directory (e.g. `ui/hub/index.html`, `UI/App.swift`).
    if segments.len() > 1 && segments[0].eq_ignore_ascii_case("ui") {
        return true;
    }

    let file_name = segments[segments.len() - 1];
    let Some((stem, ext)) = file_name.rsplit_once('.') else {
        return false;
    };
    if stem.is_empty() {
        return false;
    }
    let ext_low = ext.to_ascii_lowercase();

    if matches!(
        ext_low.as_str(),
        "html"
            | "htm"
            | "css"
            | "scss"
            | "sass"
            | "less"
            | "tsx"
            | "jsx"
            | "vue"
            | "svelte"
            | "astro"
            | "storyboard"
            | "xib"
            | "nib"
            | "xaml"
            | "qml"
    ) {
        return true;
    }

    if ext_low == "swift" {
        let stem_low = stem.to_ascii_lowercase();
        let parent_dirs = &segments[..segments.len() - 1];
        if stem_low.ends_with("test")
            || stem_low.ends_with("tests")
            || parent_dirs
                .iter()
                .any(|dir| dir.eq_ignore_ascii_case("tests"))
        {
            return false;
        }
        let in_ui_dir = parent_dirs.iter().any(|dir| {
            matches!(
                dir.to_ascii_lowercase().as_str(),
                "ui" | "views"
                    | "view"
                    | "screens"
                    | "screen"
                    | "components"
                    | "component"
                    | "widgets"
                    | "widget"
                    | "pages"
                    | "page"
                    | "scenes"
                    | "scene"
                    | "modals"
                    | "sheets"
                    | "swiftui"
                    | "designsystem"
                    | "theme"
                    | "themes"
            )
        });
        let has_ui_stem = stem_low.ends_with("view")
            || stem_low.ends_with("screen")
            || stem_low.ends_with("viewcontroller")
            || stem_low.ends_with("sheet")
            || stem_low.ends_with("modal")
            || stem_low.ends_with("cell")
            || stem_low.ends_with("component")
            || stem_low.ends_with("button")
            || stem_low.ends_with("card")
            || stem_low.ends_with("widget")
            || stem_low.ends_with("scene");
        return in_ui_dir || has_ui_stem;
    }

    false
}

/// Explicit coordinator `@visual-critic` waiver anchored to a specific `HEAD` commit SHA.
///
/// Just like verification proofs and sign-offs, a waiver applies only to the commit it was
/// recorded for; advancing `HEAD` invalidates it (`Stale`) until re-waived or signed off.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VisualWaiver {
    pub reason: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit_sha: Option<String>,
}

/// Validates and trims an explicit coordinator `@visual-critic` waiver reason, rejecting
/// empty or whitespace-only reasons.
///
/// # Errors
/// Returns [`CoreError::InvalidConfig`] when `reason` is empty or contains only whitespace.
pub fn validate_visual_waiver(reason: &str) -> Result<String, CoreError> {
    let trimmed = reason.trim();
    if trimmed.is_empty() {
        return Err(CoreError::InvalidConfig(
            "visual waiver reason must not be empty or whitespace-only".to_owned(),
        ));
    }
    Ok(trimmed.to_owned())
}

/// Orthogonal verification proof kinds recorded in the unified [`VerificationLedger`].
///
/// Designed so Milestone 3 (`Benchmark`) appends cleanly as a single new variant.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProofKind {
    FullCheck,
    SpecTests,
    BlastRadius,
    VerificationPack,
    VisualQa,
    FormalModel,
    MutationCheck,
    ReviewSignOff,
    Benchmark,
}

/// Executed blast-radius safety proof attached to an independent verifier record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SafetyProof {
    pub surface: String,
    pub safety_fact: String,
    pub proof_step: u8,
    pub command: String,
    pub exit_code: i32,
    pub observed: String,
}

/// Validates every safety proof entry (`proof_step` in `1..=4` and required text fields non-empty).
pub fn validate_safety_proofs(proofs: &[SafetyProof]) -> Result<(), CoreError> {
    for (idx, p) in proofs.iter().enumerate() {
        if !(1..=4).contains(&p.proof_step) {
            return Err(CoreError::InvalidConfig(format!(
                "safety_proofs[{idx}].proof_step must be 1..=4 (got {})",
                p.proof_step
            )));
        }
        for (field, val) in [
            ("surface", p.surface.as_str()),
            ("safety_fact", p.safety_fact.as_str()),
            ("command", p.command.as_str()),
            ("observed", p.observed.as_str()),
        ] {
            if val.trim().is_empty() {
                return Err(CoreError::InvalidConfig(format!(
                    "safety_proofs[{idx}].{field} must not be empty"
                )));
            }
        }
    }
    Ok(())
}

/// Returns true when at least one valid Step-4 safety proof exited with code `0`.
pub fn has_passing_step4_proof(proofs: &[SafetyProof]) -> bool {
    proofs.iter().any(is_passing_step4_proof)
}

pub(super) fn is_passing_step4_proof(p: &SafetyProof) -> bool {
    p.proof_step == 4
        && p.exit_code == 0
        && !p.surface.trim().is_empty()
        && !p.safety_fact.trim().is_empty()
        && !p.command.trim().is_empty()
        && !p.observed.trim().is_empty()
}

/// Structured detail payload carried by a [`ProofRecord`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ProofDetail {
    #[default]
    None,
    FullCheck {
        mode: CheckMode,
        clean_commit: bool,
        #[serde(default)]
        on_repo_root: bool,
    },
    SpecTests {
        spec_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target_member: Option<MemberName>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        command: Option<String>,
    },
    MutationCheck {
        spec_id: String,
        kill_rate_pct: u8,
    },
    BlastRadius {
        proofs: Vec<SafetyProof>,
    },
    VerificationPack {
        run: VerificationPackRun,
    },
    VisualQa {
        screenshots: Vec<String>,
    },
    FormalModel {
        run: FormalCheckRun,
    },
    ReviewSignOff {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        builder: Option<MemberName>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ticket: Option<String>,
        #[serde(default)]
        evidence: String,
        #[serde(default)]
        checks_run: Vec<String>,
    },
    Benchmark {
        run: BenchmarkRun,
    },
}

/// Unified verification evidence record anchored to a commit SHA.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProofRecord {
    pub kind: ProofKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit_sha: Option<String>,
    pub runner: MemberName,
    pub runner_role: RoleId,
    pub passed: bool,
    pub summary: String,
    pub recorded_at_utc: String,
    #[serde(default)]
    pub detail: ProofDetail,
}

impl ProofRecord {
    /// Builder name when this record is a [`ProofKind::ReviewSignOff`].
    pub const fn signoff_builder(&self) -> Option<&MemberName> {
        match &self.detail {
            ProofDetail::ReviewSignOff { builder, .. } => builder.as_ref(),
            _ => None,
        }
    }

    /// Ticket id when this record is a [`ProofKind::ReviewSignOff`].
    pub fn signoff_ticket(&self) -> Option<&str> {
        match &self.detail {
            ProofDetail::ReviewSignOff { ticket, .. } => ticket.as_deref(),
            _ => None,
        }
    }

    /// Safety proofs slice when this record is a [`ProofKind::BlastRadius`].
    pub fn safety_proofs(&self) -> &[SafetyProof] {
        match &self.detail {
            ProofDetail::BlastRadius { proofs } => proofs.as_slice(),
            _ => &[],
        }
    }

    /// Verification pack run when this record is a [`ProofKind::VerificationPack`].
    pub const fn verification_pack(&self) -> Option<&VerificationPackRun> {
        match &self.detail {
            ProofDetail::VerificationPack { run } => Some(run),
            _ => None,
        }
    }

    /// Formal model-check run when this record is a [`ProofKind::FormalModel`].
    pub const fn formal_check(&self) -> Option<&FormalCheckRun> {
        match &self.detail {
            ProofDetail::FormalModel { run } => Some(run),
            _ => None,
        }
    }

    /// Benchmark run when this record is a [`ProofKind::Benchmark`].
    pub const fn benchmark_run(&self) -> Option<&BenchmarkRun> {
        match &self.detail {
            ProofDetail::Benchmark { run } => Some(run),
            _ => None,
        }
    }

    /// Spec identifier when this record is [`ProofKind::SpecTests`] or [`ProofKind::MutationCheck`].
    pub fn spec_id(&self) -> Option<&str> {
        match &self.detail {
            ProofDetail::SpecTests { spec_id, .. } | ProofDetail::MutationCheck { spec_id, .. } => {
                Some(spec_id.as_str())
            }
            _ => None,
        }
    }

    /// Screenshot paths when this record is [`ProofKind::VisualQa`].
    pub fn visual_screenshots(&self) -> &[String] {
        match &self.detail {
            ProofDetail::VisualQa { screenshots } => screenshots.as_slice(),
            _ => &[],
        }
    }

    /// Converts a [`ProofKind::ReviewSignOff`] record into a [`QaSignOff`] view.
    pub fn to_qa_signoff(&self, safety_proofs: Vec<SafetyProof>) -> Option<QaSignOff> {
        let ProofDetail::ReviewSignOff {
            builder,
            ticket,
            evidence,
            checks_run,
        } = &self.detail
        else {
            return None;
        };
        Some(QaSignOff {
            verifier: self.runner.clone(),
            role: self.runner_role,
            approved: self.passed,
            summary: self.summary.clone(),
            evidence: evidence.clone(),
            checks_run: checks_run.clone(),
            recorded_at_utc: self.recorded_at_utc.clone(),
            ticket: ticket.clone(),
            builder: builder.clone(),
            commit_sha: self.commit_sha.clone(),
            safety_proofs,
            findings: Vec::new(),
        })
    }
}

/// One structured finding of a review, attached to a sign-off through the `findings` argument of
/// `verify{action:"record_signoff"}` so the builder gets the fix and the regression test to add.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewFinding {
    /// `P0`, `P1` or `P2`, as the reviewer ranks it.
    pub severity: String,
    pub file: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line: Option<u32>,
    pub issue: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub suggested_fix: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub regression_test: Option<String>,
}

/// The non-blocking note `verify{action:"record_signoff"}` returns as `advisory_warning` for a
/// sign-off that says too little: an approval with no evidence, or a rejection with no
/// structured findings. `None` otherwise. It never refuses the sign-off.
pub fn signoff_advisory_warning(
    approved: bool,
    evidence: &str,
    findings: &[ReviewFinding],
) -> Option<String> {
    if approved && evidence.trim().is_empty() {
        Some("recorded, but this approval has no evidence: say in `evidence` what you ran or read to check the work".to_owned())
    } else if !approved && findings.is_empty() {
        Some("recorded, but this rejection has no structured findings: pass `findings` (severity, file, line, issue, suggested_fix, regression_test) so the builder knows what to fix and test".to_owned())
    } else {
        None
    }
}

/// The structured findings of one sign-off, kept beside its [`ProofKind::ReviewSignOff`] record
/// (matched by runner and time) so [`ProofRecord`] keeps its shape.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SignOffFindings {
    pub runner: MemberName,
    pub recorded_at_utc: String,
    pub findings: Vec<ReviewFinding>,
}

/// Independent verifier or QA sign-off summary returned by `record_signoff`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QaSignOff {
    pub verifier: MemberName,
    pub role: RoleId,
    pub approved: bool,
    pub summary: String,
    #[serde(default)]
    pub evidence: String,
    #[serde(default)]
    pub checks_run: Vec<String>,
    pub recorded_at_utc: String,
    /// The signed builder's ticket; `None` with no builder, or for an entry from before tickets.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ticket: Option<String>,
    /// The builder whose branch tip was signed; `None` signs the whole run at the repo's HEAD.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub builder: Option<MemberName>,
    /// The commit the broker read and checked; `None` outside a git repository.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit_sha: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub safety_proofs: Vec<SafetyProof>,
    /// The review's structured findings; empty for a sign-off recorded without any.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub findings: Vec<ReviewFinding>,
}

/// Persisted run-level verification ledger storing uniform [`ProofRecord`] entries.
///
/// Deserializes transparently from both v2 `proofs` JSON and legacy pre-v2 `run.db` ledgers.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "VerificationLedgerWire")]
pub struct VerificationLedger {
    #[serde(default)]
    pub proofs: Vec<ProofRecord>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gate_override_reason: Option<String>,
    /// Merge commits the merge queue made on the repo root's branch.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub queue_merges: Vec<String>,
    /// The structured findings of sign-offs recorded with some.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub signoff_findings: Vec<SignOffFindings>,
}

/// Evaluation status for one verification obligation against `HEAD`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ObligationStatus {
    Pass,
    Pending,
    Stale,
    Failed,
    NotRequired,
}

impl ObligationStatus {
    pub(super) const fn as_check_status(self) -> &'static str {
        match self {
            Self::Pass => "pass",
            Self::NotRequired => "not_required",
            Self::Pending | Self::Stale | Self::Failed => "pending",
        }
    }
}

/// Single orthogonal obligation evaluated against the run's preset, diff, and `HEAD`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Obligation {
    pub kind: ProofKind,
    pub id: String,
    pub label: String,
    pub required: bool,
    pub status: ObligationStatus,
    pub trigger_reason: String,
    pub detail: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit_sha: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runner: Option<MemberName>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runner_role: Option<RoleId>,
}

impl Obligation {
    pub(super) fn simple(
        kind: ProofKind,
        id: &str,
        label: &str,
        required: bool,
        status: ObligationStatus,
        trigger_reason: impl Into<String>,
        detail: impl Into<String>,
    ) -> Self {
        Self::with_record(
            kind,
            id,
            label,
            required,
            status,
            trigger_reason,
            detail,
            None,
        )
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "uniform Obligation constructor helper shared across evaluators"
    )]
    pub(super) fn with_record(
        kind: ProofKind,
        id: &str,
        label: &str,
        required: bool,
        status: ObligationStatus,
        trigger_reason: impl Into<String>,
        detail: impl Into<String>,
        rec: Option<&ProofRecord>,
    ) -> Self {
        Self {
            kind,
            id: id.to_owned(),
            label: label.to_owned(),
            required,
            status,
            trigger_reason: trigger_reason.into(),
            detail: detail.into(),
            commit_sha: rec.and_then(|r| r.commit_sha.clone()),
            runner: rec.map(|r| r.runner.clone()),
            runner_role: rec.map(|r| r.runner_role),
        }
    }
}

/// Structured blocker explaining why a coordinator `[done]` attempt was rejected.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GateBlocker {
    pub code: String,
    pub title: String,
    pub detail: String,
}

/// Single UI-friendly gate row surfaced in `GET /board` so users see live progress.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GateCheckView {
    pub id: String,
    pub label: String,
    pub status: String,
    pub detail: String,
}

/// Result of evaluating the mechanical swarm completion gate.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompletionGateResult {
    pub passed: bool,
    pub overridden: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub override_reason: Option<String>,
    pub blockers: Vec<GateBlocker>,
    pub checks: Vec<GateCheckView>,
    #[serde(default)]
    pub obligations: Vec<Obligation>,
}

/// A builder's branch tip, as the gate needs it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuilderTip {
    pub name: MemberName,
    /// `false` once killed: its unfinished work is dropped, its approved and merged work counts.
    pub live: bool,
    /// `None` outside a git repository or when the tip cannot be read.
    pub tip: Option<String>,
    /// Whether `tip` is contained in the repo root's HEAD.
    pub merged: bool,
}

/// A ticket's builder/merge status, as the completion gate needs it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TicketGateStatus {
    pub id: String,
    pub has_builder: bool,
    pub merged: bool,
}

/// Pure inputs to [`compute_obligations`] and [`evaluate_obligations`].
#[derive(Debug, Clone)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "orthogonal pure gate trigger flags"
)]
pub struct CompletionGateContext<'a> {
    pub workflow_mode: WorkflowMode,
    pub proof_tier: ProofTier,
    pub current_head_sha: Option<&'a str>,
    pub changed_files_count: usize,
    pub has_builders: bool,
    /// Every builder; each live one needs its own sign-off unless the whole run has one.
    pub builders: &'a [BuilderTip],
    /// The run's tickets. With more than one, the builders' sign-offs merge their work, and the
    /// run also needs one approval of the whole of it at HEAD. Any ticket with `!merged && !has_builder`
    /// blocks `[done]` even if a whole-run approval exists.
    pub tickets: &'a [TicketGateStatus],
    pub specs: &'a [PddSpec],
    pub ledger: &'a VerificationLedger,
    pub frontend_ui_active: bool,
    pub ui_files_changed: bool,
    /// Optional explicit coordinator waiver anchored to a `HEAD` commit SHA, bypassing the
    /// default `@visual-critic` gate for non-visual changes in UI profiles (empty/whitespace
    /// reasons and stale/unanchored SHAs are rejected).
    pub visual_waiver: Option<&'a VisualWaiver>,
    pub formal_files_changed: bool,
    pub override_reason: Option<&'a str>,
    /// Mutation kill-rate threshold; `Some(min)` only when `[project] mutation_testing = true`.
    pub min_mutation_kill_rate: Option<u8>,
    /// Commits in `base_sha..HEAD` that no standing approval covers and the merge queue did not
    /// make (see [`approved_commits`]); empty outside a git repository.
    pub unreviewed_commits: &'a [String],
    /// Repository-local `.swarm/verify/<name>/ctl` verification packs discovered on disk.
    pub discovered_verification_packs: &'a [String],
    /// Whether any `.swarm/bench/**` files (excluding `out/` and `tmp/`) changed in the run diff.
    pub bench_files_changed: bool,
    /// Whether the benchmark gate was opted into via `[project] benchmarks = true` or run meta.
    pub benchmark_opt_in: bool,
    /// Repository-local `.swarm/bench/<name>/bench` levers discovered on disk.
    pub discovered_benchmarks: &'a [String],
    /// Optional 2-judge blind council gate decision anchored to `HEAD`.
    pub council_gate: Option<&'a crate::core::council::CouncilGateDecision>,
}
