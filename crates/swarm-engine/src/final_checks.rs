//! `RunBaselineCheck` and `RunFinalChecks`: full check, locked spec tests and required
//! project checks on `run-root` through the one check definition. Final checks run every
//! unsatisfied check in one pass and deliver all outcomes as one `FinalChecksCompleted`
//! batch so `@coordinator` sees every failure at once with no post-send snapshot race.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use swarm_checks::{CheckContext, integrity_failure};

use swarm_core::gates::{
    ProofKind, gate_for, has_approved_gate_override, latest_proof_passed, latest_proof_satisfied,
};
use swarm_core::ids::{CommitSha, TreeOid};
use swarm_core::ports::{CheckOutcome, CheckStatus};
use swarm_core::scheduler::{FinalCheckOutcome, RunSnapshot, SchedulerEvent};
use swarm_core::spec::SpecRecord;
use swarm_git::tree::hash_spec_files;

use crate::context::{RunCtx, hub_actor};
use crate::error::EngineError;
use crate::spec_locks::{SpecLock, lock_violations, locked_hashes_at, spec_locks};
use crate::time::now_utc;

mod subtests;

fn check_satisfied(snap: &RunSnapshot, tree: &TreeOid, kind: &ProofKind) -> bool {
    if snap.delivery_scope.is_some() {
        return snap.exact_final_proof(kind).is_some();
    }
    let passed = if *kind == ProofKind::FullCheck && snap.baseline.is_proceeded() {
        latest_proof_satisfied(&snap.proofs, |p| {
            p.kind == *kind && p.code_tree_oid == *tree
        })
    } else {
        latest_proof_passed(&snap.proofs, |p| {
            p.kind == *kind && p.code_tree_oid == *tree
        })
    };
    passed
        || gate_for(kind).is_some_and(|gate| {
            has_approved_gate_override(&snap.decisions, &snap.run_id, tree, &gate)
        })
}

/// Runs `work` inside a throwaway detached check worktree at `commit`, always cleaning it up
/// afterwards (logging and leaving for end-of-run cleanup on error).
pub(crate) async fn in_check_worktree<T, F, Fut>(
    ctx: &RunCtx,
    label: &str,
    commit: &CommitSha,
    work: F,
) -> Result<T, EngineError>
where
    F: FnOnce(PathBuf) -> Fut,
    Fut: Future<Output = Result<T, EngineError>>,
{
    let check_wt = ctx.workspaces.create_check_worktree(label, commit).await?;
    let result = work(check_wt.path().to_path_buf()).await;
    if let Err(err) = check_wt.cleanup().await {
        tracing::warn!(
            run = %ctx.run_id,
            label,
            %err,
            "cannot clean up check worktree; leaving for end-of-run cleanup"
        );
    }
    result
}

/// `RunBaselineCheck`: runs the repo's full check on the untouched base commit (reusing the
/// tree-keyed check cache unless `uncached` is requested by an explicit re-run) before any
/// agent turn is spent.
pub(crate) async fn run_baseline(
    ctx: &Arc<RunCtx>,
    head: &CommitSha,
    tree: &TreeOid,
    uncached: bool,
) -> Result<(), EngineError> {
    let outcome = in_check_worktree(ctx, "baseline", head, |worktree| async move {
        let check = ctx.check_ctx(&worktree, head).await?;
        if &check.code_tree_oid != tree {
            tracing::debug!(run = %ctx.run_id, "run-root moved before baseline check");
            return Ok(None);
        }
        if uncached {
            ctx.checks.cache().invalidate(tree, &ProofKind::FullCheck);
        }
        let snap = ctx.snap();
        let before = if let Some(tests) = snap.characterization() {
            Some(characterize(ctx, &check, tests).await?)
        } else {
            None
        };
        let mut full = ctx.checks.run_full_check(&check).await?;
        if let Some(suite) = before {
            full = combine_outcomes(&check, ProofKind::FullCheck, &[full, suite.clone()], None);
            full.summary.push_str(swarm_core::delivery::EQUIVALENCE);
            full.summary.push_str(&suite.summary);
        }
        Ok(Some(full))
    })
    .await?;
    let Some(outcome) = outcome else {
        return Ok(());
    };
    ctx.send(SchedulerEvent::BaselineChecked {
        commit_sha: outcome.commit_sha,
        code_tree_oid: outcome.code_tree_oid,
        actor: hub_actor()?,
        status: outcome.status,
        summary: outcome.summary,
        output: outcome.output_excerpt,
        duration_ms: outcome.duration_ms,
        env_keys: outcome.env_keys,
        failure_signature: outcome.failure_signature,
        timestamp_utc: now_utc(),
    });
    Ok(())
}

pub(crate) async fn run(
    ctx: &Arc<RunCtx>,
    head: &CommitSha,
    tree: &TreeOid,
    required_project_checks: &[String],
    force_kind: Option<&ProofKind>,
) -> Result<(), EngineError> {
    let results = in_check_worktree(ctx, "final", head, |worktree| async move {
        let check = ctx.check_ctx(&worktree, head).await?;
        if &check.code_tree_oid != tree {
            tracing::debug!(run = %ctx.run_id, "run-root moved; a newer final check pass follows");
            return Ok(None);
        }
        if let Some(kind) = force_kind {
            ctx.checks.cache().invalidate(tree, kind);
        }
        let recounted = subtests::recheck(ctx, &ctx.snap(), head).await?;
        if recounted {
            ctx.checks.cache().invalidate(tree, &ProofKind::SpecTests);
            ctx.checks.cache().invalidate(tree, &ProofKind::FullCheck);
        }
        // `check.changed_files` is the run's whole diff (`base..head`).
        let triggered = ctx.shared.project_checks.triggered_checks(&check).await?;
        let added: Vec<String> = triggered
            .into_iter()
            .filter(|id| !required_project_checks.contains(id))
            .collect();
        if !added.is_empty() {
            // Applied before the batch below (same channel), so completion waits for them.
            ctx.send(SchedulerEvent::RequiredChecksUpdated {
                check_ids: added.clone(),
            });
        }
        let snap = ctx.snap();
        let forced = |kind: &ProofKind| {
            force_kind == Some(kind)
                || (recounted && matches!(kind, ProofKind::FullCheck | ProofKind::SpecTests))
        };
        let mut results = Vec::new();
        if let Some(tests) = snap.characterization()
            && (forced(&ProofKind::SpecTests)
                || !check_satisfied(&snap, tree, &ProofKind::SpecTests))
        {
            results.push(into_result(characterize(ctx, &check, tests).await?)?);
        }
        if forced(&ProofKind::FullCheck) || !check_satisfied(&snap, tree, &ProofKind::FullCheck) {
            results.push(into_result(ctx.checks.run_full_check(&check).await?)?);
        }
        if snap.requires_independent_spec()
            && (forced(&ProofKind::SpecTests)
                || !check_satisfied(&snap, tree, &ProofKind::SpecTests))
        {
            let hashes = locked_hashes_at(ctx.repo_path(), &snap, head).await?;
            let locks = spec_locks(ctx.repo_path(), &snap, head).await;
            let broken = lock_violations(&locks, &hashes);
            let outcome = if broken.is_empty() {
                let specs: Vec<SpecRecord> = locks
                    .into_iter()
                    .filter_map(SpecLock::into_approved)
                    .collect();
                spec_tests(ctx, &check, &worktree, &specs, &hashes).await?
            } else {
                integrity_failure(head, tree, &broken.join("; "))
            };
            results.push(into_result(outcome)?);
        }
        for id in required_project_checks.iter().chain(&added) {
            let kind = ProofKind::ProjectCheck(id.clone());
            if !forced(&kind) && check_satisfied(&snap, tree, &kind) {
                continue;
            }
            results.push(into_result(
                ctx.checks.run_project_check(&check, id).await?,
            )?);
        }
        Ok(Some(results))
    })
    .await?;
    let Some(results) = results else {
        return Ok(());
    };
    ctx.submit(SchedulerEvent::FinalChecksCompleted { results })
        .await?;
    ctx.refresh_progress().await;
    Ok(())
}

// Run the owner's pre-existing characterization suite on the untouched
// base and again on the final revision. Even same-tree commits require a
// fresh observation. Commands are selected by the normal check environment.
async fn characterize(
    ctx: &RunCtx,
    check: &CheckContext,
    tests: &BTreeMap<String, String>,
) -> Result<CheckOutcome, EngineError> {
    let paths = tests.keys().cloned().collect::<Vec<_>>();
    let hashes = hash_spec_files(ctx.repo_path(), check.commit_sha.as_str(), &paths).await?;
    for (file, oid) in tests {
        if hashes.get(file).map(CommitSha::as_str) != Some(oid.as_str())
            || !tokio::fs::symlink_metadata(check.worktree_path.join(file))
                .await
                .is_ok_and(|s| s.is_file())
        {
            return Err(EngineError::Conflict(
                "approved characterization test is missing or changed".into(),
            ));
        }
    }
    let commands = ctx.spec_test_commands(&check.worktree_path, &paths)?;
    if commands.is_empty() {
        return Err(EngineError::Preflight(
            "missing independent test command".into(),
        ));
    }
    let mut outcomes = Vec::new();
    for command in commands {
        ctx.checks
            .cache()
            .invalidate(&check.code_tree_oid, &ProofKind::SpecTests);
        let mut run = ctx
            .checks
            .run_spec_tests(check, &[], &BTreeMap::new(), &command, 1)
            .await?;
        if run.status == CheckStatus::Passed && !run.summary.ends_with(", 0 failed") {
            run.status = CheckStatus::Failed;
        }
        outcomes.push(run);
    }
    Ok(combine_outcomes(
        check,
        ProofKind::SpecTests,
        &outcomes,
        None,
    ))
}

/// Locked spec tests, one run per test command the specs' files need (cargo for `.rs`,
/// `swift test` for `.swift`, …), folded into one `SpecTests` outcome. The caller has checked
/// the integrity of every locked spec.
async fn spec_tests(
    ctx: &RunCtx,
    check: &CheckContext,
    worktree: &Path,
    specs: &[SpecRecord],
    hashes: &BTreeMap<String, String>,
) -> Result<CheckOutcome, EngineError> {
    let mut groups: Vec<(Vec<String>, Vec<SpecRecord>)> = Vec::new();
    for spec in specs {
        let cmds = ctx.spec_test_commands(worktree, &spec.test_paths)?;
        let single = cmds.len() == 1;
        for cmd in cmds {
            // A red test ran its command's whole suite, so the largest is a safe floor. A
            // multi-language spec's red total spans several commands, so it sets no floor.
            // ponytail: per-command red totals would let it set one.
            let mut floored = spec.clone();
            if !single {
                floored.red_test = None;
            }
            match groups.iter_mut().find(|(c, _)| *c == cmd) {
                Some((_, group)) => group.push(floored),
                None => groups.push((cmd, vec![floored])),
            }
        }
    }
    if groups.is_empty() {
        let cmd = ctx.spec_test_command()?;
        return Ok(ctx
            .checks
            .run_spec_tests(check, specs, hashes, cmd, 0)
            .await?);
    }
    let mut outcomes = Vec::with_capacity(groups.len());
    for (cmd, group) in &groups {
        let min_tests = group
            .iter()
            .filter_map(|s| s.red_test.as_ref().map(|r| r.total_tests))
            .max()
            .unwrap_or(0);
        let min_tests = usize::try_from(min_tests).unwrap_or(usize::MAX);
        let outcome = ctx
            .checks
            .run_spec_tests(check, group, hashes, cmd, min_tests)
            .await?;
        outcomes.push(outcome);
    }
    Ok(combine_outcomes(
        check,
        ProofKind::SpecTests,
        &outcomes,
        None,
    ))
}

/// Folds per-command outcomes into one: worst status wins unless `status_override` is given;
/// summaries and excerpts are joined, durations summed.
pub(crate) fn combine_outcomes(
    check: &CheckContext,
    kind: ProofKind,
    outcomes: &[CheckOutcome],
    status_override: Option<CheckStatus>,
) -> CheckOutcome {
    if status_override.is_none()
        && let [only] = outcomes
    {
        return only.clone();
    }
    let status = status_override.unwrap_or_else(|| {
        outcomes
            .iter()
            .fold(CheckStatus::Passed, |acc, o| acc.worst(o.status))
    });
    let summaries: Vec<&str> = outcomes.iter().map(|o| o.summary.as_str()).collect();
    let any_failed = outcomes.iter().any(|o| o.status != CheckStatus::Passed);
    let mut env_excerpts: Vec<&str> = Vec::new();
    let mut other_excerpts: Vec<&str> = Vec::new();
    for o in outcomes {
        if any_failed && o.status == CheckStatus::Passed {
            continue;
        }
        let Some(text) = o.output_excerpt.as_deref() else {
            continue;
        };
        if any_failed && o.status == CheckStatus::EnvironmentFailure {
            env_excerpts.push(text);
        } else {
            other_excerpts.push(text);
        }
    }
    env_excerpts.extend(other_excerpts);
    CheckOutcome {
        kind,
        commit_sha: check.commit_sha.clone(),
        code_tree_oid: check.code_tree_oid.clone(),
        status,
        summary: summaries.join("; "),
        output_excerpt: (!env_excerpts.is_empty()).then(|| env_excerpts.join("\n")),
        duration_ms: outcomes.iter().map(|o| o.duration_ms).sum(),
        env_keys: outcomes
            .first()
            .map(|o| o.env_keys.clone())
            .unwrap_or_default(),
        artifact_commit: None,
        failure_signature: None,
    }
}

fn into_result(outcome: CheckOutcome) -> Result<FinalCheckOutcome, EngineError> {
    Ok(FinalCheckOutcome {
        kind: outcome.kind,
        commit_sha: outcome.commit_sha,
        new_run_root_head: outcome.artifact_commit,
        code_tree_oid: outcome.code_tree_oid,
        actor: hub_actor()?,
        status: outcome.status,
        summary: outcome.summary,
        output: outcome.output_excerpt,
        duration_ms: outcome.duration_ms,
        env_keys: outcome.env_keys,
        failure_signature: outcome.failure_signature,
        timestamp_utc: now_utc(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn combine_outcomes_places_env_failure_before_code_failure_and_drops_passed()
    -> Result<(), Box<dyn std::error::Error>> {
        let sha = CommitSha::parse(&"a".repeat(40))?;
        let tree = TreeOid::parse(&"b".repeat(40))?;
        let ctx = CheckContext {
            formal_proof: None,
            repo_path: PathBuf::from("."),
            worktree_path: PathBuf::from("."),
            base_sha: sha.clone(),
            commit_sha: sha.clone(),
            code_tree_oid: tree.clone(),
            rigour: swarm_core::types::Rigour::Standard,
            effective_config: swarm_core::config::EffectiveConfig::default(),
            changed_files: Vec::new(),
            opt_in_flags: std::collections::BTreeSet::new(),
            sandbox: swarm_core::types::SandboxPolicy::off("."),
            env: BTreeMap::new(),
            timeout: std::time::Duration::ZERO,
        };
        let mk = |status, summary: &str, excerpt: &str| CheckOutcome {
            kind: ProofKind::SpecTests,
            commit_sha: sha.clone(),
            code_tree_oid: tree.clone(),
            status,
            summary: summary.to_owned(),
            output_excerpt: Some(excerpt.to_owned()),
            duration_ms: 10,
            env_keys: Vec::new(),
            artifact_commit: None,
            failure_signature: None,
        };
        let out = combine_outcomes(
            &ctx,
            ProofKind::SpecTests,
            &[
                mk(CheckStatus::Failed, "spec", "compile boom"),
                mk(CheckStatus::Passed, "ok", "passed noise"),
                mk(CheckStatus::EnvironmentFailure, "env", "timeout noise"),
            ],
            None,
        );
        assert_eq!(out.status, CheckStatus::Failed);
        let text = out.output_excerpt.ok_or("missing output excerpt")?;
        assert!(!text.contains("passed noise"));
        assert!(text.starts_with("timeout noise"));
        assert!(text.ends_with("compile boom"));
        Ok(())
    }
}
pub(crate) mod receipt;
