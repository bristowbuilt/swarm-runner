use serde::{Deserialize, Serialize};

use crate::core::check_mode::{CheckGateVerdict, CheckMode, evaluate_full_check_verdict};
use crate::core::error::CoreError;
use crate::core::formal::{FormalCheckRun, evaluate_formal_runs};
use crate::core::pdd::{LayerStatus, PddSpec};
use crate::core::types::{MemberName, ProofTier, RoleId, WorkflowMode};
use crate::core::verify_pack::{VerificationPackRun, evaluate_pack_runs};

/// Pure update payload for recording Layer 1–3 verification evidence on a [`PddSpec`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PddVerificationUpdate {
    pub l1_invariants: Option<LayerStatus>,
    pub l2_empirical_backtest: Option<LayerStatus>,
    pub l3_mutation_and_e2e: Option<LayerStatus>,
    pub mutation_kill_rate_pct: Option<u8>,
}

/// Applies Layer 1–3 verification evidence to `spec`, rejecting self-verification by an
/// assigned builder and any caller outside [`is_independent_qa_role`], and validating
/// `mutation_kill_rate_pct <= 100`.
pub fn apply_pdd_verification(
    spec: &mut PddSpec,
    actor: &MemberName,
    actor_role: RoleId,
    update: &PddVerificationUpdate,
) -> Result<(), CoreError> {
    if actor_role == RoleId::Builder || spec.assigned_builders.contains(actor) {
        return Err(CoreError::PddRoleConflict {
            member: actor.clone(),
            existing: RoleId::Builder,
            attempted: RoleId::Qa,
        });
    }
    if !is_independent_qa_role(actor_role) {
        return Err(CoreError::PermissionDenied {
            actor: actor.as_str().to_owned(),
            action: "record_verification",
            reason: format!(
                "role '{}' cannot record verification results; a qa, tester, reviewer, seam-reviewer, visual-critic or challenger must",
                actor_role.as_str()
            ),
        });
    }
    if let Some(rate) = update.mutation_kill_rate_pct {
        if rate > 100 {
            return Err(CoreError::InvalidConfig(format!(
                "mutation_kill_rate_pct must be 0..=100 (got {rate})"
            )));
        }
        spec.verification.mutation_kill_rate_pct = Some(rate);
    }
    if let Some(l1) = update.l1_invariants {
        spec.verification.l1_invariants = l1;
    }
    if let Some(l2) = update.l2_empirical_backtest {
        spec.verification.l2_empirical_backtest = l2;
    }
    if let Some(l3) = update.l3_mutation_and_e2e {
        spec.verification.l3_mutation_and_e2e = l3;
    }
    Ok(())
}

/// Executed blast-radius safety proof attached to an independent QA / reviewer sign-off.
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

fn is_passing_step4_proof(p: &SafetyProof) -> bool {
    p.proof_step == 4
        && p.exit_code == 0
        && !p.surface.trim().is_empty()
        && !p.safety_fact.trim().is_empty()
        && !p.command.trim().is_empty()
        && !p.observed.trim().is_empty()
}

/// Independent verifier or QA sign-off recorded on a swarm run.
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
}

/// Persisted run-level verification evidence accumulated by broker tools (`run_check`,
/// `run_visual_qa`, `pdd{action:"record_signoff"}`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerificationLedger {
    pub last_check_passed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_check_head_sha: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_check_mode: Option<CheckMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_full_check_head_sha: Option<String>,
    pub last_visual_qa_passed: bool,
    #[serde(default)]
    pub last_visual_qa_screenshots: Vec<String>,
    /// Commits a full check has passed on, newest last. With a reviewer per ticket the last
    /// check is rarely the one on HEAD, so the gate looks for HEAD here.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub full_check_passes: Vec<String>,
    #[serde(default)]
    pub smoke_checks_passed: bool,
    #[serde(default)]
    pub qa_sign_offs: Vec<QaSignOff>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gate_override_reason: Option<String>,
    /// Merge commits the merge queue made on the repo root's branch.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub queue_merges: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub verification_packs: Vec<VerificationPackRun>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub formal_checks: Vec<FormalCheckRun>,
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

/// Pure inputs to [`evaluate_completion_gate`].
#[derive(Debug, Clone)]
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
    pub override_reason: Option<&'a str>,
    /// Layer 3 mutation kill-rate gate. `None` (the default) checks only the Layer 3 status; set from
    /// [`ProofTier::min_mutation_kill_rate`] only when the project sets `[project] mutation_testing`.
    pub min_mutation_kill_rate: Option<u8>,
    /// Commits in `base_sha..HEAD` that no standing approval covers and the merge queue did not
    /// make (see [`approved_commits`]); empty outside a git repository.
    pub unreviewed_commits: &'a [String],
    /// Repository-local `.swarm/verify/<name>/ctl` verification packs discovered on disk.
    pub discovered_verification_packs: &'a [String],
}

/// Returns true if `role` is an independent verifier/QA role allowed to sign off on builds.
pub const fn is_independent_qa_role(role: RoleId) -> bool {
    matches!(
        role,
        RoleId::Reviewer
            | RoleId::SeamReviewer
            | RoleId::Qa
            | RoleId::FormalVerifier
            | RoleId::VisualCritic
            | RoleId::Tester
            | RoleId::Challenger
    )
}

/// Minimum length for an explicit `[done]` completion gate escape-hatch justification.
pub const MIN_GATE_OVERRIDE_LEN: usize = 10;

/// Evaluates whether the coordinator may legally close a swarm with terminal `[done]`.
/// Enforces clean no-op pass, full `run_check` on HEAD, PDD specs (when Standard + PDD tier),
/// independent QA sign-off, Visual/Interactive QA (when UI active), and `override_reason` (>= 10 chars).
pub fn evaluate_completion_gate(ctx: &CompletionGateContext<'_>) -> CompletionGateResult {
    let mut blockers = Vec::new();
    let mut checks = Vec::new();

    if !ctx.has_builders && ctx.changed_files_count == 0 {
        checks.push(GateCheckView {
            id: "noop".to_owned(),
            label: "No code edits required".to_owned(),
            status: "pass".to_owned(),
            detail: "No builders ran and no files were changed.".to_owned(),
        });
        return CompletionGateResult {
            passed: true,
            overridden: false,
            override_reason: None,
            blockers,
            checks,
        };
    }

    evaluate_check_gate(ctx, &mut blockers, &mut checks);
    if ctx.workflow_mode.gates().pdd_specs && ctx.proof_tier.requires_pdd() {
        evaluate_pdd_gate(ctx, &mut blockers, &mut checks);
    } else {
        push_lightweight_spec_check(ctx, &mut checks);
    }
    evaluate_visual_gate(ctx, &mut blockers, &mut checks);
    evaluate_verification_pack_gate(ctx, &mut blockers, &mut checks);
    evaluate_formal_gate(ctx, &mut blockers, &mut checks);
    evaluate_signoff_gate(ctx, &mut blockers, &mut checks);
    evaluate_unreviewed_commits(ctx, &mut blockers);

    if blockers.is_empty() {
        return CompletionGateResult {
            passed: true,
            overridden: false,
            override_reason: None,
            blockers,
            checks,
        };
    }

    if let Some(reason) = ctx
        .override_reason
        .map(str::trim)
        .filter(|r| r.chars().count() >= MIN_GATE_OVERRIDE_LEN)
    {
        return CompletionGateResult {
            passed: true,
            overridden: true,
            override_reason: Some(reason.to_owned()),
            blockers,
            checks,
        };
    }

    CompletionGateResult {
        passed: false,
        overridden: false,
        override_reason: None,
        blockers,
        checks,
    }
}

fn evaluate_check_gate(
    ctx: &CompletionGateContext<'_>,
    blockers: &mut Vec<GateBlocker>,
    checks: &mut Vec<GateCheckView>,
) {
    let verdict = evaluate_full_check_verdict(
        ctx.current_head_sha,
        ctx.ledger.last_check_passed,
        ctx.ledger.last_check_head_sha.as_deref(),
        ctx.ledger.last_check_mode,
        ctx.current_head_sha
            .filter(|head| ctx.ledger.full_check_passes.iter().any(|sha| sha == head))
            .or(ctx.ledger.last_full_check_head_sha.as_deref()),
    );
    if verdict == CheckGateVerdict::FullPassedOnHead {
        checks.push(GateCheckView {
            id: "run_check".to_owned(),
            label: "Build & Automated Checks".to_owned(),
            status: "pass".to_owned(),
            detail: "Full build, lints, boundaries, and tests passed on current HEAD.".to_owned(),
        });
        return;
    }
    let detail = match verdict {
        CheckGateVerdict::OnlyFastPassedOnHead => {
            "Only a `fast` check passed on HEAD; run full `run_check` (mode: \"full\") before closing."
        }
        CheckGateVerdict::StaleHead => {
            "Code changed since last green full `run_check`; re-run full `run_check` on HEAD."
        }
        CheckGateVerdict::NeverPassed | CheckGateVerdict::FullPassedOnHead => {
            "Run full `run_check` (mode: \"full\") and confirm status is `pass` before closing."
        }
    }
    .to_owned();
    checks.push(GateCheckView {
        id: "run_check".to_owned(),
        label: "Build & Automated Checks".to_owned(),
        status: "pending".to_owned(),
        detail: detail.clone(),
    });
    blockers.push(GateBlocker {
        code: "check_required".to_owned(),
        title: "Full build & static checks not verified on HEAD".to_owned(),
        detail,
    });
}

fn push_lightweight_spec_check(ctx: &CompletionGateContext<'_>, checks: &mut Vec<GateCheckView>) {
    let status = if ctx.specs.is_empty() {
        "not_required"
    } else if ctx.specs.iter().all(PddSpec::is_locked) {
        "pass"
    } else {
        "pending"
    };
    let detail = match ctx.workflow_mode {
        WorkflowMode::DesignIteration => {
            "Design iteration mode uses a lightweight UX/Visual contract."
        }
        WorkflowMode::QuickFix => "Quick-fix mode uses repro test + checks + QA sign-off.",
        WorkflowMode::Standard => "Proof tier is set to none.",
    };
    checks.push(GateCheckView {
        id: "pdd_specs".to_owned(),
        label: "Specs & Contracts".to_owned(),
        status: status.to_owned(),
        detail: detail.to_owned(),
    });
}

fn evaluate_visual_gate(
    ctx: &CompletionGateContext<'_>,
    blockers: &mut Vec<GateBlocker>,
    checks: &mut Vec<GateCheckView>,
) {
    let needs_visual = ctx.workflow_mode.gates().always_visual_qa
        || (ctx.frontend_ui_active && ctx.ui_files_changed);
    if !needs_visual {
        if ctx.ledger.last_visual_qa_passed || ctx.ledger.smoke_checks_passed {
            checks.push(GateCheckView {
                id: "visual_qa".to_owned(),
                label: "Live App & QA Smoke Checks".to_owned(),
                status: "pass".to_owned(),
                detail: "Live runtime / visual checks passed.".to_owned(),
            });
        }
        return;
    }
    let has_shots = !ctx.ledger.last_visual_qa_screenshots.is_empty();
    if ctx.ledger.last_visual_qa_passed && has_shots {
        checks.push(GateCheckView {
            id: "visual_qa".to_owned(),
            label: "Live Browser & Visual QA".to_owned(),
            status: "pass".to_owned(),
            detail: format!(
                "Passed with {} captured view(s) and zero console, network, overflow, or CLS errors.",
                ctx.ledger.last_visual_qa_screenshots.len()
            ),
        });
    } else {
        let detail = "An independent @qa or @visual-critic (distinct from @builder) must run `run_visual_qa` in headless Chromium (with interactive steps & desktop/mobile light/dark screenshots) and confirm `pass`."
            .to_owned();
        checks.push(GateCheckView {
            id: "visual_qa".to_owned(),
            label: "Live Browser & Visual QA".to_owned(),
            status: "pending".to_owned(),
            detail: detail.clone(),
        });
        blockers.push(GateBlocker {
            code: "visual_qa_required".to_owned(),
            title: "Interactive Visual QA has not passed".to_owned(),
            detail,
        });
    }
}

/// The latest independent word on `builder` (`None`: the whole run) at `commit`. It is the one
/// that counts, so a later rejection of the same commit withdraws an approval. A word from one of
/// `builders` is not independent.
pub fn latest_word<'a>(
    ledger: &'a VerificationLedger,
    builders: &[BuilderTip],
    builder: Option<&MemberName>,
    commit: Option<&str>,
) -> Option<&'a QaSignOff> {
    ledger.qa_sign_offs.iter().rev().find(|s| {
        is_independent_qa_role(s.role)
            && !builders.iter().any(|b| b.name == s.verifier)
            && s.builder.as_ref() == builder
            && s.commit_sha.as_deref() == commit
    })
}

/// Every commit whose latest word (on a builder, killed or not, or on the whole run) is an
/// approval. Whatever such a commit contains has been reviewed.
pub fn approved_commits(ledger: &VerificationLedger, builders: &[BuilderTip]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for s in &ledger.qa_sign_offs {
        let Some(commit) = s.commit_sha.as_deref() else {
            continue;
        };
        if !out.iter().any(|c| c == commit)
            && latest_word(ledger, builders, s.builder.as_ref(), Some(commit))
                .is_some_and(|w| w.approved)
        {
            out.push(commit.to_owned());
        }
    }
    out
}

fn evaluate_unreviewed_commits(ctx: &CompletionGateContext<'_>, blockers: &mut Vec<GateBlocker>) {
    if ctx.unreviewed_commits.is_empty() {
        return;
    }
    let shown: Vec<&str> = ctx
        .unreviewed_commits
        .iter()
        .take(5)
        .map(|c| c.get(..8).unwrap_or(c))
        .collect();
    let more = ctx.unreviewed_commits.len().saturating_sub(shown.len());
    let more = if more > 0 {
        format!(" and {more} more")
    } else {
        String::new()
    };
    blockers.push(GateBlocker {
        code: "unreviewed_commits".to_owned(),
        title: "Commits on HEAD that no reviewer approved".to_owned(),
        detail: format!(
            "Commit(s) {}{more} on HEAD were committed or merged outside the merge queue, and no approval covers them. A verifier who is on no ticket must review the whole run and sign it at HEAD with `pdd{{action:\"record_signoff\", whole_run:true, approved:true, summary:...}}`.",
            shown.join(", ")
        ),
    });
}

fn evaluate_verification_pack_gate(
    ctx: &CompletionGateContext<'_>,
    blockers: &mut Vec<GateBlocker>,
    checks: &mut Vec<GateCheckView>,
) {
    if !(ctx.workflow_mode.gates().pdd_specs && ctx.proof_tier >= ProofTier::Stateful) {
        return;
    }
    if ctx.discovered_verification_packs.is_empty() {
        checks.push(GateCheckView {
            id: "verification_packs".to_owned(),
            label: "Persistent Verification Packs".to_owned(),
            status: "not_required".to_owned(),
            detail: "No `.swarm/verify/*/ctl` verification packs discovered.".to_owned(),
        });
        return;
    }
    let status = evaluate_pack_runs(
        ctx.discovered_verification_packs,
        &ctx.ledger.verification_packs,
        ctx.current_head_sha,
    );
    if status.passed {
        checks.push(GateCheckView {
            id: "verification_packs".to_owned(),
            label: "Persistent Verification Packs".to_owned(),
            status: "pass".to_owned(),
            detail: status.detail,
        });
    } else {
        checks.push(GateCheckView {
            id: "verification_packs".to_owned(),
            label: "Persistent Verification Packs".to_owned(),
            status: "pending".to_owned(),
            detail: status.detail.clone(),
        });
        blockers.push(GateBlocker {
            code: "verification_pack_required".to_owned(),
            title: "Persistent verification pack gate not satisfied".to_owned(),
            detail: status.detail,
        });
    }
}

fn evaluate_formal_gate(
    ctx: &CompletionGateContext<'_>,
    blockers: &mut Vec<GateBlocker>,
    checks: &mut Vec<GateCheckView>,
) {
    if !(ctx.workflow_mode.gates().pdd_specs && ctx.proof_tier == ProofTier::Formal) {
        return;
    }
    let status = evaluate_formal_runs(&ctx.ledger.formal_checks, ctx.current_head_sha);
    if status.passed {
        checks.push(GateCheckView {
            id: "formal_verification".to_owned(),
            label: "Formal TLA+/TLC Model Check".to_owned(),
            status: "pass".to_owned(),
            detail: status.detail,
        });
    } else {
        let detail = format!(
            "{} Spawn a dedicated `@formal-verifier` (`role: \"formal-verifier\"`, `workspace: \"inherit\"`) to own `.swarm/formal/**` (never assign `.swarm/formal/**` to `@builder` or overload `@reviewer`), run `run_formal_check` on final `HEAD` with a broken variant (and named-only ESM exports in `.view.mjs`, never `export default`), and record whole-run sign-off (`pdd{{action:\"record_signoff\", whole_run:true, ...}}`).",
            status.detail
        );
        checks.push(GateCheckView {
            id: "formal_verification".to_owned(),
            label: "Formal TLA+/TLC Model Check".to_owned(),
            status: "pending".to_owned(),
            detail: detail.clone(),
        });
        blockers.push(GateBlocker {
            code: "formal_verification_required".to_owned(),
            title: "Formal TLA+/TLC verification not satisfied".to_owned(),
            detail,
        });
    }
}

/// Collects all `safety_proofs` from independent non-builder `whole_run` approvals on `commit`
/// recorded since the latest `whole_run` rejection on `commit`, so a later verifier (e.g.
/// `@formal-verifier` after `@seam-reviewer`) does not erase earlier standing Step-4 proofs.
pub fn standing_whole_run_safety_proofs<'a>(
    ledger: &'a VerificationLedger,
    builders: &[BuilderTip],
    commit: Option<&str>,
) -> Vec<&'a SafetyProof> {
    let mut proofs = Vec::new();
    for s in ledger.qa_sign_offs.iter().rev() {
        if !(is_independent_qa_role(s.role)
            && !builders.iter().any(|b| b.name == s.verifier)
            && s.builder.is_none()
            && s.commit_sha.as_deref() == commit)
        {
            continue;
        }
        if !s.approved {
            break;
        }
        proofs.extend(s.safety_proofs.iter());
    }
    proofs
}

fn evaluate_step4_safety_proofs(
    ctx: &CompletionGateContext<'_>,
    blockers: &mut Vec<GateBlocker>,
    checks: &mut Vec<GateCheckView>,
) {
    if ctx.workflow_mode == WorkflowMode::QuickFix || ctx.proof_tier < ProofTier::Contract {
        return;
    }
    let standing = standing_whole_run_safety_proofs(ctx.ledger, ctx.builders, ctx.current_head_sha);
    let count = standing
        .iter()
        .copied()
        .filter(|p| is_passing_step4_proof(p))
        .count();
    if count > 0 {
        checks.push(GateCheckView {
            id: "safety_proofs".to_owned(),
            label: "Step-4 Blast-Radius Safety Proofs".to_owned(),
            status: "pass".to_owned(),
            detail: format!(
                "{count} passing Step-4 blast-radius safety proof(s) verified on HEAD."
            ),
        });
    } else {
        let detail = "Whole-run approval on Contract/Stateful/Formal proof tiers requires at least one executed Step-4 blast-radius safety proof (`proof_step: 4`, `exit_code: 0`). Spawn a dedicated `@seam-reviewer` (`role: \"seam-reviewer\"`, `workspace: \"inherit\"`) on merged `base..HEAD` (rather than overloading a ticket `@reviewer`) to run `impact_scan`, execute real code proving the safety fact(s), and record `pdd{action:\"record_signoff\", whole_run:true, approved:true, safety_proofs:[{..., proof_step:4, exit_code:0}]}`.".to_owned();
        checks.push(GateCheckView {
            id: "safety_proofs".to_owned(),
            label: "Step-4 Blast-Radius Safety Proofs".to_owned(),
            status: "pending".to_owned(),
            detail: detail.clone(),
        });
        blockers.push(GateBlocker {
            code: "safety_proof_required".to_owned(),
            title: "Step-4 blast-radius safety proof missing".to_owned(),
            detail,
        });
    }
}

fn evaluate_signoff_gate(
    ctx: &CompletionGateContext<'_>,
    blockers: &mut Vec<GateBlocker>,
    checks: &mut Vec<GateCheckView>,
) {
    let word = |builder: Option<&MemberName>, commit: Option<&str>| {
        latest_word(ctx.ledger, ctx.builders, builder, commit)
    };
    let pass = |detail: String, checks: &mut Vec<GateCheckView>| {
        checks.push(GateCheckView {
            id: "qa_signoff".to_owned(),
            label: "Independent QA & Review".to_owned(),
            status: "pass".to_owned(),
            detail,
        });
    };
    let mut missing: Vec<String> = ctx
        .tickets
        .iter()
        .filter(|t| !t.merged && !t.has_builder)
        .map(|t| format!("ticket {} was added but never started", t.id))
        .collect();
    match word(None, ctx.current_head_sha) {
        Some(s) if s.approved && missing.is_empty() => {
            pass(
                format!(
                    "Whole run approved at HEAD by @{} ({}): {}",
                    s.verifier,
                    s.role.as_str(),
                    s.summary
                ),
                checks,
            );
            evaluate_step4_safety_proofs(ctx, blockers, checks);
            return;
        }
        Some(s) if s.approved => {}
        // A rejection of the whole run holds whatever each builder's reviewer said.
        Some(s) => missing.push(format!(
            "the whole run (rejected at HEAD by @{}: {})",
            s.verifier, s.summary
        )),
        None => {}
    }
    let mut approved = Vec::new();
    for b in ctx.builders {
        let short = b.tip.as_deref().map_or("?", |t| t.get(..8).unwrap_or(t));
        match word(Some(&b.name), b.tip.as_deref()).filter(|s| s.approved) {
            Some(s) if b.merged => approved.push(format!("@{} by @{}", b.name, s.verifier)),
            _ if !b.live => {}
            None => missing.push(format!(
                "@{} (no approved sign-off at its tip {short})",
                b.name
            )),
            Some(_) => missing.push(format!(
                "@{} (signed at {short}, which is not merged into HEAD yet)",
                b.name
            )),
        }
    }
    if missing.is_empty() && !approved.is_empty() {
        if ctx.tickets.len() <= 1 {
            pass(format!("Approved: {}", approved.join(", ")), checks);
            return;
        }
        missing.push(format!(
            "the final review of the whole run (every live builder is approved and merged: {})",
            approved.join(", ")
        ));
    }
    let detail = if missing.is_empty() {
        "An independent @qa, @reviewer, @seam-reviewer, or @visual-critic (distinct from @builder) must record approval via `pdd{action:\"record_signoff\", approved:true, summary:...}`.".to_owned()
    } else {
        format!(
            "Each builder's current commit needs an independent approval (`pdd{{action:\"record_signoff\", member:\"<builder>\", approved:true, summary:...}}`) and must be merged into HEAD{} Waiting on: {}",
            if ctx.tickets.len() > 1 {
                "; then, because this run has more than one ticket, a verifier on no ticket must review the whole run over `base..HEAD` and sign it at HEAD with `pdd{action:\"record_signoff\", whole_run:true, approved:true, summary:...}`."
            } else {
                ", or one whole-run approval at HEAD."
            },
            missing.join("; ")
        )
    };
    checks.push(GateCheckView {
        id: "qa_signoff".to_owned(),
        label: "Independent QA & Review".to_owned(),
        status: "pending".to_owned(),
        detail: detail.clone(),
    });
    blockers.push(GateBlocker {
        code: "independent_signoff_required".to_owned(),
        title: "Independent QA / Reviewer sign-off missing".to_owned(),
        detail,
    });
}

fn push_pdd_blocker(
    blockers: &mut Vec<GateBlocker>,
    checks: &mut Vec<GateCheckView>,
    code: &str,
    title: &str,
    detail: String,
) {
    checks.push(GateCheckView {
        id: "pdd_specs".to_owned(),
        label: "Full-Scope PDD Specs & Proofs".to_owned(),
        status: "pending".to_owned(),
        detail: detail.clone(),
    });
    blockers.push(GateBlocker {
        code: code.to_owned(),
        title: title.to_owned(),
        detail,
    });
}

fn evaluate_pdd_gate(
    ctx: &CompletionGateContext<'_>,
    blockers: &mut Vec<GateBlocker>,
    checks: &mut Vec<GateCheckView>,
) {
    if ctx.specs.is_empty() {
        push_pdd_blocker(
            blockers,
            checks,
            "pdd_spec_missing",
            "No PDD specification registered",
            format!(
                "Proof tier {:?} requires at least one Full-Scope PDD spec submitted, approved by an independent reviewer, and locked via `pdd` before closing.",
                ctx.proof_tier
            ),
        );
        return;
    }

    let unlocked: Vec<&str> = ctx
        .specs
        .iter()
        .filter(|s| !s.is_locked())
        .map(|s| s.spec_id.as_str())
        .collect();
    if !unlocked.is_empty() {
        push_pdd_blocker(
            blockers,
            checks,
            "pdd_spec_unlocked",
            "PDD spec(s) are not locked",
            format!(
                "PDD spec(s) not yet locked (need reviewer sign-off + `lock_spec`): {}. Unlocked drafts that were superseded can be revised in place with `submit_spec`, cleared via `supersedes`, or removed with `pdd{{action:\"withdraw_spec\", spec_id:\"...\"}}`.",
                unlocked.join(", ")
            ),
        );
        return;
    }

    let unverified_l1: Vec<&str> = ctx
        .specs
        .iter()
        .filter(|s| s.verification.l1_invariants != LayerStatus::Pass)
        .map(|s| s.spec_id.as_str())
        .collect();
    if !unverified_l1.is_empty() {
        push_pdd_blocker(
            blockers,
            checks,
            "pdd_l1_unverified",
            "PDD Layer 1 proofs not recorded as passing",
            format!(
                "An independent @qa or @reviewer (distinct from @builder) must record Layer 1 proof verification via `pdd{{action:\"record_verification\", spec_id, l1:\"pass\", member:\"<builder>\"}}`, which runs the spec's test command in that member's workspace, for: {}",
                unverified_l1.join(", ")
            ),
        );
        return;
    }

    let bad_l3 = collect_l3_gaps(ctx.specs, ctx.min_mutation_kill_rate);
    if !bad_l3.is_empty() {
        let requirement = ctx.min_mutation_kill_rate.map_or_else(
            || "`pass` or `not_applicable`".to_owned(),
            |min_kill| {
                format!("`pass` with mutation kill rate >= {min_kill}%, or `not_applicable`")
            },
        );
        push_pdd_blocker(
            blockers,
            checks,
            "pdd_l3_unverified",
            "PDD Layer 3 E2E / mutation verification incomplete",
            format!(
                "Record Layer 3 verification ({requirement}) for: {}",
                bad_l3.join(", ")
            ),
        );
        return;
    }

    let layers = if ctx.min_mutation_kill_rate.is_some() {
        "invariants, contracts, E2E, and mutation layers"
    } else {
        "invariants, contracts, and E2E layers (mutation testing off)"
    };
    checks.push(GateCheckView {
        id: "pdd_specs".to_owned(),
        label: "Full-Scope PDD Specs & Proofs".to_owned(),
        status: "pass".to_owned(),
        detail: format!(
            "{} locked spec(s) verified across {layers}.",
            ctx.specs.len()
        ),
    });
}

/// Layer 3 status is always enforced (`Pending`/`Fail` block). When the project opts into
/// mutation testing (`min_kill` is `Some`), a `Pass` also needs a recorded kill rate >= `min_kill`.
fn collect_l3_gaps(specs: &[PddSpec], min_kill: Option<u8>) -> Vec<String> {
    specs
        .iter()
        .filter_map(|s| match s.verification.l3_mutation_and_e2e {
            LayerStatus::NotApplicable => None,
            LayerStatus::Pass => {
                let min_kill = min_kill?;
                match s.verification.mutation_kill_rate_pct {
                    Some(rate) if rate >= min_kill => None,
                    Some(rate) => Some(format!(
                        "{} (mutation kill rate {rate}% < required {min_kill}%)",
                        s.spec_id
                    )),
                    None => Some(format!(
                        "{} (mutation testing is on but no kill rate was recorded; need >= {min_kill}%)",
                        s.spec_id
                    )),
                }
            }
            LayerStatus::Pending | LayerStatus::Fail => Some(format!(
                "{} (L3 E2E/mutation is {:?})",
                s.spec_id, s.verification.l3_mutation_and_e2e
            )),
        })
        .collect()
}

/// Classification of running a PDD spec `build_command` or `test_command`.
///
/// Separates genuine test/build failures (`TestFailed`) from non-runnable commands
/// (`CommandNotRunnable`, such as exit `126`/`127`/`9009` or Windows `cmd.exe`
/// command-not-recognized output) so missing tools or typos never pass `lock_spec`
/// as proof that tests fail against outlines.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum SpecCommandOutcome {
    /// Command ran and exited with status `0`.
    Passed,
    /// Command ran and exited non-zero (or was terminated by a signal) without indicating
    /// a missing or non-runnable command.
    TestFailed,
    /// Command could not execute (exit 126/127/9009 or Windows `cmd.exe` not-recognized output).
    CommandNotRunnable { code: Option<i32>, reason: String },
}

/// Classifies the outcome of a PDD spec command from its exit code (`None` on signal
/// termination; real spawn `Err` is handled before calling this function) and combined
/// stdout/stderr tail.
pub fn classify_command_outcome(exit_code: Option<i32>, output_tail: &str) -> SpecCommandOutcome {
    match exit_code {
        Some(0) => SpecCommandOutcome::Passed,
        None => SpecCommandOutcome::TestFailed,
        Some(126) => SpecCommandOutcome::CommandNotRunnable {
            code: Some(126),
            reason: "command is not executable (exit 126)".to_owned(),
        },
        Some(127) => SpecCommandOutcome::CommandNotRunnable {
            code: Some(127),
            reason: "command not found (exit 127)".to_owned(),
        },
        Some(9009) => SpecCommandOutcome::CommandNotRunnable {
            code: Some(9009),
            reason: "command not recognized by cmd.exe (exit 9009)".to_owned(),
        },
        Some(code) => {
            if output_tail
                .to_ascii_lowercase()
                .contains("is not recognized as an internal or external command")
            {
                SpecCommandOutcome::CommandNotRunnable {
                    code: Some(code),
                    reason: format!("cmd.exe reported command not recognized (exit {code})"),
                }
            } else {
                SpecCommandOutcome::TestFailed
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::pdd::{InvariantSignOff, SignOffMode};

    fn locked_spec(tier: ProofTier, l3: LayerStatus, kill_rate: Option<u8>) -> PddSpec {
        let author = MemberName::parse_any("spec-author").unwrap_or_else(|_| unreachable!());
        let mut spec = PddSpec::new("s1".to_owned(), tier, author, Vec::new(), Vec::new());
        let sign_off = InvariantSignOff {
            mode: SignOffMode::Autonomous,
            approver: "reviewer".to_owned(),
            approved_at_utc: "2026-12-04T00:00:00Z".to_owned(),
        };
        assert_eq!(spec.record_sign_off(sign_off), Ok(()));
        assert_eq!(spec.lock("abc".to_owned()), Ok(()));
        spec.verification.l1_invariants = LayerStatus::Pass;
        spec.verification.l3_mutation_and_e2e = l3;
        spec.verification.mutation_kill_rate_pct = kill_rate;
        spec
    }

    fn l3_blocked(tier: ProofTier, spec: PddSpec, mutation_testing: bool) -> bool {
        let specs = [spec];
        let ledger = VerificationLedger::default();
        let result = evaluate_completion_gate(&CompletionGateContext {
            workflow_mode: WorkflowMode::Standard,
            proof_tier: tier,
            current_head_sha: None,
            changed_files_count: 1,
            has_builders: true,
            builders: &[],
            tickets: &[],
            specs: &specs,
            ledger: &ledger,
            frontend_ui_active: false,
            ui_files_changed: false,
            override_reason: None,
            min_mutation_kill_rate: tier.min_mutation_kill_rate().filter(|_| mutation_testing),
            unreviewed_commits: &[],
            discovered_verification_packs: &[],
        });
        result
            .blockers
            .iter()
            .any(|b| b.code == "pdd_l3_unverified")
    }

    fn base_ctx<'a>(
        mode: WorkflowMode,
        tier: ProofTier,
        head: Option<&'a str>,
        specs: &'a [PddSpec],
        ledger: &'a VerificationLedger,
        packs: &'a [String],
    ) -> CompletionGateContext<'a> {
        CompletionGateContext {
            workflow_mode: mode,
            proof_tier: tier,
            current_head_sha: head,
            changed_files_count: 1,
            has_builders: true,
            builders: &[],
            tickets: &[],
            specs,
            ledger,
            frontend_ui_active: false,
            ui_files_changed: false,
            override_reason: None,
            min_mutation_kill_rate: None,
            unreviewed_commits: &[],
            discovered_verification_packs: packs,
        }
    }

    fn step4_proof(exit_code: i32) -> SafetyProof {
        SafetyProof {
            surface: "completion gate".to_owned(),
            safety_fact: "rejects unverified closure".to_owned(),
            proof_step: 4,
            command: "cargo test completion".to_owned(),
            exit_code,
            observed: "all assertions passed".to_owned(),
        }
    }

    fn whole_run_signoff(head: &str, safety_proofs: Vec<SafetyProof>) -> QaSignOff {
        QaSignOff {
            verifier: MemberName::parse_any("qa").unwrap_or_else(|_| unreachable!()),
            role: RoleId::Qa,
            approved: true,
            summary: "verified".to_owned(),
            evidence: String::new(),
            checks_run: Vec::new(),
            recorded_at_utc: "2026-12-08T00:00:00Z".to_owned(),
            ticket: None,
            builder: None,
            commit_sha: Some(head.to_owned()),
            safety_proofs,
        }
    }

    #[test]
    fn validates_safety_proofs_and_enforces_step4_gate() {
        assert!(validate_safety_proofs(&[step4_proof(0)]).is_ok());
        let mut bad_step = step4_proof(0);
        bad_step.proof_step = 5;
        assert!(validate_safety_proofs(&[bad_step]).is_err());
        let mut bad_field = step4_proof(0);
        bad_field.command = "   ".to_owned();
        assert!(validate_safety_proofs(&[bad_field]).is_err());
        assert!(!has_passing_step4_proof(&[step4_proof(1)]));
        assert!(has_passing_step4_proof(&[step4_proof(0)]));

        let mut ledger = VerificationLedger::default();
        ledger
            .qa_sign_offs
            .push(whole_run_signoff("h1", Vec::new()));

        let blocked = evaluate_completion_gate(&base_ctx(
            WorkflowMode::Standard,
            ProofTier::Contract,
            Some("h1"),
            &[],
            &ledger,
            &[],
        ));
        assert!(
            blocked
                .blockers
                .iter()
                .any(|b| b.code == "safety_proof_required")
        );
        assert!(
            !blocked
                .blockers
                .iter()
                .any(|b| b.code == "independent_signoff_required")
        );
        assert!(
            blocked
                .checks
                .iter()
                .any(|c| c.id == "qa_signoff" && c.status == "pass")
        );
        assert!(
            blocked
                .checks
                .iter()
                .any(|c| c.id == "safety_proofs" && c.status == "pending")
        );

        let qf = evaluate_completion_gate(&base_ctx(
            WorkflowMode::QuickFix,
            ProofTier::Stateful,
            Some("h1"),
            &[],
            &ledger,
            &[],
        ));
        assert!(
            !qf.blockers
                .iter()
                .any(|b| b.code == "safety_proof_required")
        );

        let none_tier = evaluate_completion_gate(&base_ctx(
            WorkflowMode::Standard,
            ProofTier::None,
            Some("h1"),
            &[],
            &ledger,
            &[],
        ));
        assert!(
            !none_tier
                .blockers
                .iter()
                .any(|b| b.code == "safety_proof_required")
        );

        ledger
            .qa_sign_offs
            .push(whole_run_signoff("h1", vec![step4_proof(0)]));
        let ok = evaluate_completion_gate(&base_ctx(
            WorkflowMode::Standard,
            ProofTier::Stateful,
            Some("h1"),
            &[],
            &ledger,
            &[],
        ));
        assert!(
            !ok.blockers
                .iter()
                .any(|b| b.code == "safety_proof_required")
        );
        assert!(
            ok.checks
                .iter()
                .any(|c| c.id == "safety_proofs" && c.status == "pass")
        );
    }

    #[test]
    fn preserves_standing_step4_proofs_until_whole_run_rejection() {
        let mut ledger = VerificationLedger::default();
        ledger
            .qa_sign_offs
            .push(whole_run_signoff("h1", vec![step4_proof(0)]));

        let mut fv_no_proofs = whole_run_signoff("h1", Vec::new());
        fv_no_proofs.verifier = MemberName::parse_any("fv-1").unwrap_or_else(|_| unreachable!());
        fv_no_proofs.role = RoleId::FormalVerifier;
        ledger.qa_sign_offs.push(fv_no_proofs.clone());
        let preserved = evaluate_completion_gate(&base_ctx(
            WorkflowMode::Standard,
            ProofTier::Formal,
            Some("h1"),
            &[],
            &ledger,
            &[],
        ));
        assert!(
            !preserved
                .blockers
                .iter()
                .any(|b| b.code == "safety_proof_required"),
            "subsequent whole_run approval without proofs must preserve earlier standing Step-4 proof"
        );

        let mut rej = whole_run_signoff("h1", Vec::new());
        rej.approved = false;
        ledger.qa_sign_offs.push(rej);
        ledger.qa_sign_offs.push(fv_no_proofs);
        let reset = evaluate_completion_gate(&base_ctx(
            WorkflowMode::Standard,
            ProofTier::Contract,
            Some("h1"),
            &[],
            &ledger,
            &[],
        ));
        assert!(
            reset
                .blockers
                .iter()
                .any(|b| b.code == "safety_proof_required"),
            "rejection on HEAD must reset prior standing Step-4 proofs"
        );
    }

    #[test]
    fn enforces_verification_pack_gate() {
        let packs = vec!["api".to_owned()];
        let mut ledger = VerificationLedger::default();

        let no_packs = evaluate_completion_gate(&base_ctx(
            WorkflowMode::Standard,
            ProofTier::Stateful,
            Some("h1"),
            &[],
            &ledger,
            &[],
        ));
        assert!(
            no_packs
                .checks
                .iter()
                .any(|c| c.id == "verification_packs" && c.status == "not_required")
        );

        let missing_pack = evaluate_completion_gate(&base_ctx(
            WorkflowMode::Standard,
            ProofTier::Stateful,
            Some("h1"),
            &[],
            &ledger,
            &packs,
        ));
        assert!(
            missing_pack
                .blockers
                .iter()
                .any(|b| b.code == "verification_pack_required")
        );

        ledger.verification_packs.push(VerificationPackRun {
            pack_name: "api".to_owned(),
            target: "all".to_owned(),
            head_sha: Some("h1".to_owned()),
            passed: true,
            doctor_passed: true,
            teardown_clean: true,
            git_clean: true,
            leaked_processes: 0,
            evidence_dir: "out".to_owned(),
            features: Vec::new(),
            summary: "ok".to_owned(),
            recorded_at_utc: "2026-12-08T00:00:00Z".to_owned(),
            runner: Some("qa".to_owned()),
        });
        let pass_pack = evaluate_completion_gate(&base_ctx(
            WorkflowMode::Standard,
            ProofTier::Stateful,
            Some("h1"),
            &[],
            &ledger,
            &packs,
        ));
        assert!(
            !pass_pack
                .blockers
                .iter()
                .any(|b| b.code == "verification_pack_required")
        );
        assert!(
            pass_pack
                .checks
                .iter()
                .any(|c| c.id == "verification_packs" && c.status == "pass")
        );
    }

    #[test]
    fn enforces_formal_verification_gate() {
        let packs = vec!["api".to_owned()];
        let mut ledger = VerificationLedger::default();
        let missing_formal = evaluate_completion_gate(&base_ctx(
            WorkflowMode::Standard,
            ProofTier::Formal,
            Some("h1"),
            &[],
            &ledger,
            &packs,
        ));
        assert!(
            missing_formal
                .blockers
                .iter()
                .any(|b| b.code == "formal_verification_required")
        );

        ledger.formal_checks.push(FormalCheckRun {
            spec_path: "specs/Lock.tla".to_owned(),
            cfg_path: "specs/Lock.cfg".to_owned(),
            view_path: None,
            sync_commit_sha: Some("abc1234".to_owned()),
            head_sha: Some("h1".to_owned()),
            distinct_states: 10,
            states_generated: 20,
            arrow_count: 2,
            errors: 0,
            falsified: true,
            falsification_detail: None,
            chart_mmd_path: Some("specs/Lock.mmd".to_owned()),
            report_path: None,
            chart_mmd: Some("stateDiagram-v2\n a --> b".to_owned()),
            report_md: None,
            recorded_at_utc: "2026-12-08T00:00:00Z".to_owned(),
            runner: Some("formal-verifier".to_owned()),
        });
        let pass_formal = evaluate_completion_gate(&base_ctx(
            WorkflowMode::Standard,
            ProofTier::Formal,
            Some("h1"),
            &[],
            &ledger,
            &packs,
        ));
        assert!(
            !pass_formal
                .blockers
                .iter()
                .any(|b| b.code == "formal_verification_required")
        );
        let pass_check = pass_formal
            .checks
            .iter()
            .find(|c| c.id == "formal_verification" && c.status == "pass");
        assert!(pass_check.is_some());
        if let Some(check) = pass_check {
            assert!(
                check.detail.starts_with("Formal TLC check passed on HEAD:"),
                "{}",
                check.detail
            );
            assert!(
                !check.detail.contains("Spawn a dedicated"),
                "{}",
                check.detail
            );
        }
        assert!(is_independent_qa_role(RoleId::FormalVerifier));
    }

    #[test]
    fn completion_gate_blockers_include_role_and_draft_remediation_hints() {
        let mut ledger = VerificationLedger::default();
        ledger
            .qa_sign_offs
            .push(whole_run_signoff("h1", Vec::new()));

        let author = MemberName::parse_any("spec-author").unwrap_or_else(|_| unreachable!());
        let specs = [PddSpec::new(
            "s-draft".to_owned(),
            ProofTier::Formal,
            author,
            Vec::new(),
            Vec::new(),
        )];
        let blocked = evaluate_completion_gate(&base_ctx(
            WorkflowMode::Standard,
            ProofTier::Formal,
            Some("h1"),
            &specs,
            &ledger,
            &[],
        ));
        let detail_for = |code: &str| {
            blocked
                .blockers
                .iter()
                .find(|b| b.code == code)
                .map_or("", |b| b.detail.as_str())
        };

        let safety = detail_for("safety_proof_required");
        for needle in [
            "@seam-reviewer",
            "role: \"seam-reviewer\"",
            "workspace: \"inherit\"",
            "base..HEAD",
            "impact_scan",
            "whole_run:true",
            "proof_step:4",
            "exit_code:0",
            "@reviewer",
        ] {
            assert!(safety.contains(needle), "missing {needle:?} in: {safety}");
        }

        let formal = detail_for("formal_verification_required");
        assert!(
            formal.starts_with("No TLC formal model-check run recorded on current HEAD."),
            "formal_verification_required should start with status.detail: {formal}"
        );
        for needle in [
            "@formal-verifier",
            "role: \"formal-verifier\"",
            "workspace: \"inherit\"",
            ".swarm/formal/**",
            "@builder",
            "@reviewer",
            "run_formal_check",
            "broken variant",
            ".view.mjs",
            "export default",
            "whole-run sign-off",
        ] {
            assert!(formal.contains(needle), "missing {needle:?} in: {formal}");
        }

        let unlocked = detail_for("pdd_spec_unlocked");
        assert!(
            unlocked.starts_with(
                "PDD spec(s) not yet locked (need reviewer sign-off + `lock_spec`): s-draft"
            ),
            "pdd_spec_unlocked lost required prefix: {unlocked}"
        );
        for needle in [
            "submit_spec",
            "supersedes",
            "pdd{action:\"withdraw_spec\", spec_id:\"...\"}",
        ] {
            assert!(
                unlocked.contains(needle),
                "missing {needle:?} in: {unlocked}"
            );
        }
    }

    #[test]
    fn l3_status_enforced_but_no_kill_rate_needed_by_default() {
        for tier in [ProofTier::Contract, ProofTier::Stateful, ProofTier::Formal] {
            for (l3, blocked) in [
                (LayerStatus::Pending, true),
                (LayerStatus::Fail, true),
                (LayerStatus::Pass, false),
                (LayerStatus::NotApplicable, false),
            ] {
                let spec = locked_spec(tier, l3, None);
                assert_eq!(l3_blocked(tier, spec, false), blocked, "{tier:?} {l3:?}");
            }
        }
    }

    #[test]
    fn mutation_opt_in_restores_tier_thresholds() {
        let pending = locked_spec(ProofTier::Contract, LayerStatus::Pending, None);
        assert!(l3_blocked(ProofTier::Contract, pending, true));
        let contract_85 = locked_spec(ProofTier::Contract, LayerStatus::Pass, Some(85));
        assert!(!l3_blocked(ProofTier::Contract, contract_85, true));
        let stateful_85 = locked_spec(ProofTier::Stateful, LayerStatus::Pass, Some(85));
        assert!(l3_blocked(ProofTier::Stateful, stateful_85, true));
        let stateful_90 = locked_spec(ProofTier::Stateful, LayerStatus::Pass, Some(90));
        assert!(!l3_blocked(ProofTier::Stateful, stateful_90, true));
        let formal_no_rate = locked_spec(ProofTier::Formal, LayerStatus::Pass, None);
        assert!(l3_blocked(ProofTier::Formal, formal_no_rate, true));
        let fail = locked_spec(ProofTier::Contract, LayerStatus::Fail, Some(99));
        assert!(l3_blocked(ProofTier::Contract, fail, true));
    }
}
