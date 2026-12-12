//! Pure orthogonal obligation computation and completion-gate evaluation.

use crate::core::pdd::PddSpec;
use crate::core::types::WorkflowMode;

use super::surface_evals::{
    eval_benchmark, eval_blast_radius, eval_formal, eval_pack, eval_signoff, eval_visual,
    evaluate_unreviewed_commits,
};
use super::{
    CompletionGateContext, CompletionGateResult, GateBlocker, GateCheckView, MIN_GATE_OVERRIDE_LEN,
    Obligation, ObligationStatus, ProofDetail, ProofKind, ProofRecord, is_builder_member,
    is_independent_qa_role, matches_head,
};

/// Computes all orthogonal verification obligations and their live statuses for `ctx`.
pub fn compute_obligations(ctx: &CompletionGateContext<'_>) -> Vec<Obligation> {
    let mut blockers = Vec::new();
    compute_obligations_inner(ctx, &mut blockers)
}

/// Evaluates all orthogonal verification obligations and produces [`CompletionGateResult`].
pub fn evaluate_obligations(ctx: &CompletionGateContext<'_>) -> CompletionGateResult {
    if !ctx.has_builders
        && ctx.changed_files_count == 0
        && !ctx.formal_files_changed
        && !ctx.bench_files_changed
        && !ctx.benchmark_opt_in
    {
        let checks = vec![GateCheckView {
            id: "noop".to_owned(),
            label: "No code edits required".to_owned(),
            status: "pass".to_owned(),
            detail: "No builders ran and no files were changed.".to_owned(),
        }];
        return CompletionGateResult {
            passed: true,
            overridden: false,
            override_reason: None,
            blockers: Vec::new(),
            checks,
            obligations: Vec::new(),
        };
    }

    let mut blockers = Vec::new();
    let obligations = compute_obligations_inner(ctx, &mut blockers);
    evaluate_unreviewed_commits(ctx, &mut blockers);

    let checks: Vec<GateCheckView> = obligations
        .iter()
        .map(|ob| GateCheckView {
            id: ob.id.clone(),
            label: ob.label.clone(),
            status: ob.status.as_check_status().to_owned(),
            detail: ob.detail.clone(),
        })
        .collect();

    if blockers.is_empty() {
        return CompletionGateResult {
            passed: true,
            overridden: false,
            override_reason: None,
            blockers,
            checks,
            obligations,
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
            obligations,
        };
    }

    CompletionGateResult {
        passed: false,
        overridden: false,
        override_reason: None,
        blockers,
        checks,
        obligations,
    }
}

fn compute_obligations_inner(
    ctx: &CompletionGateContext<'_>,
    blockers: &mut Vec<GateBlocker>,
) -> Vec<Obligation> {
    let mut out = Vec::new();
    let pdd_active = ctx.workflow_mode.gates().pdd_specs && ctx.proof_tier.requires_pdd();

    out.push(eval_full_check(ctx, blockers));
    out.push(eval_spec_tests(ctx, pdd_active, blockers));
    if pdd_active {
        if let Some(mut_ob) = eval_mutation(ctx, blockers) {
            out.push(mut_ob);
        }
        out.push(eval_blast_radius(ctx, blockers));
    }
    if pdd_active || !ctx.ledger.verification_pack_runs().is_empty() {
        out.push(eval_pack(ctx, pdd_active, blockers));
    }
    if let Some(vis_ob) = eval_visual(ctx, blockers) {
        out.push(vis_ob);
    }
    if let Some(formal_ob) = eval_formal(ctx, blockers) {
        out.push(formal_ob);
    }
    if let Some(bench_ob) = eval_benchmark(ctx, blockers) {
        out.push(bench_ob);
    }
    out.push(eval_signoff(ctx, blockers));
    out
}

fn eval_full_check(ctx: &CompletionGateContext<'_>, blockers: &mut Vec<GateBlocker>) -> Obligation {
    const ID: &str = "run_check";
    const LABEL: &str = "Build & Automated Checks";
    const TRIG: &str = "always required on HEAD";

    let mut saw_fast_on_head = false;
    let mut latest_fail_on_head: Option<&ProofRecord> = None;
    let mut passing_other_head = false;

    for r in ctx
        .ledger
        .proofs
        .iter()
        .rev()
        .filter(|r| r.kind == ProofKind::FullCheck)
    {
        let on_head = matches_head(r.commit_sha.as_deref(), ctx.current_head_sha);
        let ProofDetail::FullCheck {
            mode,
            clean_commit,
            on_repo_root,
        } = r.detail
        else {
            continue;
        };
        if on_head {
            if !r.passed {
                latest_fail_on_head.get_or_insert(r);
                continue;
            }
            if mode.is_full() && (clean_commit || on_repo_root || ctx.current_head_sha.is_none()) {
                if latest_fail_on_head.is_none() {
                    return Obligation::with_record(
                        ProofKind::FullCheck,
                        ID,
                        LABEL,
                        true,
                        ObligationStatus::Pass,
                        TRIG,
                        "Full build, lints, boundaries, and tests passed on current HEAD.",
                        Some(r),
                    );
                }
            } else if !mode.is_full() && latest_fail_on_head.is_none() {
                saw_fast_on_head = true;
            }
        } else if r.passed && mode.is_full() && (clean_commit || on_repo_root) {
            passing_other_head = true;
        }
    }

    let (status, detail) = if latest_fail_on_head.is_some() {
        (
            ObligationStatus::Failed,
            "Latest `run_check` on HEAD failed; fix errors and run full `run_check` (mode: \"full\") before closing.",
        )
    } else if saw_fast_on_head {
        (
            ObligationStatus::Pending,
            "Only a `fast` check passed on HEAD; run full `run_check` (mode: \"full\") before closing.",
        )
    } else if passing_other_head {
        (
            ObligationStatus::Stale,
            "Code changed since last green full `run_check`; re-run full `run_check` on HEAD.",
        )
    } else {
        (
            ObligationStatus::Pending,
            "Run full `run_check` (mode: \"full\") and confirm status is `pass` before closing.",
        )
    };

    blockers.push(GateBlocker {
        code: "check_required".to_owned(),
        title: "Full build & static checks not verified on HEAD".to_owned(),
        detail: detail.to_owned(),
    });
    Obligation::with_record(
        ProofKind::FullCheck,
        ID,
        LABEL,
        true,
        status,
        TRIG,
        detail,
        latest_fail_on_head,
    )
}

fn eval_spec_tests(
    ctx: &CompletionGateContext<'_>,
    pdd_active: bool,
    blockers: &mut Vec<GateBlocker>,
) -> Obligation {
    const ID: &str = "spec_tests";
    const LABEL: &str = "Specs & Contract Tests";

    if !pdd_active {
        let status = if ctx.specs.is_empty() {
            ObligationStatus::NotRequired
        } else if ctx.specs.iter().all(PddSpec::is_locked) {
            ObligationStatus::Pass
        } else {
            ObligationStatus::Pending
        };
        let detail = match ctx.workflow_mode {
            WorkflowMode::DesignIteration => {
                "Design iteration mode uses a lightweight UX/Visual contract."
            }
            WorkflowMode::QuickFix => "Quick-fix mode uses repro test + checks + QA sign-off.",
            WorkflowMode::Standard => "Preset is set to fast (no upfront spec lock).",
        };
        let trig = format!(
            "not required in {} / {}",
            ctx.workflow_mode.as_str(),
            ctx.proof_tier.as_str()
        );
        return Obligation::simple(ProofKind::SpecTests, ID, LABEL, false, status, trig, detail);
    }

    let trig = format!(
        "preset '{}' in standard mode requires locked specs + passing SpecTests on HEAD",
        ctx.proof_tier.as_str()
    );
    if ctx.specs.is_empty() {
        let detail = format!(
            "Preset '{}' requires at least one Full-Scope PDD spec submitted, approved by an independent reviewer, and locked via `pdd` before closing.",
            ctx.proof_tier.as_str()
        );
        blockers.push(GateBlocker {
            code: "pdd_spec_missing".to_owned(),
            title: "No PDD specification registered".to_owned(),
            detail: detail.clone(),
        });
        return Obligation::simple(
            ProofKind::SpecTests,
            ID,
            LABEL,
            true,
            ObligationStatus::Pending,
            trig,
            detail,
        );
    }

    let unlocked: Vec<&str> = ctx
        .specs
        .iter()
        .filter(|s| !s.is_locked())
        .map(|s| s.spec_id.as_str())
        .collect();
    let unlocked_detail = if unlocked.is_empty() {
        None
    } else {
        let detail = format!(
            "PDD spec(s) not yet locked (need reviewer sign-off + `lock_spec`): {}. Unlocked drafts that were superseded can be revised in place with `submit_spec`, cleared via `supersedes`, or removed with `pdd{{action:\"withdraw_spec\", spec_id:\"...\"}}`.",
            unlocked.join(", ")
        );
        blockers.push(GateBlocker {
            code: "pdd_spec_unlocked".to_owned(),
            title: "PDD spec(s) are not locked".to_owned(),
            detail: detail.clone(),
        });
        Some(detail)
    };

    let locked_specs: Vec<&crate::core::pdd::PddSpec> =
        ctx.specs.iter().filter(|s| s.is_locked()).collect();
    if locked_specs.is_empty() {
        let detail = unlocked_detail.unwrap_or_default();
        return Obligation::simple(
            ProofKind::SpecTests,
            ID,
            LABEL,
            true,
            ObligationStatus::Pending,
            trig,
            detail,
        );
    }

    let locked_ob = eval_locked_spec_tests(ctx, &locked_specs, &trig, blockers);
    if let Some(unlocked_msg) = unlocked_detail {
        let status = if locked_ob.status == ObligationStatus::Pass {
            ObligationStatus::Pending
        } else {
            locked_ob.status
        };
        let detail = if locked_ob.status == ObligationStatus::Pass {
            unlocked_msg
        } else {
            format!("{unlocked_msg} {}", locked_ob.detail)
        };
        return Obligation::simple(ProofKind::SpecTests, ID, LABEL, true, status, trig, detail);
    }
    locked_ob
}

fn eval_locked_spec_tests(
    ctx: &CompletionGateContext<'_>,
    locked_specs: &[&crate::core::pdd::PddSpec],
    trig: &str,
    blockers: &mut Vec<GateBlocker>,
) -> Obligation {
    const ID: &str = "spec_tests";
    const LABEL: &str = "Specs & Contract Tests";

    let (mut missing, mut any_failed, mut any_stale, mut last_pass) =
        (Vec::new(), false, false, None);
    for spec in locked_specs {
        let on_head = ctx.ledger.proofs.iter().rev().find(|r| {
            r.kind == ProofKind::SpecTests
                && is_independent_qa_role(r.runner_role)
                && !is_builder_member(ctx.builders, &r.runner)
                && r.spec_id() == Some(spec.spec_id.as_str())
                && matches_head(r.commit_sha.as_deref(), ctx.current_head_sha)
        });
        match on_head {
            Some(r) if r.passed => {
                last_pass.get_or_insert(r);
            }
            Some(_) => {
                any_failed = true;
                missing.push(format!("{} (failed on HEAD)", spec.spec_id));
            }
            None => {
                let stale = ctx.ledger.proofs.iter().rev().any(|r| {
                    r.kind == ProofKind::SpecTests
                        && r.passed
                        && is_independent_qa_role(r.runner_role)
                        && !is_builder_member(ctx.builders, &r.runner)
                        && r.spec_id() == Some(spec.spec_id.as_str())
                });
                if stale {
                    any_stale = true;
                    missing.push(format!("{} (stale commit)", spec.spec_id));
                } else {
                    missing.push(spec.spec_id.clone());
                }
            }
        }
    }

    if missing.is_empty() {
        let detail = format!(
            "{} locked spec(s) verified by executed spec tests on HEAD.",
            locked_specs.len()
        );
        return Obligation::with_record(
            ProofKind::SpecTests,
            ID,
            LABEL,
            true,
            ObligationStatus::Pass,
            trig,
            detail,
            last_pass,
        );
    }

    let status = if any_failed {
        ObligationStatus::Failed
    } else if any_stale {
        ObligationStatus::Stale
    } else {
        ObligationStatus::Pending
    };
    let detail = format!(
        "An independent @qa or @reviewer (distinct from @builder) must run spec tests on HEAD via `verify{{action:\"run_spec_tests\", spec_id:\"...\", member?:\"<builder>\"}}` for: {}",
        missing.join(", ")
    );
    blockers.push(GateBlocker {
        code: "spec_tests_required".to_owned(),
        title: "Locked PDD spec tests not verified on HEAD".to_owned(),
        detail: detail.clone(),
    });
    Obligation::simple(ProofKind::SpecTests, ID, LABEL, true, status, trig, detail)
}

fn eval_mutation(
    ctx: &CompletionGateContext<'_>,
    blockers: &mut Vec<GateBlocker>,
) -> Option<Obligation> {
    let min_kill = ctx.min_mutation_kill_rate?;
    if ctx.specs.is_empty() {
        return None;
    }
    let trig = format!("project.mutation_testing = true (min kill rate {min_kill}%)");
    let (mut gaps, mut any_failed, mut any_stale, mut last_pass) = (Vec::new(), false, false, None);

    for spec in ctx.specs {
        let on_head = ctx.ledger.proofs.iter().rev().find(|r| {
            r.kind == ProofKind::MutationCheck
                && is_independent_qa_role(r.runner_role)
                && !is_builder_member(ctx.builders, &r.runner)
                && r.spec_id() == Some(spec.spec_id.as_str())
                && matches_head(r.commit_sha.as_deref(), ctx.current_head_sha)
        });
        if let Some(r) = on_head {
            let rate = match r.detail {
                ProofDetail::MutationCheck { kill_rate_pct, .. } => kill_rate_pct,
                _ => 0,
            };
            if r.passed && rate >= min_kill {
                last_pass.get_or_insert(r);
            } else {
                any_failed = true;
                gaps.push(format!(
                    "{} (mutation kill rate {rate}% < required {min_kill}%)",
                    spec.spec_id
                ));
            }
        } else {
            if ctx.ledger.proofs.iter().rev().any(|r| {
                r.kind == ProofKind::MutationCheck
                    && r.passed
                    && r.spec_id() == Some(spec.spec_id.as_str())
            }) {
                any_stale = true;
            }
            gaps.push(format!(
                "{} (mutation testing is on but no kill rate >= {min_kill}% was recorded on HEAD)",
                spec.spec_id
            ));
        }
    }

    if gaps.is_empty() {
        return Some(Obligation::with_record(
            ProofKind::MutationCheck,
            "mutation_check",
            "Mutation Testing",
            true,
            ObligationStatus::Pass,
            trig,
            format!("Mutation kill rate >= {min_kill}% verified on HEAD."),
            last_pass,
        ));
    }

    let status = if any_failed {
        ObligationStatus::Failed
    } else if any_stale {
        ObligationStatus::Stale
    } else {
        ObligationStatus::Pending
    };
    let detail = format!(
        "Record mutation kill rate >= {min_kill}% on HEAD via `verify{{action:\"run_spec_tests\", spec_id, mutation_kill_rate_pct:...}}` for: {}",
        gaps.join("; ")
    );
    blockers.push(GateBlocker {
        code: "mutation_check_required".to_owned(),
        title: "Mutation testing threshold not satisfied".to_owned(),
        detail: detail.clone(),
    });
    Some(Obligation::simple(
        ProofKind::MutationCheck,
        "mutation_check",
        "Mutation Testing",
        true,
        status,
        trig,
        detail,
    ))
}
