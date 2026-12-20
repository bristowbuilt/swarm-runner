//! Stage 1 spec-brief grounding and read-only base-commit path verification.
//!
//! `ground_spec_brief` runs `@coordinator` in read-only mode to produce a structured
//! [`RunSpecBrief`] via `submit_spec_brief`, validates it with
//! [`swarm_core::spec_brief::validate_spec_brief`] / [`normalize_spec_brief`], and confirms
//! every referenced `existing_path` exists on `base_sha` via read-only `git ls-tree` checks.

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::path::Path;

use swarm_core::ids::{CommitSha, MemberName};
use swarm_core::paths::normalize_repo_path;
use swarm_core::scheduler::SchedulerAction;
use swarm_core::spec_brief::{RunSpecBrief, normalize_spec_brief};
use swarm_core::types::RoleId;
use swarm_git::tree::list_files_at_commit;

use crate::context::RunCtx;
use crate::error::EngineError;
use crate::mcp_tools::SUBMIT_SPEC_BRIEF;
use crate::plan_gate::format_planning_guidance;
use crate::prompts::{parse_reply, reply_contract};
use crate::supervisor::{TurnReply, TurnSpec};

/// Bounded Stage 1 grounding attempts (1 initial + 2 retries with actionable feedback).
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "wired by the coordinator kickoff stage")
)]
pub(crate) const SPEC_BRIEF_ATTEMPTS: usize = 3;

/// Verifies that every path in `paths` is a valid repo-relative path (normalized with forward
/// slashes cross-platform) that exists as a tracked file or directory on `base_sha` in
/// `run_root`, using read-only `git ls-tree` inspection.
///
/// Returns the deduplicated normalized paths when every entry exists, or an actionable
/// `EngineError::InvalidInput` listing every invalid or missing path.
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "wired by the coordinator kickoff stage")
)]
pub(crate) async fn verify_paths_exist_on_base(
    run_root: &Path,
    base_sha: &CommitSha,
    paths: &[String],
) -> Result<Vec<String>, EngineError> {
    if paths.is_empty() {
        return Ok(Vec::new());
    }
    let tracked: BTreeSet<String> = list_files_at_commit(run_root, base_sha.as_str(), "")
        .await?
        .into_iter()
        .collect();
    let mut normalized = Vec::with_capacity(paths.len());
    let mut seen = BTreeSet::new();
    let mut invalid = Vec::new();
    let mut missing = Vec::new();

    for raw in paths {
        let Some(norm) = normalize_repo_path(raw) else {
            invalid.push(format!("`{raw}`"));
            continue;
        };
        if !seen.insert(norm.clone()) {
            continue;
        }
        if tracked.contains(&norm) || dir_exists(&tracked, &norm) {
            normalized.push(norm);
        } else {
            missing.push(format!("`{norm}`"));
        }
    }

    if invalid.is_empty() && missing.is_empty() {
        return Ok(normalized);
    }

    let mut problems = Vec::new();
    if !invalid.is_empty() {
        problems.push(format!(
            "invalid repo-relative path(s): {}",
            invalid.join(", ")
        ));
    }
    if !missing.is_empty() {
        problems.push(format!(
            "missing or fabricated path(s) not found on base commit {base_sha}: {}",
            missing.join(", ")
        ));
    }
    Err(EngineError::InvalidInput(format!(
        "base-commit path verification failed — {}. \
         Inspect the repository read-only and cite only real repo-relative paths using forward slashes.",
        problems.join("; ")
    )))
}

fn dir_exists(tracked: &BTreeSet<String>, dir: &str) -> bool {
    let prefix = format!("{dir}/");
    tracked
        .range(prefix.clone()..)
        .next()
        .is_some_and(|entry| entry.starts_with(&prefix))
}

/// Validates and normalizes `brief` via [`normalize_spec_brief`] (which enforces
/// [`swarm_core::spec_brief::validate_spec_brief`]) and verifies every cited
/// `existing_patterns[*].existing_path` exists on `base_sha` in `run_root`.
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "wired by the coordinator kickoff stage")
)]
pub(crate) async fn verify_spec_brief_on_base(
    run_root: &Path,
    base_sha: &CommitSha,
    brief: RunSpecBrief,
) -> Result<RunSpecBrief, EngineError> {
    let normalized = normalize_spec_brief(brief)?;
    let pattern_paths: Vec<String> = normalized
        .existing_patterns
        .iter()
        .map(|pat| pat.existing_path.clone())
        .collect();
    verify_paths_exist_on_base(run_root, base_sha, &pattern_paths).await?;
    Ok(normalized)
}

#[cfg_attr(
    not(test),
    expect(dead_code, reason = "wired by the coordinator kickoff stage")
)]
fn compose_stage1_brief(
    goal: &str,
    guidance: &str,
    base_sha: &CommitSha,
    feedback: &str,
) -> String {
    let mut brief = format!(
        "# Kickoff — Stage 1: Grounded Spec Brief\n\n\
         Run goal:\n{}\n{guidance}\n\
         Base commit: `{base_sha}`\n\n\
         Read the repository (read-only) and ground the run before proposing any tickets:\n\
         - `requirements`: extract every numbered/bulleted goal requirement and UI section (`{{id, summary, source}}`).\n\
         - `invariants`: lock relevant `.swarm/rules/*.md` and architectural invariants (`{{id, rule, source}}`).\n\
         - `existing_patterns`: cite real repo-relative forward-slash paths that exist on `{base_sha}` \
           and describe the convention/analog each anchors (`{{existing_path, pattern}}`). Never fabricate paths.\n\
         - `non_goals`: list explicit out-of-scope boundaries.\n\
         Do NOT propose tickets yet; submit the grounded spec brief first.\n",
        goal.trim()
    );
    if !feedback.is_empty() {
        let _ = write!(
            brief,
            "\n## Previous spec brief rejected — fix and resubmit\n{feedback}\n"
        );
    }
    brief
}

#[cfg_attr(
    not(test),
    expect(dead_code, reason = "wired by the coordinator kickoff stage")
)]
async fn ground_spec_brief_with<F, Fut>(
    run_root: &Path,
    base_sha: &CommitSha,
    goal: &str,
    guidance: &str,
    max_attempts: usize,
    mut run_attempt: F,
) -> Result<Option<RunSpecBrief>, EngineError>
where
    F: FnMut(String) -> Fut,
    Fut: Future<Output = Result<Option<TurnReply>, EngineError>>,
{
    let attempts = max_attempts.max(1);
    let mut feedback = String::new();
    for _ in 0..attempts {
        let prompt_brief = compose_stage1_brief(goal, guidance, base_sha, &feedback);
        let Some(reply) = run_attempt(prompt_brief).await? else {
            return Ok(None);
        };
        let validated = match parse_reply::<RunSpecBrief>(reply.submission.as_ref(), &reply.text) {
            Ok(brief) => verify_spec_brief_on_base(run_root, base_sha, brief).await,
            Err(err) => Err(err),
        };
        match validated {
            Ok(brief) => return Ok(Some(brief)),
            Err(err @ (EngineError::InvalidInput(_) | EngineError::Core(_))) => {
                feedback = err.to_string();
            }
            Err(err) => return Err(err),
        }
    }
    Err(EngineError::InvalidInput(format!(
        "@coordinator produced no valid grounded spec brief after {attempts} attempt(s): {feedback}"
    )))
}

/// Executes Stage 1 kickoff with `submit_spec_brief`, validates the returned [`RunSpecBrief`]
/// against `validate_spec_brief` and [`verify_paths_exist_on_base`], and retries up to
/// [`SPEC_BRIEF_ATTEMPTS`] times with actionable feedback on malformed payloads, validation
/// failures, or fabricated paths.
#[expect(dead_code, reason = "wired by the coordinator kickoff stage")]
pub(crate) async fn ground_spec_brief(
    ctx: &RunCtx,
    step: SchedulerAction,
) -> Result<Option<RunSpecBrief>, EngineError> {
    const SPEC_BRIEF_EXAMPLE: &str = concat!(
        r#"{"requirements": [{"id": "R1", "summary": "...", "source": "goal"}], "#,
        r#""invariants": [{"id": "I1", "rule": "...", "source": ".swarm/rules/repo.md"}], "#,
        r#""existing_patterns": [{"existing_path": "src/lib.rs", "pattern": "..."}], "#,
        r#""non_goals": ["..."]}"#,
    );
    let run_root = ctx.workspaces.run_root_path().to_path_buf();
    let base_sha = ctx.base_sha.clone();
    let guidance = format_planning_guidance(&ctx.config.planning);
    let mut spec = TurnSpec::new(
        MemberName::coordinator(),
        RoleId::Coordinator,
        run_root.clone(),
        step,
    );
    spec.contract = reply_contract(SUBMIT_SPEC_BRIEF, SPEC_BRIEF_EXAMPLE);

    ground_spec_brief_with(
        &run_root,
        &base_sha,
        &ctx.goal,
        &guidance,
        SPEC_BRIEF_ATTEMPTS,
        |brief| {
            let mut turn = spec.clone();
            turn.brief = brief;
            async move { ctx.run_turn(&turn).await }
        },
    )
    .await
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::process::{Command, Stdio};
    use std::sync::{Arc, Mutex};

    use serde_json::json;
    use swarm_core::ids::CommitSha;

    use super::{
        SPEC_BRIEF_ATTEMPTS, ground_spec_brief_with, verify_paths_exist_on_base,
        verify_spec_brief_on_base,
    };
    use crate::error::EngineError;
    use crate::supervisor::TurnReply;

    type Res<T> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

    fn git(dir: &Path, args: &[&str]) -> Res<String> {
        let out = Command::new("git")
            .args(args)
            .current_dir(dir)
            .stdin(Stdio::null())
            .output()?;
        if !out.status.success() {
            return Err(format!("git {args:?}: {}", String::from_utf8_lossy(&out.stderr)).into());
        }
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
    }

    fn init_fixture_repo() -> Res<(tempfile::TempDir, CommitSha)> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        git(root, &["init", "-q", "-b", "main"])?;
        git(root, &["config", "user.email", "test@example.com"])?;
        git(root, &["config", "user.name", "Test"])?;
        std::fs::create_dir_all(root.join("src/nested"))?;
        std::fs::write(root.join("src/lib.rs"), "pub fn ok() {}\n")?;
        std::fs::write(root.join("src/nested/mod.rs"), "pub fn sub() {}\n")?;
        git(root, &["add", "."])?;
        git(root, &["commit", "-q", "-m", "base"])?;
        let sha = CommitSha::parse(&git(root, &["rev-parse", "HEAD"])?)?;
        // Write an untracked/uncommitted file to prove checks inspect `base_sha`, not dirt.
        std::fs::write(root.join("src/uncommitted.rs"), "pub fn dirty() {}\n")?;
        Ok((tmp, sha))
    }

    fn reply(submission: serde_json::Value) -> TurnReply {
        TurnReply {
            text: String::new(),
            submission: Some(submission),
            step: "turn-1".to_owned(),
        }
    }

    #[tokio::test]
    async fn verify_paths_normalizes_cross_platform_and_rejects_missing_or_invalid() -> Res<()> {
        let (tmp, base_sha) = init_fixture_repo()?;
        let root = tmp.path();

        // Cross-platform slashes, `.` segments, trailing slashes, directory prefixes, dedup.
        let ok = verify_paths_exist_on_base(
            root,
            &base_sha,
            &[
                r"src\lib.rs".to_owned(),
                "./src//nested/mod.rs".to_owned(),
                "src/nested/".to_owned(),
                "src/lib.rs".to_owned(),
            ],
        )
        .await?;
        assert_eq!(ok, vec!["src/lib.rs", "src/nested/mod.rs", "src/nested"]);

        // Empty list succeeds cleanly.
        assert_eq!(
            verify_paths_exist_on_base(root, &base_sha, &[]).await?,
            Vec::<String>::new()
        );

        // Missing/fabricated file, prefix-collision directory, uncommitted file, and traversal.
        let err = verify_paths_exist_on_base(
            root,
            &base_sha,
            &[
                "src/fabricated.rs".to_owned(),
                "src/nest".to_owned(),
                "src/uncommitted.rs".to_owned(),
                "../escape.rs".to_owned(),
                r"C:\abs\file.rs".to_owned(),
            ],
        )
        .await
        .err()
        .ok_or("expected path verification failure")?;
        let msg = err.to_string();
        assert!(msg.contains("src/fabricated.rs"), "{msg}");
        assert!(msg.contains("src/nest"), "{msg}");
        assert!(msg.contains("src/uncommitted.rs"), "{msg}");
        assert!(msg.contains("../escape.rs"), "{msg}");
        assert!(msg.contains(r"C:\abs\file.rs"), "{msg}");
        assert!(msg.contains(base_sha.as_str()), "{msg}");
        Ok(())
    }

    #[tokio::test]
    async fn ground_spec_brief_retries_with_feedback_for_validation_and_fabricated_paths() -> Res<()>
    {
        let (tmp, base_sha) = init_fixture_repo()?;
        let root = tmp.path();
        let prompts: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let replies = Arc::new(Mutex::new(std::collections::VecDeque::from([
            // Attempt 1: fails validate_spec_brief (empty requirements).
            Some(reply(json!({"requirements": []}))),
            // Attempt 2: passes shape validation, cites fabricated path.
            Some(reply(json!({
                "requirements": [{"id": "R1", "summary": "Add feature", "source": "goal"}],
                "existing_patterns": [{"existing_path": r"src\ghost.rs", "pattern": "missing"}]
            }))),
            // Attempt 3: valid brief with backslash path normalized to forward slash.
            Some(reply(json!({
                "requirements": [{"id": "R1", "summary": " Add feature ", "source": "goal"}],
                "invariants": [{"id": "I1", "rule": "no panic", "source": ".swarm/rules/repo.md"}],
                "existing_patterns": [{"existing_path": r"src\nested\mod.rs", "pattern": "sub module"}],
                "non_goals": ["no refactor"]
            }))),
        ])));

        let seen = Arc::clone(&prompts);
        let queue = Arc::clone(&replies);
        let brief = ground_spec_brief_with(
            root,
            &base_sha,
            "Build feature",
            "",
            SPEC_BRIEF_ATTEMPTS,
            move |prompt| {
                let seen = Arc::clone(&seen);
                let queue = Arc::clone(&queue);
                async move {
                    seen.lock()
                        .map_err(|err| EngineError::InvalidInput(format!("lock poisoned: {err}")))?
                        .push(prompt);
                    let next = queue
                        .lock()
                        .map_err(|err| EngineError::InvalidInput(format!("lock poisoned: {err}")))?
                        .pop_front()
                        .flatten();
                    Ok(next)
                }
            },
        )
        .await?
        .ok_or("expected grounded brief")?;

        assert_eq!(brief.requirements[0].summary, "Add feature");
        assert_eq!(
            brief.existing_patterns[0].existing_path,
            "src/nested/mod.rs"
        );
        let recorded = prompts
            .lock()
            .map_err(|err| format!("lock poisoned: {err}"))?
            .clone();
        assert_eq!(recorded.len(), 3);
        assert!(!recorded[0].contains("Previous spec brief rejected"));
        assert!(
            recorded[1].contains("at least one requirement"),
            "{}",
            recorded[1]
        );
        assert!(recorded[2].contains("src/ghost.rs"), "{}", recorded[2]);
        Ok(())
    }

    #[tokio::test]
    async fn ground_spec_brief_stops_after_bound_and_propagates_cancel() -> Res<()> {
        let (tmp, base_sha) = init_fixture_repo()?;
        let root = tmp.path();

        // Exhausts bounded retries when paths stay fabricated.
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = Arc::clone(&calls);
        let err = ground_spec_brief_with(
            root,
            &base_sha,
            "Goal",
            "",
            SPEC_BRIEF_ATTEMPTS,
            move |_| {
                let counter = Arc::clone(&counter);
                async move {
                    counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    Ok(Some(reply(json!({
                        "requirements": [{"id": "R1", "summary": "S", "source": "goal"}],
                        "existing_patterns": [{"existing_path": "src/nope.rs", "pattern": "x"}]
                    }))))
                }
            },
        )
        .await
        .err()
        .ok_or("expected bounded retry failure")?;
        assert_eq!(
            calls.load(std::sync::atomic::Ordering::SeqCst),
            SPEC_BRIEF_ATTEMPTS
        );
        assert!(err.to_string().contains("src/nope.rs"), "{err}");

        // Aborted/cancelled turn (`Ok(None)`) exits immediately without retrying.
        let none_res = ground_spec_brief_with(
            root,
            &base_sha,
            "Goal",
            "",
            SPEC_BRIEF_ATTEMPTS,
            |_| async { Ok(None) },
        )
        .await?;
        assert_eq!(none_res, None);

        // `verify_spec_brief_on_base` rejects fabricated paths directly.
        let bad: swarm_core::spec_brief::RunSpecBrief = serde_json::from_value(json!({
            "requirements": [{"id": "R1", "summary": "S", "source": "goal"}],
            "existing_patterns": [{"existing_path": "src/missing.rs", "pattern": "x"}]
        }))?;
        assert!(
            verify_spec_brief_on_base(root, &base_sha, bad)
                .await
                .is_err()
        );
        Ok(())
    }
}
