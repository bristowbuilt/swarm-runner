//! Execution of repo-configured `[checks]` (`fast` and `full`) argv commands after language jigs.
//!
//! Commands come strictly from `<base_sha>:.swarm.toml` (merged over `~/.swarm-runner/config.toml`)
//! and run directly via `execve`-style argv spawning without a shell. Any exact `"{base_sha}"`
//! argv token is replaced with the run's immutable base commit SHA.

use std::collections::BTreeMap;

use swarm_core::ids::CommitSha;
use swarm_core::ports::{CheckOutcome, CheckStatus};

use crate::error::CheckError;
use crate::exec::{Exit, describe, kept_output, run_process, worst};
use crate::jigs::JigMode;
use crate::project_check::CheckContext;

/// Configured `[checks]` commands for `mode`.
pub(crate) fn commands_for(ctx: &CheckContext, mode: JigMode) -> &[Vec<String>] {
    match mode {
        JigMode::Fast => &ctx.effective_config.checks.fast,
        JigMode::Full => &ctx.effective_config.checks.full,
    }
}

/// Runs configured `[checks]` argv commands after `jig_outcome`, aggregating statuses and excerpts.
pub(crate) async fn run_configured_checks(
    ctx: &CheckContext,
    mode: JigMode,
    base: Option<&CommitSha>,
    jig_outcome: Option<CheckOutcome>,
    env: &BTreeMap<String, String>,
) -> Result<CheckOutcome, CheckError> {
    let cmds = commands_for(ctx, mode);
    if cmds.is_empty() {
        if mode == JigMode::Fast
            && jig_outcome.is_none()
            && !ctx.effective_config.checks.full.is_empty()
        {
            return Ok(ctx.outcome(
                mode.proof_kind(),
                CheckStatus::Passed,
                "fast check: no fast jigs or [checks].fast configured (deferred to [checks].full)"
                    .to_owned(),
                None,
                0,
            ));
        }
        return Ok(jig_outcome.unwrap_or_else(|| {
            ctx.outcome(
                mode.proof_kind(),
                CheckStatus::MissingTool,
                "no jig configured or detected; set [project].jigs in .swarm.toml".to_owned(),
                None,
                0,
            )
        }));
    }
    if let Some(jigs) = &jig_outcome
        && jigs.status == CheckStatus::Failed
    {
        return Ok(jigs.clone());
    }

    let subst_base = base.unwrap_or(&ctx.base_sha).as_str();
    let mut env = env.clone();
    env.insert("SWARM_CHECK_MODE".to_owned(), mode.as_str().to_owned());

    let mut status = CheckStatus::Passed;
    let mut duration_ms = 0u64;
    let mut lines = Vec::with_capacity(cmds.len());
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
        let one = match res.exit {
            Exit::Code(0) => CheckStatus::Passed,
            Exit::Code(_) => CheckStatus::Failed,
            Exit::Signal | Exit::TimedOut | Exit::Error(_) => CheckStatus::EnvironmentFailure,
        };
        duration_ms = duration_ms.saturating_add(res.duration_ms);
        let label = cmd.join(" ");
        lines.push(format!("`{label}`: {}", describe(one, &res.exit)));
        parts.push((
            one == CheckStatus::Passed,
            format!("== {label} ==\n{}", res.output.trim()),
        ));
        status = worst(status, one);
        if one == CheckStatus::Failed {
            break;
        }
    }

    let final_status = jig_outcome
        .as_ref()
        .map_or(status, |j| worst(j.status, status));
    let final_duration = jig_outcome
        .as_ref()
        .map_or(duration_ms, |j| j.duration_ms.saturating_add(duration_ms));
    let checks_summary = lines.join("; ");
    let summary = match &jig_outcome {
        Some(j) => format!("{}; checks: {checks_summary}", j.summary),
        None => format!("{} checks: {checks_summary}", mode.as_str()),
    };
    Ok(ctx.outcome(
        mode.proof_kind(),
        final_status,
        summary,
        kept_output(&parts),
        final_duration,
    ))
}

fn substitute_token(arg: &str, base_sha: &str) -> String {
    if arg == "{base_sha}" {
        base_sha.to_owned()
    } else {
        arg.to_owned()
    }
}
