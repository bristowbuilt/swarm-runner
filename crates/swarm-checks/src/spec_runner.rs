//! PDD spec evidence: the mechanical red-test + anti-hollow check before a spec is reviewed,
//! and locked-spec test runs that verify spec file hashes **before** executing anything.
//!
//! Nothing here is public: every spec and red-test command runs through [`crate::CheckRunner`]
//! (`verify_red_test`, `run_spec_tests`), under its build-job limiter and the context's
//! required `SandboxPolicy`.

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
use crate::exec::{ExecResult, Exit, command_status, excerpt, run_process};
use crate::test_counts::{has_build_error, parse_test_counts, test_counts_with_subtests};

/// Reads every `spec.test_paths` file from `worktree` (each must exist and stay inside it),
/// runs the anti-hollow check on each, then runs `test_command` under `sandbox` and parses its
/// test counts.
///
/// A valid red test (see [`RedTestEvidence::is_valid_red_test`]) compiled, ran at least one
/// test, had at least one failure, and every spec file is non-hollow.
///
/// The run's status says whether the evidence means anything: `Passed` for a valid red test,
/// `Failed` for an invalid one (the spec's fault), and an environment status when the test
/// command could not run cleanly (not installed, spawn error, signal, timeout).
pub(crate) async fn red_test_evidence(
    worktree: &Path,
    spec: &SpecRecord,
    test_command: &[String],
    env: &BTreeMap<String, String>,
    sandbox: &SandboxPolicy,
    timeout: Duration,
) -> Result<RedTestRun, CheckError> {
    let mut hollow = Vec::new();
    for rel in &spec.test_paths {
        let source = read_contained(worktree, rel).await?;
        if let Err(reason) = check_non_hollow_test_source(rel, &source) {
            hollow.push(reason);
        }
    }
    let res = run_test_command(worktree, test_command, env, sandbox, timeout).await?;
    let ran_cleanly = matches!(res.exit, Exit::Code(_));
    let parsed = ran_cleanly
        .then(|| test_counts_with_subtests(&res.output))
        .flatten();
    let compiled = parsed.is_some() && !has_build_error(&res.output);
    let (counts, subtest_events) = parsed.unwrap_or_default();
    let (total_tests, failed_tests) = (counts.total, counts.failed);
    let mut detail = format!(
        "{} ({total_tests} tests, {failed_tests} failed, compiled: {compiled})",
        exit_word(&res.exit)
    );
    if !hollow.is_empty() {
        detail.push_str("; hollow: ");
        detail.push_str(&hollow.join("; "));
    }
    let summary = format!("red test {detail}");
    let output = excerpt(&res.output);
    if let Some(tail) = &output {
        detail.push('\n');
        detail.push_str(tail);
    }
    let evidence = RedTestEvidence {
        compiled,
        total_tests,
        failed_tests,
        non_hollow: hollow.is_empty(),
        detail,
    };
    let status = if !ran_cleanly {
        command_status(&res.exit)
    } else if evidence.is_valid_red_test() {
        CheckStatus::Passed
    } else {
        CheckStatus::Failed
    };
    Ok(RedTestRun {
        subtest_events: subtest_events.filter(|_| matches!(res.exit, Exit::Code(1))),
        evidence,
        status,
        summary,
        output,
        duration_ms: res.duration_ms,
    })
}

/// One red-test run: the evidence and the run's own step record parts.
pub(crate) struct RedTestRun {
    pub(crate) subtest_events: Option<u32>,
    pub(crate) evidence: RedTestEvidence,
    pub(crate) status: CheckStatus,
    pub(crate) summary: String,
    pub(crate) output: Option<String>,
    pub(crate) duration_ms: u64,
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
pub fn integrity_failure(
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
        env_keys: Vec::new(),
        artifact_commit: None,
        failure_signature: None,
    }
}

/// Runs `test_command` and maps it to a `SpecTests` outcome (exit 0 passes; a timeout, signal
/// or spawn error is an environment failure). With `expected_min_tests > 0`, a run reporting
/// fewer tests (or no parsable count) fails even on exit 0, so `--no-tests=pass`, a filtered
/// run or an uncompiled spec file cannot pass vacuously. Callers must verify integrity first.
#[expect(
    clippy::too_many_arguments,
    reason = "spec command inputs are all distinct execution parameters"
)]
pub(crate) async fn run_spec_command(
    worktree: &Path,
    commit_sha: &CommitSha,
    code_tree_oid: &TreeOid,
    test_command: &[String],
    expected_min_tests: usize,
    env: &BTreeMap<String, String>,
    sandbox: &SandboxPolicy,
    timeout: Duration,
) -> Result<CheckOutcome, CheckError> {
    let res = run_test_command(worktree, test_command, env, sandbox, timeout).await?;
    let mut status = command_status(&res.exit);
    let parsed = parse_test_counts(&res.output);
    let ran = parsed.map_or(0, |c| usize::try_from(c.total).unwrap_or(usize::MAX));
    let counts = parsed
        .map(|c| format!(", {} tests, {} failed", c.total, c.failed))
        .unwrap_or_default();
    let mut summary = format!("spec tests {}{counts}", exit_word(&res.exit));
    if status == CheckStatus::Passed && expected_min_tests > 0 && ran < expected_min_tests {
        status = CheckStatus::Failed;
        summary = format!(
            "{summary}; only {ran} test(s) ran, locked specs expect at least {expected_min_tests}"
        );
    }
    Ok(CheckOutcome {
        kind: ProofKind::SpecTests,
        commit_sha: commit_sha.clone(),
        code_tree_oid: code_tree_oid.clone(),
        status,
        summary,
        output_excerpt: excerpt(&res.output),
        duration_ms: res.duration_ms,
        env_keys: swarm_sandbox::env_var_names(env),
        artifact_commit: None,
        failure_signature: None,
    })
}

async fn run_test_command(
    worktree: &Path,
    test_command: &[String],
    env: &BTreeMap<String, String>,
    sandbox: &SandboxPolicy,
    timeout: Duration,
) -> Result<ExecResult, CheckError> {
    let Some((program, args)) = test_command.split_first() else {
        return Err(CheckError::InvalidInput("test_command is empty".to_owned()));
    };
    Ok(run_process(program, args, worktree, env, sandbox, timeout).await)
}

fn exit_word(exit: &Exit) -> String {
    match exit {
        Exit::Code(0) => "passed".to_owned(),
        Exit::Code(code) => format!("failed (exit {code})"),
        Exit::Signal => "killed by signal".to_owned(),
        Exit::TimedOut => "timed out".to_owned(),
        Exit::NotFound(msg) | Exit::Error(msg) => format!("could not run: {msg}"),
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
