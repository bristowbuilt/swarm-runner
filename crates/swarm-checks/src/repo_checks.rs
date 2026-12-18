//! Execution of repo-configured `[checks]` (`fast` and `full`) argv commands after language jigs.
//!
//! Commands come strictly from `<base_sha>:.swarm.toml` (merged over `~/.swarm-runner/config.toml`)
//! and run directly via `execve`-style argv spawning without a shell. Any exact `"{base_sha}"`
//! argv token is replaced with the run's immutable base commit SHA.

use std::collections::BTreeMap;

use swarm_core::baseline::{CommandFailure, build_failure_signature, strip_structured_report};
use swarm_core::ids::CommitSha;
use swarm_core::ports::{CheckOutcome, CheckStatus};

use crate::error::CheckError;
use crate::exec::{command_status, describe, kept_output, run_process};
use crate::jigs::JigMode;
use crate::project_check::CheckContext;

/// Configured `[checks]` commands for `mode`.
pub(crate) fn commands_for(ctx: &CheckContext, mode: JigMode) -> &[Vec<String>] {
    match mode {
        JigMode::Fast => &ctx.effective_config.checks.fast,
        JigMode::Full => &ctx.effective_config.checks.full,
    }
}

/// Runs every configured `[checks]` argv command after `jig_outcome`, reporting all failures
/// across both jigs and configured commands and aggregating statuses with [`CheckStatus::worst`].
pub(crate) async fn run_configured_checks(
    ctx: &CheckContext,
    mode: JigMode,
    base: Option<&CommitSha>,
    jig_outcome: Option<CheckOutcome>,
    env: &BTreeMap<String, String>,
) -> Result<CheckOutcome, CheckError> {
    let cmds = commands_for(ctx, mode);
    if cmds.is_empty() {
        return Ok(no_configured_commands(ctx, mode, jig_outcome));
    }

    let subst_base = base.unwrap_or(&ctx.base_sha).as_str();
    let mut env = env.clone();
    env.insert("SWARM_CHECK_MODE".to_owned(), mode.as_str().to_owned());

    let mut status = CheckStatus::Passed;
    let mut duration_ms = 0u64;
    let mut lines = Vec::with_capacity(cmds.len());
    let mut raw_failures: Vec<(String, String, bool)> = Vec::new();
    let mut parts: Vec<(bool, String)> = jig_outcome
        .iter()
        .filter_map(|j| Some((j.status == CheckStatus::Passed, j.output_excerpt.clone()?)))
        .collect();

    for cmd in cmds {
        let Some((prog, tail)) = cmd.split_first().filter(|(p, _)| !p.trim().is_empty()) else {
            return Err(CheckError::InvalidInput(
                "configured [checks] command must have a non-blank argv[0]".to_owned(),
            ));
        };
        let program = substitute_token(prog, subst_base);
        let args: Vec<String> = tail
            .iter()
            .map(|arg| substitute_token(arg, subst_base))
            .collect();
        let res = run_process(
            &program,
            &args,
            &ctx.worktree_path,
            &env,
            &ctx.sandbox,
            ctx.timeout,
        )
        .await;
        let one = command_status(&res.exit);
        duration_ms = duration_ms.saturating_add(res.duration_ms);
        let label = cmd.join(" ");
        lines.push(format!("`{label}`: {}", describe(one, &res.exit)));
        if one != CheckStatus::Passed {
            raw_failures.push((label.clone(), res.output.clone(), res.truncated));
        }
        let cleaned = strip_structured_report(&res.output);
        parts.push((
            one == CheckStatus::Passed,
            format!("== {label} ==\n{}", cleaned.trim()),
        ));
        status = status.worst(one);
    }

    let final_status = jig_outcome
        .as_ref()
        .map_or(status, |j| j.status.worst(status));
    let final_duration = jig_outcome
        .as_ref()
        .map_or(duration_ms, |j| j.duration_ms.saturating_add(duration_ms));
    let checks_summary = lines.join("; ");
    let summary = match &jig_outcome {
        Some(j) => format!("{}; checks: {checks_summary}", j.summary),
        None => format!("{} checks: {checks_summary}", mode.as_str()),
    };
    let kind = mode.proof_kind();
    let failure_signature = (final_status == CheckStatus::Failed).then(|| {
        merge_failure_signature(
            &kind,
            jig_outcome.and_then(|j| j.failure_signature),
            &raw_failures,
        )
    });
    let mut outcome = ctx.outcome_with_env(
        kind,
        final_status,
        summary,
        kept_output(&parts),
        final_duration,
        swarm_sandbox::env_var_names(&env),
    );
    outcome.failure_signature = failure_signature;
    Ok(outcome)
}

fn merge_failure_signature(
    kind: &swarm_core::gates::ProofKind,
    jig_sig: Option<swarm_core::baseline::FailureSignature>,
    raw_failures: &[(String, String, bool)],
) -> swarm_core::baseline::FailureSignature {
    let mut sig = jig_sig.unwrap_or_else(|| build_failure_signature(kind, &[]));
    if !raw_failures.is_empty() {
        let refs: Vec<CommandFailure<'_>> = raw_failures
            .iter()
            .map(|(label, out, truncated)| CommandFailure {
                label,
                output: out,
                truncated: *truncated,
            })
            .collect();
        sig.merge(build_failure_signature(kind, &refs));
    }
    sig
}

fn no_configured_commands(
    ctx: &CheckContext,
    mode: JigMode,
    jig_outcome: Option<CheckOutcome>,
) -> CheckOutcome {
    if mode == JigMode::Fast
        && jig_outcome.is_none()
        && !ctx.effective_config.checks.full.is_empty()
    {
        return ctx.outcome(
            mode.proof_kind(),
            CheckStatus::Passed,
            "fast check: no fast jigs or [checks].fast configured (deferred to [checks].full)"
                .to_owned(),
            None,
            0,
        );
    }
    jig_outcome.unwrap_or_else(|| {
        ctx.outcome(
            mode.proof_kind(),
            CheckStatus::MissingTool,
            "no jig configured or detected; set [project].jigs in .swarm.toml".to_owned(),
            None,
            0,
        )
    })
}

fn substitute_token(arg: &str, base_sha: &str) -> String {
    if arg == "{base_sha}" {
        base_sha.to_owned()
    } else {
        arg.to_owned()
    }
}
