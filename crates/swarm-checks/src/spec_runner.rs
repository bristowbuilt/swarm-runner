//! PDD spec evidence: the mechanical red-test + anti-hollow check before a spec is reviewed,
//! and locked-spec test runs that verify spec file hashes **before** executing anything.

use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

use swarm_core::gates::ProofKind;
use swarm_core::ids::{CommitSha, TreeOid};
use swarm_core::paths::normalize_repo_path;
use swarm_core::ports::{CheckOutcome, CheckStatus};
use swarm_core::spec::{RedTestEvidence, SpecRecord, check_non_hollow_test_source};
use swarm_core::types::SandboxPolicy;

use crate::error::CheckError;
use crate::exec::{ExecResult, Exit, excerpt, run_process};
use crate::test_counts::{has_build_error, parse_test_counts};

/// Reads every `spec.test_paths` file from `worktree` (each must exist and stay inside it),
/// runs the anti-hollow check on each, then runs `test_command` and parses its test counts.
///
/// A valid red test (see [`RedTestEvidence::is_valid_red_test`]) compiled, ran at least one
/// test, had at least one failure, and every spec file is non-hollow.
pub async fn verify_red_test(
    worktree: &Path,
    spec: &SpecRecord,
    test_command: &[String],
    timeout: Duration,
) -> Result<RedTestEvidence, CheckError> {
    let mut hollow = Vec::new();
    for rel in &spec.test_paths {
        let source = read_contained(worktree, rel).await?;
        if let Err(reason) = check_non_hollow_test_source(rel, &source) {
            hollow.push(reason);
        }
    }
    let res = run_test_command(worktree, test_command, None, timeout).await?;
    if let Exit::Error(msg) = &res.exit {
        return Err(CheckError::InvalidInput(format!(
            "test command could not run: {msg}"
        )));
    }
    let (compiled, total_tests, failed_tests) = match res.exit {
        Exit::TimedOut | Exit::Signal => (false, 0, 0),
        _ => {
            let counts = parse_test_counts(&res.output);
            let compiled = counts.is_some() && !has_build_error(&res.output);
            let counts = counts.unwrap_or_default();
            (compiled, counts.total, counts.failed)
        }
    };
    let mut detail = format!(
        "{} ({total_tests} tests, {failed_tests} failed, compiled: {compiled})",
        exit_word(&res.exit)
    );
    if !hollow.is_empty() {
        detail.push_str("; hollow: ");
        detail.push_str(&hollow.join("; "));
    }
    if let Some(tail) = excerpt(&res.output) {
        detail.push('\n');
        detail.push_str(&tail);
    }
    Ok(RedTestEvidence {
        compiled,
        total_tests,
        failed_tests,
        non_hollow: hollow.is_empty(),
        detail,
    })
}

/// Verifies every `Locked` spec's pinned blob OIDs against `current_hashes`, then (only if all
/// match) runs `test_command` in `worktree`. A missing, unexpected or modified spec file returns
/// a `Failed` `SpecTests` outcome without executing anything.
pub async fn run_locked_spec_tests(
    worktree: &Path,
    commit_sha: &CommitSha,
    code_tree_oid: &TreeOid,
    specs: &[SpecRecord],
    current_hashes: &BTreeMap<String, String>,
    test_command: &[String],
    timeout: Duration,
) -> Result<CheckOutcome, CheckError> {
    if let Err(violation) = verify_spec_integrity(specs, current_hashes) {
        return Ok(integrity_failure(commit_sha, code_tree_oid, &violation));
    }
    run_spec_command(
        worktree,
        commit_sha,
        code_tree_oid,
        test_command,
        None,
        timeout,
    )
    .await
}

/// `Err(description)` when any `Locked` spec's files no longer match their locked hashes.
pub fn verify_spec_integrity(
    specs: &[SpecRecord],
    current_hashes: &BTreeMap<String, String>,
) -> Result<(), String> {
    let violations: Vec<String> = specs
        .iter()
        .filter_map(|spec| {
            spec.verify_locked_hashes(current_hashes)
                .err()
                .map(|v| format!("{}: {}", spec.id, v.join(", ")))
        })
        .collect();
    if violations.is_empty() {
        Ok(())
    } else {
        Err(violations.join("; "))
    }
}

/// The `Failed` `SpecTests` outcome for an integrity violation.
pub(crate) fn integrity_failure(
    commit_sha: &CommitSha,
    code_tree_oid: &TreeOid,
    violation: &str,
) -> CheckOutcome {
    CheckOutcome {
        kind: ProofKind::SpecTests,
        commit_sha: commit_sha.clone(),
        code_tree_oid: code_tree_oid.clone(),
        status: CheckStatus::Failed,
        summary: format!("locked spec integrity violation: {violation}"),
        output_excerpt: None,
        duration_ms: 0,
        artifact_commit: None,
    }
}

/// Runs `test_command` and maps it to a `SpecTests` outcome (exit 0 passes; a timeout, signal
/// or spawn error is an environment failure). Callers must verify integrity first.
pub(crate) async fn run_spec_command(
    worktree: &Path,
    commit_sha: &CommitSha,
    code_tree_oid: &TreeOid,
    test_command: &[String],
    sandbox: Option<&SandboxPolicy>,
    timeout: Duration,
) -> Result<CheckOutcome, CheckError> {
    let res = run_test_command(worktree, test_command, sandbox, timeout).await?;
    let status = match res.exit {
        Exit::Code(0) => CheckStatus::Passed,
        Exit::Code(_) => CheckStatus::Failed,
        Exit::Signal | Exit::TimedOut | Exit::Error(_) => CheckStatus::EnvironmentFailure,
    };
    let counts = parse_test_counts(&res.output)
        .map(|c| format!(", {} tests, {} failed", c.total, c.failed))
        .unwrap_or_default();
    Ok(CheckOutcome {
        kind: ProofKind::SpecTests,
        commit_sha: commit_sha.clone(),
        code_tree_oid: code_tree_oid.clone(),
        status,
        summary: format!("spec tests {}{counts}", exit_word(&res.exit)),
        output_excerpt: excerpt(&res.output),
        duration_ms: res.duration_ms,
        artifact_commit: None,
    })
}

async fn run_test_command(
    worktree: &Path,
    test_command: &[String],
    sandbox: Option<&SandboxPolicy>,
    timeout: Duration,
) -> Result<ExecResult, CheckError> {
    let Some((program, args)) = test_command.split_first() else {
        return Err(CheckError::InvalidInput("test_command is empty".to_owned()));
    };
    let env = swarm_git::cache::sccache_env();
    Ok(run_process(program, args, worktree, &env, sandbox, timeout).await)
}

fn exit_word(exit: &Exit) -> String {
    match exit {
        Exit::Code(0) => "passed".to_owned(),
        Exit::Code(code) => format!("failed (exit {code})"),
        Exit::Signal => "killed by signal".to_owned(),
        Exit::TimedOut => "timed out".to_owned(),
        Exit::Error(msg) => format!("could not run: {msg}"),
    }
}

/// Reads `rel` from `worktree`, refusing paths that are missing or resolve outside it.
async fn read_contained(worktree: &Path, rel: &str) -> Result<String, CheckError> {
    let norm = normalize_repo_path(rel)
        .ok_or_else(|| CheckError::InvalidInput(format!("invalid spec test path {rel:?}")))?;
    let root = tokio::fs::canonicalize(worktree).await?;
    let path = match tokio::fs::canonicalize(root.join(&norm)).await {
        Ok(path) => path,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Err(CheckError::InvalidInput(format!(
                "spec test file '{norm}' is missing from the worktree"
            )));
        }
        Err(err) => return Err(err.into()),
    };
    if !path.starts_with(&root) {
        return Err(CheckError::InvalidInput(format!(
            "spec test file '{norm}' escapes the worktree"
        )));
    }
    let bytes = tokio::fs::read(&path).await?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}
