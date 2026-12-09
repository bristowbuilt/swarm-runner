//! PR-per-swarm lifecycle hook: augments swarm goals with a deterministic
//! branch target and opens a GitHub Pull Request automatically on completion.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use tokio::time::timeout;

use crate::adapters::drivers::TurnExecutor;
use crate::adapters::git;
use crate::adapters::github::{GitHubClient, GitHubError};
use crate::adapters::hub::SwarmHub;
use crate::adapters::hub::store::AdvisorStore;
use crate::adapters::hub::types::HubEvent;
use crate::adapters::integrations::resolve_github_token;
use crate::adapters::platform::background_tokio_command;
use crate::adapters::secrets::redact_with_vault_secrets;
use crate::core::escalation::{PR_FALLBACK_BLOCKED_MARKER, PR_FALLBACK_PUSH_OPTION};
use crate::core::github::{
    CreatePrInput, build_swarm_pr_body, build_swarm_pr_branch, validate_safe_branch_name,
};
use crate::core::integrations::{ExternalIssueLink, GitHubRepoBinding, IntegrationProvider};
use crate::core::policy::{
    FallbackPrContext, FallbackPrDecision, evaluate_fallback_pr_safety,
    format_local_base_merge_advice,
};
use crate::core::secrets::redact_text_with_secrets;

const GIT_PUSH_TIMEOUT: Duration = Duration::from_secs(60);

/// Result of running the post-completion PR-per-swarm hook.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PostCompletionPrOutcome {
    pub attempted: bool,
    pub branch: Option<String>,
    pub pr_number: Option<u64>,
    pub pr_url: Option<String>,
    pub notice: Option<String>,
}

/// Augments a swarm goal with target branch and repository instructions when
/// `pr_per_swarm` is enabled on the repository's GitHub binding.
/// Returns `goal` unchanged when unbound or `pr_per_swarm == false`.
pub fn augment_goal_for_pr_per_swarm(
    goal: &str,
    binding: Option<&GitHubRepoBinding>,
    run_id: &str,
    title: &str,
) -> String {
    let Some(gh) = binding.filter(|g| g.pr_per_swarm) else {
        return goal.to_owned();
    };
    let branch = build_swarm_pr_branch(run_id, title);
    let base = gh.base_branch.as_deref().unwrap_or("main");
    let mode = if gh.draft_pr_default {
        "draft pull request"
    } else {
        "pull request"
    };
    format!(
        "{goal}\n\n## GitHub PR-per-Swarm Target\n\
         - **Repository:** `{}/{}`\n\
         - **Target Branch:** `{branch}` (base: `{base}`)\n\
         - Commit all verified changes onto branch `{branch}` before closing the swarm; \
         the Hub will push `{branch}` and open a {mode} automatically on completion.",
        gh.owner, gh.repo
    )
}

/// Propagates a newly launched `run_id` onto all external issue links tied to `brief_id`,
/// clearing any stale PR metadata from a prior run when the run actually changes.
pub(super) fn attach_run_to_brief_issue_link(store: &AdvisorStore, brief_id: &str, run_id: &str) {
    let Ok(links) = store.list_external_issue_links() else {
        return;
    };
    let now = Utc::now().to_rfc3339();
    for mut link in links {
        if link.brief_id.as_deref() == Some(brief_id) && link.run_id.as_deref() != Some(run_id) {
            link.run_id = Some(run_id.to_owned());
            link.pr_number = None;
            link.pr_url = None;
            link.updated_at_utc.clone_from(&now);
            let _ = store.upsert_external_issue_link(&link);
        }
    }
}

/// Executes the post-completion PR-per-swarm workflow:
/// 1. No-op when unbound or `pr_per_swarm == false`.
/// 2. Pushes the deterministic swarm branch to `origin`.
/// 3. Opens a GitHub PR with `Closes #<n>` for linked issues.
/// 4. Persists `pr_number` & `pr_url` on matching `ExternalIssueLink` records.
/// 5. Posts a concise secret-redacted system notice in Advisor chat and emits `ReposUpdated`.
pub async fn run_post_completion_pr_hook<E: TurnExecutor + 'static>(
    hub: &Arc<SwarmHub<E>>,
    repo_id: &str,
    run_id: &str,
    title: &str,
    summary: &str,
) -> PostCompletionPrOutcome {
    let Ok((repo, store)) = hub.open_store(repo_id) else {
        return PostCompletionPrOutcome::default();
    };
    let Some(binding) = store
        .get_repo_integrations()
        .ok()
        .and_then(|c| c.github)
        .filter(|b| b.pr_per_swarm)
    else {
        return PostCompletionPrOutcome::default();
    };

    let base = binding
        .base_branch
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("main")
        .to_owned();
    let repo_path = Path::new(&repo.path);
    let expected_branch = build_swarm_pr_branch(run_id, title);
    let branch = resolve_pr_target_branch(repo_path, &expected_branch, &base).await;

    let pending_fallback_branch_sha = match check_consented_fallback_pr(
        hub, &store, repo_id, repo_path, run_id, &branch, &base, title,
    ) {
        Ok(sha) => sha,
        Err(blocked) => return blocked,
    };

    let Some((token, _source)) = resolve_github_token(hub.hub_home()).await else {
        let notice = format!(
            "PR-per-swarm skipped for branch `{branch}`: no GitHub token configured in Settings -> Integrations."
        );
        return fail_outcome(hub, &store, repo_id, run_id, branch, notice);
    };

    let used_consented_fallback = match materialize_fallback_branch(
        repo_path,
        &branch,
        pending_fallback_branch_sha.as_deref(),
        hub.hub_home(),
        &token,
    ) {
        Ok(used) => used,
        Err(notice) => return fail_outcome(hub, &store, repo_id, run_id, branch, notice),
    };

    if let Err(err) = push_branch_to_origin(repo_path, &branch, hub.hub_home(), &token, false).await
    {
        let safe = scrub(hub.hub_home(), &token, &err.to_string());
        let notice = format!(
            "PR-per-swarm could not push branch `{branch}` to `{}/{}`: {safe}",
            binding.owner, binding.repo
        );
        return fail_outcome(hub, &store, repo_id, run_id, branch, notice);
    }

    let (linked, issue_numbers) = collect_linked_github_issues(&store, run_id);
    let pr_title = if title.trim().is_empty() {
        format!("Swarm {run_id}")
    } else {
        title.trim().to_owned()
    };
    let mut pr_body = build_swarm_pr_body(&pr_title, run_id, summary, &issue_numbers);
    if used_consented_fallback {
        pr_body.push_str("\n\n");
        pr_body.push_str(&format_local_base_merge_advice(&base));
    }
    let client = match GitHubClient::new(hub.integration_endpoints(), token.clone()) {
        Ok(c) => c.with_hub_home(hub.hub_home()),
        Err(err) => {
            let safe = scrub(hub.hub_home(), &token, &err.to_string());
            let notice = format!("PR-per-swarm client initialization failed: {safe}");
            return fail_outcome(hub, &store, repo_id, run_id, branch, notice);
        }
    };

    let pr_input = CreatePrInput {
        title: pr_title,
        body: Some(pr_body),
        head: branch.clone(),
        base,
        draft: binding.draft_pr_default,
    };

    match create_or_reuse_pull(&client, &binding, &pr_input).await {
        Ok((pr_number, pr_url, reused)) => finalize_opened_pr(
            hub, &store, repo_id, run_id, branch, linked, pr_number, pr_url, reused,
        ),
        Err(err) => {
            let safe = scrub(hub.hub_home(), &token, &err.to_string());
            let notice = format!(
                "PR-per-swarm could not open pull request for branch `{branch}` on `{}/{}`: {safe}",
                binding.owner, binding.repo
            );
            fail_outcome(hub, &store, repo_id, run_id, branch, notice)
        }
    }
}

#[allow(
    clippy::too_many_arguments,
    reason = "persists opened PR metadata across linked issues and emits system notice"
)]
fn finalize_opened_pr<E: TurnExecutor + 'static>(
    hub: &Arc<SwarmHub<E>>,
    store: &AdvisorStore,
    repo_id: &str,
    run_id: &str,
    branch: String,
    linked: Vec<ExternalIssueLink>,
    pr_number: u64,
    pr_url: String,
    reused: bool,
) -> PostCompletionPrOutcome {
    let now = Utc::now().to_rfc3339();
    for mut link in linked {
        link.pr_number = Some(pr_number);
        link.pr_url = Some(pr_url.clone());
        link.updated_at_utc.clone_from(&now);
        let _ = store.upsert_external_issue_link(&link);
    }
    let verb = if reused { "Updated existing" } else { "Opened" };
    let notice = format!("{verb} GitHub PR #{pr_number} for branch `{branch}`: {pr_url}");
    emit_system_notice(hub, store, repo_id, run_id, "github_pr", &notice);
    PostCompletionPrOutcome {
        attempted: true,
        branch: Some(branch),
        pr_number: Some(pr_number),
        pr_url: Some(pr_url),
        notice: Some(notice),
    }
}

async fn create_or_reuse_pull(
    client: &GitHubClient,
    binding: &GitHubRepoBinding,
    input: &CreatePrInput,
) -> Result<(u64, String, bool), GitHubError> {
    match client
        .create_pull(&binding.owner, &binding.repo, input)
        .await
    {
        Ok(pr) => Ok((pr.number, pr.html_url, false)),
        Err(GitHubError::Unprocessable(msg)) => {
            if let Ok(pulls) = client
                .list_pulls(&binding.owner, &binding.repo, Some("open"))
                .await
                && let Some(pr) = pulls.into_iter().find(|p| p.head_ref == input.head)
            {
                Ok((pr.number, pr.html_url, true))
            } else {
                Err(GitHubError::Unprocessable(msg))
            }
        }
        Err(err) => Err(err),
    }
}

async fn git_output(repo_path: &Path, args: &[&str]) -> std::io::Result<std::process::Output> {
    background_tokio_command("git")
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .kill_on_drop(true)
        .current_dir(repo_path)
        .output()
        .await
}

async fn resolve_pr_target_branch(repo_path: &Path, expected: &str, base: &str) -> String {
    let expected_ref = format!("refs/heads/{expected}");
    if git_output(repo_path, &["rev-parse", "--verify", &expected_ref])
        .await
        .is_ok_and(|o| o.status.success())
    {
        return expected.to_owned();
    }
    if let Ok(out) = git_output(repo_path, &["rev-parse", "--abbrev-ref", "HEAD"]).await
        && out.status.success()
    {
        let current = String::from_utf8_lossy(&out.stdout).trim().to_owned();
        if !current.is_empty() && current != "HEAD" && current != base {
            return current;
        }
    }
    expected.to_owned()
}

fn collect_linked_github_issues(
    store: &AdvisorStore,
    run_id: &str,
) -> (Vec<ExternalIssueLink>, Vec<u64>) {
    let linked: Vec<ExternalIssueLink> = store
        .list_external_issue_links()
        .unwrap_or_default()
        .into_iter()
        .filter(|l| {
            l.provider == IntegrationProvider::GitHub && l.run_id.as_deref() == Some(run_id)
        })
        .collect();
    let issue_numbers = linked
        .iter()
        .filter_map(|l| {
            l.external_id
                .trim()
                .parse::<u64>()
                .ok()
                .or_else(|| l.key.trim().trim_start_matches('#').parse::<u64>().ok())
        })
        .collect();
    (linked, issue_numbers)
}

fn fail_outcome<E: TurnExecutor + 'static>(
    hub: &Arc<SwarmHub<E>>,
    store: &AdvisorStore,
    repo_id: &str,
    run_id: &str,
    branch: String,
    notice: String,
) -> PostCompletionPrOutcome {
    emit_system_notice(hub, store, repo_id, run_id, "github_pr_error", &notice);
    PostCompletionPrOutcome {
        attempted: true,
        branch: Some(branch),
        notice: Some(notice),
        ..Default::default()
    }
}

/// Pushes a local branch to `origin` with non-interactive auth (`GIT_TERMINAL_PROMPT=0`)
/// and a bounded timeout. Only falls back to pushing `HEAD` when `allow_head_fallback` is true
/// (manual `POST /push-pr`); the automatic post-completion hook passes `false` so unrelated
/// checked-out commits are never silently pushed.
pub async fn push_branch_to_origin(
    repo_path: &Path,
    branch: &str,
    hub_home: &Path,
    active_token: &str,
    allow_head_fallback: bool,
) -> Result<(), GitHubError> {
    validate_safe_branch_name(branch)?;
    let branch_ref = format!("refs/heads/{branch}");
    let verify = git_output(repo_path, &["rev-parse", "--verify", &branch_ref])
        .await
        .map_err(|e| GitHubError::GitPush(scrub(hub_home, active_token, &e.to_string())))?;
    let refspec = if verify.status.success() {
        format!("{branch_ref}:{branch_ref}")
    } else if allow_head_fallback {
        format!("HEAD:{branch_ref}")
    } else {
        return Err(GitHubError::GitPush(format!(
            "swarm branch '{branch}' not found locally; PR skipped"
        )));
    };
    let mut cmd = background_tokio_command("git");
    cmd.args(["push", "origin", &refspec])
        .env("GIT_TERMINAL_PROMPT", "0")
        .kill_on_drop(true)
        .current_dir(repo_path);
    let push = timeout(GIT_PUSH_TIMEOUT, cmd.output())
        .await
        .map_err(|_elapsed| {
            GitHubError::GitPush(format!(
                "git push timed out after {}s",
                GIT_PUSH_TIMEOUT.as_secs()
            ))
        })?
        .map_err(|e| GitHubError::GitPush(scrub(hub_home, active_token, &e.to_string())))?;
    if !push.status.success() {
        let out = format!(
            "{} {}",
            String::from_utf8_lossy(&push.stderr),
            String::from_utf8_lossy(&push.stdout)
        );
        return Err(GitHubError::GitPush(scrub(
            hub_home,
            active_token,
            out.trim(),
        )));
    }
    Ok(())
}

#[allow(
    clippy::too_many_arguments,
    reason = "evaluates consented fallback PR safety and records loud failure on unsafe HEAD"
)]
fn check_consented_fallback_pr<E: TurnExecutor + 'static>(
    hub: &Arc<SwarmHub<E>>,
    store: &AdvisorStore,
    repo_id: &str,
    repo_path: &Path,
    run_id: &str,
    branch: &str,
    base: &str,
    title: &str,
) -> Result<Option<String>, PostCompletionPrOutcome> {
    if git::branch_exists(repo_path, branch) {
        return Ok(None);
    }
    let Ok(broker) = hub.resolve_run_broker(repo_id, run_id) else {
        return Ok(None);
    };
    let ctx = build_fallback_pr_context(repo_path, &broker);
    match evaluate_fallback_pr_safety(&ctx) {
        FallbackPrDecision::NotConsented => Ok(None),
        FallbackPrDecision::SafeToBranchAndPush { head_sha, .. } => Ok(Some(head_sha)),
        FallbackPrDecision::Unsafe { detail, .. } => {
            let loud_notice = format!(
                "{PR_FALLBACK_BLOCKED_MARKER} Automatic PR push blocked for branch `{branch}`: {detail} Use \"{PR_FALLBACK_PUSH_OPTION}\" to push and open the PR manually."
            );
            append_blocked_pr_to_run_summary(store, run_id, &loud_notice);
            if let Err(err) = hub.ensure_pr_fallback_blocked_escalation(
                repo_id, run_id, branch, base, title, &detail,
            ) {
                tracing::error!(
                    repo_id,
                    run_id,
                    %err,
                    "failed to raise blocked-PR Decision Card"
                );
            }
            Err(fail_outcome(
                hub,
                store,
                repo_id,
                run_id,
                branch.to_owned(),
                loud_notice,
            ))
        }
    }
}

fn materialize_fallback_branch(
    repo_path: &Path,
    branch: &str,
    pending_head_sha: Option<&str>,
    hub_home: &Path,
    token: &str,
) -> Result<bool, String> {
    let Some(head_sha) = pending_head_sha else {
        return Ok(false);
    };
    validate_safe_branch_name(branch)
        .map_err(|e| e.to_string())
        .and_then(|()| {
            git::create_branch_at(repo_path, branch, head_sha).map_err(|e| e.to_string())
        })
        .map_err(|err| {
            let safe = scrub(hub_home, token, &err);
            format!(
                "PR-per-swarm could not create fallback branch `{branch}` at `{head_sha}`: {safe}"
            )
        })?;
    Ok(true)
}

fn build_fallback_pr_context(
    repo_path: &Path,
    broker: &crate::adapters::broker::SwarmBroker,
) -> FallbackPrContext {
    let inherit_consented = broker.has_inherit_workspace_consent().unwrap_or(false);
    if !inherit_consented {
        return FallbackPrContext {
            inherit_consented: false,
            run_start_sha: None,
            current_head_sha: None,
            start_is_ancestor_of_head: false,
            working_tree_dirty: false,
            current_branch: None,
            run_base_branch: None,
            commits_since_start: Vec::new(),
            non_run_commits: Vec::new(),
        };
    }
    let run_start_sha = broker.base_sha().ok().flatten();
    let current_head_sha = git::head_sha(repo_path).ok();
    let start_is_ancestor_of_head = match (run_start_sha.as_deref(), current_head_sha.as_deref()) {
        (Some(start), Some(head)) if !start.trim().is_empty() && !head.trim().is_empty() => {
            git::is_ancestor(repo_path, start, head)
        }
        _ => false,
    };
    let working_tree_dirty = !git::is_working_tree_clean(repo_path).unwrap_or(false);
    let current_branch = git::current_branch(repo_path);
    let run_base_branch = broker.base_branch().ok().flatten();
    let (commits_since_start, non_run_commits) =
        match (run_start_sha.as_deref(), current_head_sha.as_deref()) {
            (Some(start), Some(head)) if start_is_ancestor_of_head => {
                let commits =
                    git::commits_not_covered(repo_path, start, head, &[]).unwrap_or_default();
                let non_run = broker
                    .unapproved_commits_since_base(start, head)
                    .unwrap_or_else(|_| vec![head.to_owned()]);
                (commits, non_run)
            }
            _ => (Vec::new(), Vec::new()),
        };
    FallbackPrContext {
        inherit_consented,
        run_start_sha,
        current_head_sha,
        start_is_ancestor_of_head,
        working_tree_dirty,
        current_branch,
        run_base_branch,
        commits_since_start,
        non_run_commits,
    }
}

fn append_blocked_pr_to_run_summary(store: &AdvisorStore, run_id: &str, loud_notice: &str) {
    let Ok(runs) = store.list_run_records() else {
        return;
    };
    let Some(mut rec) = runs.into_iter().find(|r| r.run_id == run_id) else {
        return;
    };
    if !rec.summary.contains(PR_FALLBACK_BLOCKED_MARKER) {
        if rec.summary.trim().is_empty() {
            loud_notice.clone_into(&mut rec.summary);
        } else {
            rec.summary = format!("{}\n\n{loud_notice}", rec.summary.trim_end());
        }
        let _ = store.upsert_run_record(&rec);
    }
}

fn scrub(hub_home: &Path, active_token: &str, raw: &str) -> String {
    let step1 = redact_with_vault_secrets(hub_home, raw);
    redact_text_with_secrets(&step1, &[active_token])
}

fn emit_system_notice<E: TurnExecutor + 'static>(
    hub: &Arc<SwarmHub<E>>,
    store: &AdvisorStore,
    repo_id: &str,
    run_id: &str,
    kind: &str,
    notice: &str,
) {
    if let Ok(msg) = store.append_message("system", notice, Some(kind), Some(run_id)) {
        hub.emit(HubEvent::AdvisorMessage {
            repo_id: repo_id.to_owned(),
            message: msg,
        });
    }
    hub.emit(HubEvent::ReposUpdated);
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, reason = "unit tests")]
mod tests {
    use std::fs;
    use std::process::Command;

    use tempfile::TempDir;

    use super::*;
    use crate::adapters::drivers::{BoxTurnFuture, TurnOutcome, TurnRequest};
    use crate::adapters::secrets::set_secret;
    use crate::core::integrations::RepoIntegrationsConfig;

    #[derive(Debug, Default)]
    struct DummyExec;
    impl TurnExecutor for DummyExec {
        fn execute_turn(&self, _: TurnRequest) -> BoxTurnFuture<'_> {
            Box::pin(async move {
                Ok(TurnOutcome {
                    session_id: None,
                    final_text: "ok".into(),
                    quota_exhausted: false,
                })
            })
        }
    }

    fn run_git(dir: &Path, args: &[&str]) {
        let ok = Command::new("git")
            .args(args)
            .current_dir(dir)
            .status()
            .unwrap()
            .success();
        assert!(ok, "git {args:?}");
    }

    #[tokio::test]
    async fn auto_hook_skips_when_swarm_branch_missing_without_pushing_head() {
        let tmp = TempDir::new().unwrap();
        let p = tmp.path();
        let (home, repo_dir, bare) = (p.join("hub"), p.join("repo"), p.join("origin.git"));
        fs::create_dir_all(&repo_dir).unwrap();
        fs::create_dir_all(&bare).unwrap();
        run_git(&bare, &["init", "--bare", "-q"]);
        run_git(&repo_dir, &["init", "-q", "-b", "main"]);
        run_git(&repo_dir, &["config", "user.email", "t@t"]);
        run_git(&repo_dir, &["config", "user.name", "T"]);
        fs::write(repo_dir.join("a.txt"), "base\n").unwrap();
        run_git(&repo_dir, &["add", "."]);
        run_git(&repo_dir, &["commit", "-q", "-m", "base"]);
        let bare_str = bare.display().to_string();
        run_git(&repo_dir, &["remote", "add", "origin", &bare_str]);
        run_git(&repo_dir, &["push", "-q", "-u", "origin", "main"]);
        // Stay on base branch `main` with no swarm branch created.

        set_secret(&home, "GITHUB_TOKEN", "ghp_test_missing_branch_tok").unwrap();
        let hub = Arc::new(SwarmHub::open(home, Arc::new(DummyExec)).unwrap());
        let reg = hub.register_repo(&repo_dir).unwrap();
        let store = AdvisorStore::open(&repo_dir).unwrap();
        store
            .save_repo_integrations(&RepoIntegrationsConfig {
                github: Some(GitHubRepoBinding {
                    owner: "acme".into(),
                    repo: "demo".into(),
                    pr_per_swarm: true,
                    draft_pr_default: true,
                    base_branch: Some("main".into()),
                    auto_detected: false,
                }),
                linear: None,
            })
            .unwrap();

        let out = run_post_completion_pr_hook(&hub, &reg.id, "run-miss", "No Branch", "Done").await;
        assert!(out.attempted);
        assert!(out.pr_number.is_none());
        let note = out.notice.unwrap_or_default();
        assert!(note.contains("not found locally"), "got: {note}");
        // Verify origin did NOT receive the swarm branch or feature/wip.
        let expected_ref = format!(
            "refs/heads/{}",
            build_swarm_pr_branch("run-miss", "No Branch")
        );
        let check = Command::new("git")
            .args(["rev-parse", "--verify", &expected_ref])
            .current_dir(&bare)
            .status()
            .unwrap();
        assert!(!check.success(), "origin must not receive unrequested HEAD");
    }

    #[test]
    fn attach_run_clears_stale_pr_on_new_run_and_preserves_same_run_pr() {
        let tmp = TempDir::new().unwrap();
        let store = AdvisorStore::open(tmp.path()).unwrap();
        let mut link = ExternalIssueLink {
            id: "lnk_lin_1".into(),
            provider: IntegrationProvider::Linear,
            external_id: "lin_iss_1".into(),
            key: "ENG-1".into(),
            title: "Re-imported issue".into(),
            url: "https://linear.app/acme/issue/ENG-1".into(),
            brief_id: Some("brief-2".into()),
            run_id: Some("run-1".into()),
            pr_number: Some(42),
            pr_url: Some("https://github.com/acme/demo/pull/42".into()),
            created_at_utc: "2026-12-04T00:00:00Z".into(),
            updated_at_utc: "2026-12-04T00:01:00Z".into(),
        };
        store.upsert_external_issue_link(&link).unwrap();

        attach_run_to_brief_issue_link(&store, "brief-2", "run-2");
        let rebound = store.find_issue_link_by_run("run-2").unwrap().unwrap();
        assert_eq!(rebound.run_id.as_deref(), Some("run-2"));
        assert_eq!(rebound.pr_number, None);
        assert_eq!(rebound.pr_url, None);

        link = rebound;
        let pr_url = "https://github.com/acme/demo/pull/99";
        link.pr_number = Some(99);
        link.pr_url = Some(pr_url.into());
        store.upsert_external_issue_link(&link).unwrap();

        attach_run_to_brief_issue_link(&store, "brief-2", "run-2");
        let p = store.find_issue_link_by_run("run-2").unwrap().unwrap();
        assert_eq!(
            (p.run_id.as_deref(), p.pr_number, p.pr_url.as_deref()),
            (Some("run-2"), Some(99), Some(pr_url))
        );
    }
}
