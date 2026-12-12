//! Surface-specific obligation evaluators: blast radius, verification packs, visual QA,
//! formal TLC models, independent sign-offs, and unreviewed commits.

use crate::core::benchmark::{MIN_BENCHMARK_TRIALS, evaluate_benchmark_runs};
use crate::core::formal::{FormalCheckRun, evaluate_formal_runs};
use crate::core::types::{ProofTier, RoleId};
use crate::core::verify_pack::evaluate_pack_runs;

use super::{
    CompletionGateContext, GateBlocker, Obligation, ObligationStatus, ProofKind,
    has_passing_step4_proof, is_builder_member, is_independent_qa_role, is_passing_step4_proof,
    latest_word, matches_head, standing_whole_run_safety_proofs, validate_visual_waiver,
};

pub(super) fn eval_blast_radius(
    ctx: &CompletionGateContext<'_>,
    blockers: &mut Vec<GateBlocker>,
) -> Obligation {
    const ID: &str = "safety_proofs";
    const LABEL: &str = "Step-4 Blast-Radius Safety Proofs";
    let trig = format!(
        "preset '{}' in standard mode requires Step-4 blast-radius proof on HEAD",
        ctx.proof_tier.as_str()
    );
    let standing = standing_whole_run_safety_proofs(ctx.ledger, ctx.builders, ctx.current_head_sha);
    let count = standing
        .iter()
        .copied()
        .filter(|p| is_passing_step4_proof(p))
        .count();
    if count > 0 {
        let rec = ctx.ledger.proofs.iter().rev().find(|r| {
            r.kind == ProofKind::BlastRadius
                && r.passed
                && is_independent_qa_role(r.runner_role)
                && !is_builder_member(ctx.builders, &r.runner)
                && matches_head(r.commit_sha.as_deref(), ctx.current_head_sha)
        });
        return Obligation::with_record(
            ProofKind::BlastRadius,
            ID,
            LABEL,
            true,
            ObligationStatus::Pass,
            trig,
            format!("{count} passing Step-4 blast-radius safety proof(s) verified on HEAD."),
            rec,
        );
    }

    let (status, prefix) = classify_blast_radius_miss(ctx);
    let detail = format!(
        "{prefix}Standard/Formal runs require at least one executed Step-4 blast-radius safety proof on HEAD (`proof_step: 4`, `exit_code: 0`). Spawn a dedicated `@reviewer` (`role: \"reviewer\"`, `workspace: \"inherit\"`) on `base..HEAD` to run `impact_scan`, execute real code proving the safety fact(s), and record `verify{{action:\"record_blast_radius\", proofs:[{{..., proof_step:4, exit_code:0}}]}}` (or `verify{{action:\"record_signoff\", whole_run:true, approved:true, safety_proofs:[{{..., proof_step:4, exit_code:0}}]}}`)."
    );
    blockers.push(GateBlocker {
        code: "safety_proof_required".to_owned(),
        title: "Step-4 blast-radius safety proof missing".to_owned(),
        detail: detail.clone(),
    });
    Obligation::simple(
        ProofKind::BlastRadius,
        ID,
        LABEL,
        true,
        status,
        trig,
        detail,
    )
}

fn classify_blast_radius_miss(ctx: &CompletionGateContext<'_>) -> (ObligationStatus, &'static str) {
    let (mut rejected, mut failed, mut stale) = (false, false, false);
    for r in ctx.ledger.proofs.iter().rev() {
        if !is_independent_qa_role(r.runner_role) || is_builder_member(ctx.builders, &r.runner) {
            continue;
        }
        if matches_head(r.commit_sha.as_deref(), ctx.current_head_sha) {
            if r.kind == ProofKind::ReviewSignOff && r.signoff_builder().is_none() && !r.passed {
                rejected = true;
                break;
            }
            if r.kind == ProofKind::BlastRadius && !r.passed {
                failed = true;
            }
        } else if r.kind == ProofKind::BlastRadius
            && r.passed
            && has_passing_step4_proof(r.safety_proofs())
        {
            stale = true;
        }
    }
    if rejected || failed {
        (
            ObligationStatus::Failed,
            "Prior Step-4 proof on HEAD failed or was invalidated by a rejection. ",
        )
    } else if stale {
        (
            ObligationStatus::Stale,
            "HEAD moved since the last passing Step-4 proof. ",
        )
    } else {
        (ObligationStatus::Pending, "")
    }
}

pub(super) fn eval_pack(
    ctx: &CompletionGateContext<'_>,
    pdd_active: bool,
    blockers: &mut Vec<GateBlocker>,
) -> Obligation {
    const ID: &str = "verification_packs";
    const LABEL: &str = "Persistent Verification Packs";
    if !pdd_active || ctx.discovered_verification_packs.is_empty() {
        return Obligation::simple(
            ProofKind::VerificationPack,
            ID,
            LABEL,
            false,
            ObligationStatus::NotRequired,
            "no .swarm/verify/*/ctl packs discovered",
            "No `.swarm/verify/*/ctl` verification packs discovered.",
        );
    }

    let trig = format!(
        "discovered .swarm/verify/*/ctl pack(s): {}",
        ctx.discovered_verification_packs.join(", ")
    );
    let runs = ctx.ledger.verification_pack_runs();
    let status = evaluate_pack_runs(
        ctx.discovered_verification_packs,
        &runs,
        ctx.current_head_sha,
    );
    if status.passed {
        let latest = ctx.ledger.proofs.iter().rev().find(|r| {
            r.kind == ProofKind::VerificationPack
                && r.passed
                && matches_head(r.commit_sha.as_deref(), ctx.current_head_sha)
        });
        return Obligation::with_record(
            ProofKind::VerificationPack,
            ID,
            LABEL,
            true,
            ObligationStatus::Pass,
            trig,
            status.detail,
            latest,
        );
    }

    let ob_status = if runs.iter().any(|r| {
        matches_head(r.head_sha.as_deref(), ctx.current_head_sha)
            && !r.satisfies_gate(ctx.current_head_sha)
    }) {
        ObligationStatus::Failed
    } else if runs.iter().any(|r| r.satisfies_gate(None)) {
        ObligationStatus::Stale
    } else {
        ObligationStatus::Pending
    };
    blockers.push(GateBlocker {
        code: "verification_pack_required".to_owned(),
        title: "Persistent verification pack gate not satisfied".to_owned(),
        detail: status.detail.clone(),
    });
    Obligation::simple(
        ProofKind::VerificationPack,
        ID,
        LABEL,
        true,
        ob_status,
        trig,
        status.detail,
    )
}

pub(super) fn eval_visual(
    ctx: &CompletionGateContext<'_>,
    blockers: &mut Vec<GateBlocker>,
) -> Option<Obligation> {
    const ID: &str = "visual_qa";
    const LABEL: &str = "Live Browser & Visual QA";
    let always_visual_qa = ctx.workflow_mode.gates().always_visual_qa;
    let required = always_visual_qa || (ctx.frontend_ui_active && ctx.ui_files_changed);
    let on_head = ctx.ledger.proofs.iter().rev().find(|r| {
        r.kind == ProofKind::VisualQa
            && is_independent_qa_role(r.runner_role)
            && !is_builder_member(ctx.builders, &r.runner)
            && matches_head(r.commit_sha.as_deref(), ctx.current_head_sha)
    });

    if !required {
        let rec = on_head.filter(|r| r.passed && !r.visual_screenshots().is_empty())?;
        return Some(Obligation::with_record(
            ProofKind::VisualQa,
            ID,
            LABEL,
            false,
            ObligationStatus::Pass,
            "optional live visual check passed",
            "Live runtime / visual checks passed.",
            Some(rec),
        ));
    }

    let trig = if always_visual_qa {
        "workflow_mode is design_iteration"
    } else {
        "UI profile active and UI files changed"
    };
    if let Some(rec) = on_head
        && rec.passed
        && !rec.visual_screenshots().is_empty()
    {
        return Some(Obligation::with_record(
            ProofKind::VisualQa,
            ID,
            LABEL,
            true,
            ObligationStatus::Pass,
            trig,
            format!(
                "Passed with {} captured view(s) and zero console, network, overflow, or CLS errors.",
                rec.visual_screenshots().len()
            ),
            Some(rec),
        ));
    }

    let critic_signoff_on_head = latest_visual_critic_signoff_on_head(ctx, always_visual_qa);
    if let Some(rec) = critic_signoff_on_head
        && rec.passed
    {
        return Some(Obligation::with_record(
            ProofKind::VisualQa,
            ID,
            LABEL,
            true,
            ObligationStatus::Pass,
            trig,
            format!(
                "Independent @visual-critic `{}` signed off on HEAD.",
                rec.runner
            ),
            Some(rec),
        ));
    }

    let mut stale_waiver = false;
    if let Some(waived_ob) =
        eval_visual_waiver(ctx, always_visual_qa, ID, LABEL, trig, &mut stale_waiver)
    {
        return Some(waived_ob);
    }

    let ob_status = visual_unmet_status(
        ctx,
        always_visual_qa,
        on_head,
        critic_signoff_on_head,
        stale_waiver,
    );
    let detail = if always_visual_qa {
        "An independent @qa or @visual-critic (distinct from @builder) must run `run_visual_qa` in headless Chromium (with interactive steps & desktop/mobile light/dark views) and confirm `pass`."
    } else {
        "An independent @visual-critic (distinct from @builder) must sign off or pass `run_visual_qa` on HEAD, or @coordinator must record an explicit non-empty waiver anchored to HEAD."
    };
    blockers.push(GateBlocker {
        code: "visual_qa_required".to_owned(),
        title: "Interactive Visual QA has not passed".to_owned(),
        detail: detail.to_owned(),
    });
    Some(Obligation::simple(
        ProofKind::VisualQa,
        ID,
        LABEL,
        true,
        ob_status,
        trig,
        detail,
    ))
}

fn latest_visual_critic_signoff_on_head<'a>(
    ctx: &CompletionGateContext<'a>,
    always_visual_qa: bool,
) -> Option<&'a super::ProofRecord> {
    if always_visual_qa {
        return None;
    }
    ctx.ledger.proofs.iter().rev().find(|r| {
        r.kind == ProofKind::ReviewSignOff
            && r.runner_role == RoleId::VisualCritic
            && !is_builder_member(ctx.builders, &r.runner)
            && matches_head(r.commit_sha.as_deref(), ctx.current_head_sha)
    })
}

fn eval_visual_waiver(
    ctx: &CompletionGateContext<'_>,
    always_visual_qa: bool,
    id: &'static str,
    label: &'static str,
    trig: &str,
    stale_waiver: &mut bool,
) -> Option<Obligation> {
    if always_visual_qa {
        return None;
    }
    let waiver = ctx.visual_waiver?;
    let trimmed_reason = validate_visual_waiver(&waiver.reason).ok()?;
    let anchored_sha = waiver
        .commit_sha
        .as_deref()
        .map(str::trim)
        .filter(|sha| !sha.is_empty());
    if matches_head(anchored_sha, ctx.current_head_sha) {
        return Some(Obligation::simple(
            ProofKind::VisualQa,
            id,
            label,
            false,
            ObligationStatus::NotRequired,
            trig,
            format!("Waived by coordinator: {trimmed_reason}"),
        ));
    }
    if anchored_sha.is_some() {
        *stale_waiver = true;
    }
    None
}

fn visual_unmet_status(
    ctx: &CompletionGateContext<'_>,
    always_visual_qa: bool,
    on_head: Option<&super::ProofRecord>,
    critic_signoff_on_head: Option<&super::ProofRecord>,
    stale_waiver: bool,
) -> ObligationStatus {
    if on_head.is_some_and(|r| !r.passed) || critic_signoff_on_head.is_some_and(|r| !r.passed) {
        return ObligationStatus::Failed;
    }
    let has_prior_vqa = ctx.ledger.proofs.iter().any(|r| {
        r.kind == ProofKind::VisualQa
            && is_independent_qa_role(r.runner_role)
            && !is_builder_member(ctx.builders, &r.runner)
            && r.passed
            && !r.visual_screenshots().is_empty()
    });
    let has_prior_critic_signoff = !always_visual_qa
        && ctx.ledger.proofs.iter().any(|r| {
            r.kind == ProofKind::ReviewSignOff
                && r.runner_role == RoleId::VisualCritic
                && !is_builder_member(ctx.builders, &r.runner)
                && r.passed
        });
    if has_prior_vqa || has_prior_critic_signoff || stale_waiver {
        ObligationStatus::Stale
    } else {
        ObligationStatus::Pending
    }
}

pub(super) fn eval_formal(
    ctx: &CompletionGateContext<'_>,
    blockers: &mut Vec<GateBlocker>,
) -> Option<Obligation> {
    const ID: &str = "formal_verification";
    const LABEL: &str = "Formal TLA+/TLC Model Check";
    let required = (ctx.workflow_mode.gates().pdd_specs && ctx.proof_tier == ProofTier::Formal)
        || ctx.formal_files_changed;
    let runs = ctx.ledger.formal_check_runs();
    if !required && runs.is_empty() {
        return None;
    }

    let trig = if ctx.proof_tier == ProofTier::Formal && ctx.workflow_mode.gates().pdd_specs {
        "preset is formal"
    } else if ctx.formal_files_changed {
        ".swarm/formal/** files changed in run diff"
    } else {
        "optional formal check recorded"
    };

    let status = evaluate_formal_runs(&runs, ctx.current_head_sha);
    if status.passed {
        let latest = ctx.ledger.proofs.iter().rev().find(|r| {
            r.kind == ProofKind::FormalModel
                && r.passed
                && matches_head(r.commit_sha.as_deref(), ctx.current_head_sha)
        });
        return Some(Obligation::with_record(
            ProofKind::FormalModel,
            ID,
            LABEL,
            required,
            ObligationStatus::Pass,
            trig,
            status.detail,
            latest,
        ));
    }
    if !required {
        return None;
    }

    let ob_status = if runs
        .iter()
        .any(|r| matches_head(r.head_sha.as_deref(), ctx.current_head_sha) && !r.is_passing())
    {
        ObligationStatus::Failed
    } else if runs.iter().any(FormalCheckRun::is_passing) {
        ObligationStatus::Stale
    } else {
        ObligationStatus::Pending
    };
    let detail = format!(
        "{} Spawn a dedicated `@formal-verifier` (`role: \"formal-verifier\"`, `workspace: \"inherit\"`) to own `.swarm/formal/**` (never assign `.swarm/formal/**` to `@builder` or overload `@reviewer`), run `run_formal_check` on final `HEAD` with a broken variant (and named-only ESM exports in `.view.mjs`, never `export default`), and record whole-run sign-off (`verify{{action:\"record_signoff\", whole_run:true, ...}}`).",
        status.detail
    );
    blockers.push(GateBlocker {
        code: "formal_verification_required".to_owned(),
        title: "Formal TLA+/TLC verification not satisfied".to_owned(),
        detail: detail.clone(),
    });
    Some(Obligation::simple(
        ProofKind::FormalModel,
        ID,
        LABEL,
        true,
        ob_status,
        trig,
        detail,
    ))
}

pub(super) fn eval_benchmark(
    ctx: &CompletionGateContext<'_>,
    blockers: &mut Vec<GateBlocker>,
) -> Option<Obligation> {
    const ID: &str = "benchmark";
    const LABEL: &str = "Performance Benchmark";
    let required = ctx.bench_files_changed || ctx.benchmark_opt_in;
    let runs = ctx.ledger.benchmark_runs();
    if !required && runs.is_empty() {
        return None;
    }

    if !required {
        let latest_run = runs.last()?;
        if !latest_run.satisfies_gate(ctx.current_head_sha) {
            return None;
        }
        let latest_rec = ctx.ledger.proofs.iter().rev().find(|r| {
            r.kind == ProofKind::Benchmark
                && r.benchmark_run()
                    .is_some_and(|run| run.satisfies_gate(ctx.current_head_sha))
        });
        return Some(Obligation::with_record(
            ProofKind::Benchmark,
            ID,
            LABEL,
            false,
            ObligationStatus::Pass,
            "optional benchmark passed on HEAD",
            latest_run.summary.clone(),
            latest_rec,
        ));
    }

    let trig = match (ctx.bench_files_changed, ctx.benchmark_opt_in) {
        (true, true) => ".swarm/bench/** files changed and benchmark gate enabled",
        (true, false) => ".swarm/bench/** files changed in run diff",
        (false, true) => "benchmark gate enabled (project.benchmarks or run benchmark_required)",
        (false, false) => "optional benchmark recorded",
    };
    let status = evaluate_benchmark_runs(ctx.discovered_benchmarks, &runs, ctx.current_head_sha);
    if status.passed {
        let latest = ctx.ledger.proofs.iter().rev().find(|r| {
            r.kind == ProofKind::Benchmark
                && r.benchmark_run()
                    .is_some_and(|run| run.satisfies_gate(ctx.current_head_sha))
        });
        return Some(Obligation::with_record(
            ProofKind::Benchmark,
            ID,
            LABEL,
            true,
            ObligationStatus::Pass,
            trig,
            status.detail,
            latest,
        ));
    }

    let ob_status = if runs.iter().any(|r| {
        matches_head(r.head_sha.as_deref(), ctx.current_head_sha)
            && !r.satisfies_gate(ctx.current_head_sha)
    }) {
        ObligationStatus::Failed
    } else if runs.iter().any(|r| r.satisfies_gate(None)) {
        ObligationStatus::Stale
    } else {
        ObligationStatus::Pending
    };
    let detail = format!(
        "{} An independent @qa or verifier (distinct from @builder) must run `run_benchmark` on HEAD with >= {MIN_BENCHMARK_TRIALS} trials, 0 errors, no regression, clean teardown/git, and a complete Explain-the-Number note (`workload`, `dominant_limiter`, `measurement_hygiene`).",
        status.detail
    );
    blockers.push(GateBlocker {
        code: "benchmark_required".to_owned(),
        title: "Performance benchmark verification not satisfied".to_owned(),
        detail: detail.clone(),
    });
    Some(Obligation::simple(
        ProofKind::Benchmark,
        ID,
        LABEL,
        true,
        ob_status,
        trig,
        detail,
    ))
}

pub(super) fn eval_signoff(
    ctx: &CompletionGateContext<'_>,
    blockers: &mut Vec<GateBlocker>,
) -> Obligation {
    const ID: &str = "qa_signoff";
    const LABEL: &str = "Independent QA & Review";
    const TRIG: &str = "every live builder tip approved & merged; zero unreviewed commits";

    let mut missing: Vec<String> = ctx
        .tickets
        .iter()
        .filter(|t| !t.merged && !t.has_builder)
        .map(|t| format!("ticket {} was added but never started", t.id))
        .collect();
    let mut rejected = false;

    match latest_word(ctx.ledger, ctx.builders, None, ctx.current_head_sha) {
        Some(s) if s.passed && missing.is_empty() => {
            return Obligation::with_record(
                ProofKind::ReviewSignOff,
                ID,
                LABEL,
                true,
                ObligationStatus::Pass,
                TRIG,
                format!(
                    "Whole run approved at HEAD by @{} ({}): {}",
                    s.runner,
                    s.runner_role.as_str(),
                    s.summary
                ),
                Some(s),
            );
        }
        Some(s) if s.passed => {}
        Some(s) => {
            rejected = true;
            missing.push(format!(
                "the whole run (rejected at HEAD by @{}: {})",
                s.runner, s.summary
            ));
        }
        None => {}
    }

    let (approved, last_approver) = collect_builder_signoffs(ctx, &mut missing);

    if missing.is_empty() && !approved.is_empty() {
        if ctx.tickets.len() <= 1 {
            return Obligation::with_record(
                ProofKind::ReviewSignOff,
                ID,
                LABEL,
                true,
                ObligationStatus::Pass,
                TRIG,
                format!("Approved: {}", approved.join(", ")),
                last_approver,
            );
        }
        missing.push(format!(
            "the final review of the whole run (every live builder is approved and merged: {})",
            approved.join(", ")
        ));
    }

    let detail = signoff_blocker_detail(ctx, &missing);
    blockers.push(GateBlocker {
        code: "independent_signoff_required".to_owned(),
        title: "Independent QA / Reviewer sign-off missing".to_owned(),
        detail: detail.clone(),
    });
    Obligation::simple(
        ProofKind::ReviewSignOff,
        ID,
        LABEL,
        true,
        if rejected {
            ObligationStatus::Failed
        } else {
            ObligationStatus::Pending
        },
        TRIG,
        detail,
    )
}

fn collect_builder_signoffs<'a>(
    ctx: &'a CompletionGateContext<'_>,
    missing: &mut Vec<String>,
) -> (Vec<String>, Option<&'a super::ProofRecord>) {
    let (mut approved, mut last_approver) = (Vec::new(), None);
    for b in ctx.builders {
        let short = b.tip.as_deref().map_or("?", |t| t.get(..8).unwrap_or(t));
        match latest_word(ctx.ledger, ctx.builders, Some(&b.name), b.tip.as_deref())
            .filter(|s| s.passed)
        {
            Some(s) if b.merged => {
                approved.push(format!("@{} by @{}", b.name, s.runner));
                last_approver = Some(s);
            }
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
    (approved, last_approver)
}

fn signoff_blocker_detail(ctx: &CompletionGateContext<'_>, missing: &[String]) -> String {
    if missing.is_empty() {
        return "An independent @qa, @reviewer, @visual-critic, or @formal-verifier (distinct from @builder) must record approval via `verify{action:\"record_signoff\", approved:true, summary:...}`.".to_owned();
    }
    format!(
        "Each builder's current commit needs an independent approval (`verify{{action:\"record_signoff\", member:\"<builder>\", approved:true, summary:...}}`) and must be merged into HEAD{} Waiting on: {}",
        if ctx.tickets.len() > 1 {
            "; then, because this run has more than one ticket, a verifier on no ticket must review the whole run over `base..HEAD` and sign it at HEAD with `verify{action:\"record_signoff\", whole_run:true, approved:true, summary:...}`."
        } else {
            ", or one whole-run approval at HEAD."
        },
        missing.join("; ")
    )
}

pub(super) fn evaluate_unreviewed_commits(
    ctx: &CompletionGateContext<'_>,
    blockers: &mut Vec<GateBlocker>,
) {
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
            "Commit(s) {}{more} on HEAD were committed or merged outside the merge queue, and no approval covers them. A verifier who is on no ticket must review the whole run and sign it at HEAD with `verify{{action:\"record_signoff\", whole_run:true, approved:true, summary:...}}`.",
            shown.join(", ")
        ),
    });
}
