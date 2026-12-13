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
use crate::adapters::hub::store::AdvisorStore;
use crate::adapters::hub::types::HubEvent;
use crate::adapters::hub::{HubError, SwarmHub};
use crate::adapters::integrations::{
    ResolvedGitHubToken, detect_github_origin, resolve_github_token_for_repo,
};
use crate::adapters::platform::background_tokio_command;
use crate::adapters::secrets::redact_with_vault_secrets;
use crate::core::error::CoreError;
use crate::core::escalation::{PR_FALLBACK_BLOCKED_MARKER, PR_FALLBACK_PUSH_OPTION};
use crate::core::github::{
    CreatePrInput, build_swarm_pr_body_with_reports, build_swarm_pr_branch,
    validate_safe_branch_name,
};
use crate::core::github_scope::repo_github_token_secret_key;
use crate::core::integrations::{
    ExternalIssueLink, GitHubRepoBinding, IntegrationProvider, PrBabysitMode,
};
use crate::core::policy::{
    FallbackPrContext, FallbackPrDecision, evaluate_fallback_pr_safety,
    format_local_base_merge_advice,
};
use crate::core::secrets::redact_text_with_secrets;

const GIT_PUSH_TIMEOUT: Duration = Duration::from_secs(60);

/// Renders the Pull Request body for `run_id`, enriching [`crate::core::github::build_swarm_pr_body`] with any
/// persisted Council Scorecard and Jev Routing summary from the run's `run.db` (redacting
/// vault secrets and omitting raw `.swarm/` paths).
pub fn render_run_pr_body<E: TurnExecutor + 'static>(
    hub: &Arc<SwarmHub<E>>,
    repo_id: &str,
    run_id: &str,
    title: &str,
    summary: &str,
    linked_issue_numbers: &[u64],
) -> String {
    let secrets: Vec<String> = crate::adapters::secrets::load_secret_env_map(hub.hub_home())
        .into_values()
        .collect();
    let (council, jev) = match hub.resolve_run_broker(repo_id, run_id) {
        Ok(broker) => {
            let council = broker.get_council_summary().ok().flatten();
            let jev = broker.jev_status_summary().ok().flatten();
            (council, jev)
        }
        Err(_) => (None, None),
    };
    build_swarm_pr_body_with_reports(
        title,
        run_id,
        summary,
        linked_issue_numbers,
        council.as_ref(),
        jev.as_ref(),
        &secrets,
    )
}

/// Result of running the post-completion PR-per-swarm hook.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PostCompletionPrOutcome {
    pub attempted: bool,
    pub branch: Option<String>,
    pub pr_number: Option<u64>,
    pub pr_url: Option<String>,
    pub notice: Option<String>,
}

/// Returns the repository's configured base branch (trimmed and non-empty), defaulting to `"main"`.
pub(super) fn effective_base_branch(binding: &GitHubRepoBinding) -> &str {
    binding
        .base_branch
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("main")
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
    let base = effective_base_branch(gh);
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

    let base = effective_base_branch(&binding).to_owned();
    let repo_path = Path::new(&repo.path);
    let expected_branch = build_swarm_pr_branch(run_id, title);
    let branch = resolve_pr_target_branch(repo_path, &expected_branch, &base).await;
    if branch == base {
        let notice = format!(
            "PR-per-swarm skipped: resolved target branch `{branch}` matches base branch `{base}`."
        );
        return fail_outcome(hub, &store, repo_id, run_id, branch, notice);
    }

    let pending_fallback_branch_sha = match check_consented_fallback_pr(
        hub, &store, repo_id, repo_path, run_id, &branch, &base, title,
    ) {
        Ok(sha) => sha,
        Err(blocked) => return blocked,
    };

    let Some(resolved) = resolve_github_token_for_repo(hub.hub_home(), Some(repo_id)).await else {
        let project_key = repo_github_token_secret_key(repo_id);
        let notice = format!(
            "PR-per-swarm skipped for branch `{branch}`: no GitHub token configured in Settings -> Integrations (save `{project_key}` or `GITHUB_TOKEN`)."
        );
        return fail_outcome(hub, &store, repo_id, run_id, branch, notice);
    };

    let used_consented_fallback = match materialize_fallback_branch(
        repo_path,
        &branch,
        pending_fallback_branch_sha.as_deref(),
        hub.hub_home(),
        &resolved.token,
    ) {
        Ok(used) => used,
        Err(notice) => return fail_outcome(hub, &store, repo_id, run_id, branch, notice),
    };

    push_and_create_pull_for_branch(
        hub,
        store,
        PushPrParams {
            repo_id,
            repo_path,
            run_id,
            title,
            summary,
            branch,
            base,
            binding: &binding,
            resolved: &resolved,
            include_local_base_merge_advice: used_consented_fallback,
        },
    )
    .await
}

/// Executes the owner-approved one-click "Push and open PR" action from a blocked-PR Decision
/// Card: creates `swarm/<run>-<slug>` at current `HEAD` (without switching checkout) if it does
/// not already exist, pushes it to `origin`, opens (or reuses) the PR with `Closes #N` for each
/// linked issue and merge-commit advice, and updates linked issue metadata.
pub async fn push_and_open_pr_for_run<E: TurnExecutor + 'static>(
    hub: &Arc<SwarmHub<E>>,
    repo_id: &str,
    run_id: &str,
) -> PostCompletionPrOutcome {
    let Ok((repo, store)) = hub.open_store(repo_id) else {
        return PostCompletionPrOutcome::default();
    };
    let Some(binding) = store.get_repo_integrations().ok().and_then(|c| c.github) else {
        return fail_outcome(
            hub,
            &store,
            repo_id,
            run_id,
            String::new(),
            "Manual PR push skipped: no GitHub repository binding configured.".to_owned(),
        );
    };
    let run_rec = store
        .list_run_records()
        .ok()
        .and_then(|runs| runs.into_iter().find(|r| r.run_id == run_id));
    let title = run_rec
        .as_ref()
        .map(|r| r.title.clone())
        .filter(|t| !t.trim().is_empty())
        .unwrap_or_else(|| run_id.to_owned());
    let summary = run_rec
        .as_ref()
        .map(|r| r.summary.clone())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| format!("Swarm run `{run_id}`."));
    let base = effective_base_branch(&binding).to_owned();
    let repo_path = Path::new(&repo.path);
    let branch = build_swarm_pr_branch(run_id, &title);

    let Some(resolved) = resolve_github_token_for_repo(hub.hub_home(), Some(repo_id)).await else {
        let project_key = repo_github_token_secret_key(repo_id);
        let notice = format!(
            "Manual PR push skipped for branch `{branch}`: no GitHub token configured in Settings -> Integrations (save `{project_key}` or `GITHUB_TOKEN`)."
        );
        return fail_outcome(hub, &store, repo_id, run_id, branch, notice);
    };

    if !git::branch_exists(repo_path, &branch) {
        let head_sha = match git::head_sha(repo_path) {
            Ok(sha) => sha,
            Err(err) => {
                let safe = scrub(hub.hub_home(), &resolved.token, &err.to_string());
                let notice =
                    format!("Manual PR push could not resolve HEAD for branch `{branch}`: {safe}");
                return fail_outcome(hub, &store, repo_id, run_id, branch, notice);
            }
        };
        if let Err(notice) = materialize_fallback_branch(
            repo_path,
            &branch,
            Some(&head_sha),
            hub.hub_home(),
            &resolved.token,
        ) {
            return fail_outcome(hub, &store, repo_id, run_id, branch, notice);
        }
    }

    push_and_create_pull_for_branch(
        hub,
        store,
        PushPrParams {
            repo_id,
            repo_path,
            run_id,
            title: &title,
            summary: &summary,
            branch,
            base,
            binding: &binding,
            resolved: &resolved,
            include_local_base_merge_advice: true,
        },
    )
    .await
}

/// Metadata for a Pull Request opened by the CLI `swarm-runner run --open-pr` lifecycle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CliOpenedPr {
    pub pr_number: u64,
    pub pr_url: Option<String>,
    pub branch: String,
    pub head_sha: String,
}

/// Pushes the run's swarm branch and opens (or reuses) a Pull Request for CLI `--open-pr`,
/// honoring `pr_base_override` over the repository binding's default base branch and deferring
/// babysitter registration to the caller's resolved CLI plan.
pub async fn open_pr_for_cli_run<E: TurnExecutor + 'static>(
    hub: &Arc<SwarmHub<E>>,
    repo_id: &str,
    run_id: &str,
    title: &str,
    summary: &str,
    pr_base_override: Option<&str>,
) -> Result<CliOpenedPr, HubError> {
    let (repo, store) = hub.open_store(repo_id)?;
    let repo_path = Path::new(&repo.path);
    let binding = if let Some(saved) = store.get_repo_integrations()?.github {
        saved
    } else if let Some((owner, repo_name)) = detect_github_origin(repo_path) {
        GitHubRepoBinding {
            owner,
            repo: repo_name,
            auto_detected: true,
            ..Default::default()
        }
    } else {
        return Err(HubError::Core(CoreError::InvalidConfig(
            "GitHub repository binding is not configured".to_owned(),
        )));
    };

    let base = pr_base_override
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map_or_else(|| effective_base_branch(&binding).to_owned(), str::to_owned);
    let expected_branch = build_swarm_pr_branch(run_id, title);
    let branch = resolve_pr_target_branch(repo_path, &expected_branch, &base).await;
    if branch == base {
        return Err(HubError::Core(CoreError::InvalidConfig(format!(
            "resolved target branch `{branch}` matches base branch `{base}`"
        ))));
    }

    let resolved = resolve_github_token_for_repo(hub.hub_home(), Some(repo_id))
        .await
        .ok_or_else(|| {
            HubError::Core(CoreError::InvalidConfig(
                "GitHub token is not configured".to_owned(),
            ))
        })?;

    if !git::branch_exists(repo_path, &branch) {
        let head_sha = git::head_sha(repo_path)
            .map_err(|err| HubError::InvalidPath(format!("failed to resolve HEAD: {err}")))?;
        if let Err(notice) = materialize_fallback_branch(
            repo_path,
            &branch,
            Some(&head_sha),
            hub.hub_home(),
            &resolved.token,
        ) {
            return Err(HubError::InvalidPath(notice));
        }
    }

    // Defer babysitter registration to the CLI lifecycle caller so CLI overrides
    // (`--no-babysit-pr`, `--babysit-max-fix-rounds`, `auto_merge_enabled = false`) govern.
    let mut pr_binding = binding.clone();
    pr_binding.babysit_pr = PrBabysitMode::Off;

    let branch_copy = branch.clone();
    let outcome = push_and_create_pull_for_branch(
        hub,
        store,
        PushPrParams {
            repo_id,
            repo_path,
            run_id,
            title,
            summary,
            branch,
            base,
            binding: &pr_binding,
            resolved: &resolved,
            include_local_base_merge_advice: false,
        },
    )
    .await;

    let Some(pr_number) = outcome.pr_number else {
        return Err(HubError::InvalidPath(
            outcome
                .notice
                .unwrap_or_else(|| "failed to open pull request".to_owned()),
        ));
    };
    let head_sha = git::resolve_commit_sha(repo_path, &format!("refs/heads/{branch_copy}"))
        .unwrap_or_default();
    Ok(CliOpenedPr {
        pr_number,
        pr_url: outcome.pr_url,
        branch: branch_copy,
        head_sha,
    })
}

struct PushPrParams<'a> {
    repo_id: &'a str,
    repo_path: &'a Path,
    run_id: &'a str,
    title: &'a str,
    summary: &'a str,
    branch: String,
    base: String,
    binding: &'a GitHubRepoBinding,
    resolved: &'a ResolvedGitHubToken,
    include_local_base_merge_advice: bool,
}

async fn push_and_create_pull_for_branch<E: TurnExecutor + 'static>(
    hub: &Arc<SwarmHub<E>>,
    store: AdvisorStore,
    p: PushPrParams<'_>,
) -> PostCompletionPrOutcome {
    if let Err(err) = push_branch_to_origin(
        p.repo_path,
        &p.branch,
        hub.hub_home(),
        &p.resolved.token,
        false,
    )
    .await
    {
        let safe = scrub(hub.hub_home(), &p.resolved.token, &err.to_string());
        let notice = format!(
            "PR-per-swarm could not push branch `{}` to `{}/{}`: {safe}",
            p.branch, p.binding.owner, p.binding.repo
        );
        return fail_outcome(hub, &store, p.repo_id, p.run_id, p.branch, notice);
    }

    let (linked, issue_numbers) = collect_linked_github_issues(&store, p.run_id);
    let pr_title = if p.title.trim().is_empty() {
        format!("Swarm {}", p.run_id)
    } else {
        p.title.trim().to_owned()
    };
    let mut pr_body = render_run_pr_body(
        hub,
        p.repo_id,
        p.run_id,
        &pr_title,
        p.summary,
        &issue_numbers,
    );
    if p.include_local_base_merge_advice {
        pr_body.push_str("\n\n");
        pr_body.push_str(&format_local_base_merge_advice(&p.base));
    }
    let client = match GitHubClient::new(hub.integration_endpoints(), p.resolved.token.clone()) {
        Ok(c) => c
            .with_hub_home(hub.hub_home())
            .with_token_origin(p.resolved.origin())
            .with_project_token_key(repo_github_token_secret_key(p.repo_id)),
        Err(err) => {
            let safe = scrub(hub.hub_home(), &p.resolved.token, &err.to_string());
            let notice = format!("PR-per-swarm client initialization failed: {safe}");
            return fail_outcome(hub, &store, p.repo_id, p.run_id, p.branch, notice);
        }
    };

    let pr_input = CreatePrInput {
        title: pr_title,
        body: Some(pr_body),
        head: p.branch.clone(),
        base: p.base,
        draft: p.binding.draft_pr_default,
    };

    match create_or_reuse_pull(&client, p.binding, &pr_input).await {
        Ok((pr_number, pr_url, pr_head_sha, reused)) => {
            let branch_for_babysit = p.branch.clone();
            let outcome = finalize_opened_pr(
                hub, &store, p.repo_id, p.run_id, p.branch, linked, pr_number, pr_url, reused,
            );
            if p.binding.babysit_pr.is_enabled() {
                let head_sha = if pr_head_sha.trim().is_empty() {
                    git::resolve_commit_sha(
                        p.repo_path,
                        &format!("refs/heads/{branch_for_babysit}"),
                    )
                    .unwrap_or_default()
                } else {
                    pr_head_sha
                };
                if let Err(err) = super::pr_babysit::start_pr_babysitter(
                    hub,
                    p.repo_id,
                    p.run_id,
                    &branch_for_babysit,
                    pr_number,
                    &head_sha,
                )
                .await
                {
                    tracing::warn!(
                        repo_id = p.repo_id,
                        pr_number,
                        %err,
                        "PR babysitter failed to register after PR creation"
                    );
                }
            }
            outcome
        }
        Err(err) => {
            let safe = scrub(hub.hub_home(), &p.resolved.token, &err.to_string());
            let notice = format!(
                "PR-per-swarm could not open pull request for branch `{}` on `{}/{}`: {safe}",
                p.branch, p.binding.owner, p.binding.repo
            );
            fail_outcome(hub, &store, p.repo_id, p.run_id, p.branch, notice)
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
) -> Result<(u64, String, String, bool), GitHubError> {
    match client
        .create_pull(&binding.owner, &binding.repo, input)
        .await
    {
        Ok(pr) => Ok((pr.number, pr.html_url, pr.head_sha, false)),
        Err(GitHubError::Unprocessable(msg)) => {
            if let Ok(pulls) = client
                .list_pulls(&binding.owner, &binding.repo, Some("open"))
                .await
                && let Some(pr) = pulls.into_iter().find(|p| p.head_ref == input.head)
            {
                Ok((pr.number, pr.html_url, pr.head_sha, true))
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
    if git_output(
        repo_path,
        &["rev-parse", "--verify", "--end-of-options", &expected_ref],
    )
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
    let verify = git_output(
        repo_path,
        &["rev-parse", "--verify", "--end-of-options", &branch_ref],
    )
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
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::too_many_lines,
    reason = "unit tests"
)]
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
                    ..Default::default()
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

    #[tokio::test]
    async fn resolving_blocked_pr_card_with_push_option_branches_pushes_and_opens_pr() {
        use std::net::SocketAddr;
        use std::sync::{
            Mutex,
            atomic::{AtomicUsize, Ordering},
        };

        use axum::{
            Json, Router, extract::State, http::Method, http::StatusCode, http::Uri,
            routing::any as any_route,
        };
        use serde_json::{Value, json};

        use crate::adapters::broker::{AddWorkerParams, SwarmBroker};
        use crate::adapters::config::ModelsConfig;
        use crate::adapters::hub::types::RunRecord;
        use crate::adapters::integrations::IntegrationEndpoints;
        use crate::core::escalation::{
            PR_FALLBACK_PUSH_OPTION, PR_FALLBACK_SKIP_OPTION, is_pr_fallback_blocked_escalation,
        };
        use crate::core::types::{MemberName, ProofTier, RoleId, WorkflowMode, WorkspaceMode};

        #[derive(Default)]
        struct MockState {
            hits: AtomicUsize,
            head: Mutex<String>,
            body: Mutex<String>,
        }

        async fn handler(
            State(st): State<Arc<MockState>>,
            method: Method,
            uri: Uri,
            raw: String,
        ) -> (StatusCode, Json<Value>) {
            if method == Method::POST && uri.path() == "/repos/acme/demo/pulls" {
                st.hits.fetch_add(1, Ordering::SeqCst);
                let parsed: Value = serde_json::from_str(&raw).unwrap_or(Value::Null);
                let head = parsed["head"].as_str().unwrap_or("").to_owned();
                let base = parsed["base"].as_str().unwrap_or("main").to_owned();
                let body = parsed["body"].as_str().unwrap_or("").to_owned();
                *st.head.lock().unwrap() = head.clone();
                *st.body.lock().unwrap() = body.clone();
                return (
                    StatusCode::CREATED,
                    Json(json!({
                        "number": 202,
                        "title": parsed["title"].as_str().unwrap_or("PR"),
                        "body": body,
                        "state": "open",
                        "draft": true,
                        "merged": false,
                        "mergeable_state": "clean",
                        "head": { "ref": head, "sha": "abcd1234" },
                        "base": { "ref": base },
                        "html_url": "https://github.com/acme/demo/pull/202",
                        "user": { "login": "swarm-bot" },
                        "additions": 1,
                        "deletions": 0,
                        "changed_files": 1,
                        "created_at": "2026-12-09T00:00:00Z",
                        "updated_at": "2026-12-09T00:00:00Z"
                    })),
                );
            }
            (
                StatusCode::NOT_FOUND,
                Json(json!({ "message": "not found" })),
            )
        }

        let mock = Arc::new(MockState::default());
        let listener = tokio::net::TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0)))
            .await
            .unwrap();
        let addr = listener.local_addr().unwrap();
        let app = Router::new()
            .fallback(any_route(handler))
            .with_state(Arc::clone(&mock));
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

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

        set_secret(&home, "GITHUB_TOKEN", "ghp_test_b2_manual_push_tok").unwrap();
        let hub = Arc::new(SwarmHub::open(home, Arc::new(DummyExec)).unwrap());
        hub.set_integration_endpoints(IntegrationEndpoints::new(
            format!("http://{addr}"),
            format!("http://{addr}/graphql"),
        ));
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
                    ..Default::default()
                }),
                linear: None,
            })
            .unwrap();

        let run_id = "run-b2-manual-push";
        let title = "Blocked PR manual action";
        let run_dir = repo_dir.join(".swarm/runs").join(run_id);
        let (broker, _) = SwarmBroker::open_with_models_config(
            repo_dir.clone(),
            run_dir.clone(),
            ModelsConfig::default(),
        )
        .unwrap();
        broker.set_inherit_workspace_consent(true).unwrap();
        let coord = MemberName::coordinator();
        broker
            .add_worker(
                &coord,
                AddWorkerParams {
                    name: "builder-1".into(),
                    role: RoleId::Builder,
                    brief: "work".into(),
                    model: None,
                    workspace: WorkspaceMode::Inherit,
                    channels: vec!["main".into()],
                    fork: None,
                    owned_paths: Vec::new(),
                },
            )
            .unwrap();
        broker
            .add_worker(
                &coord,
                AddWorkerParams {
                    name: "rev-1".into(),
                    role: RoleId::Reviewer,
                    brief: "review".into(),
                    model: None,
                    workspace: WorkspaceMode::Inherit,
                    channels: vec!["main".into()],
                    fork: None,
                    owned_paths: Vec::new(),
                },
            )
            .unwrap();
        store
            .upsert_run_record(&RunRecord {
                run_id: run_id.into(),
                title: title.into(),
                goal: "Goal".into(),
                run_dir: run_dir.to_string_lossy().into_owned(),
                proof_tier: ProofTier::Standard,
                workflow_mode: WorkflowMode::Standard,
                status: "completed".into(),
                started_at_utc: "2026-12-09T00:00:00Z".into(),
                finished_at_utc: Some("2026-12-09T00:10:00Z".into()),
                summary: "Completed".into(),
            })
            .unwrap();
        store
            .upsert_external_issue_link(&ExternalIssueLink {
                id: "lnk-b2-37".into(),
                provider: IntegrationProvider::GitHub,
                external_id: "37".into(),
                key: "#37".into(),
                title: "Issue #37".into(),
                url: "https://github.com/acme/demo/issues/37".into(),
                brief_id: Some("brief-37".into()),
                run_id: Some(run_id.into()),
                pr_number: None,
                pr_url: None,
                created_at_utc: "2026-12-09T00:00:00Z".into(),
                updated_at_utc: "2026-12-09T00:00:00Z".into(),
            })
            .unwrap();

        // Land an approved run commit, then an unrelated commit so auto-PR blocks and raises card.
        fs::write(repo_dir.join("run.txt"), "run\n").unwrap();
        run_git(&repo_dir, &["add", "."]);
        run_git(&repo_dir, &["commit", "-q", "-m", "run work"]);
        broker
            .record_qa_signoff(
                &MemberName::parse_any("rev-1").unwrap(),
                Some(&MemberName::parse_any("builder-1").unwrap()),
                true,
                "ok",
                "tests pass",
                vec!["cargo test".into()],
            )
            .unwrap();
        fs::write(repo_dir.join("extra.txt"), "extra\n").unwrap();
        run_git(&repo_dir, &["add", "."]);
        run_git(&repo_dir, &["commit", "-q", "-m", "owner extra commit"]);
        let head_sha = git::head_sha(&repo_dir).unwrap();

        let blocked = run_post_completion_pr_hook(&hub, &reg.id, run_id, title, "Done").await;
        assert!(blocked.pr_number.is_none());
        assert_eq!(mock.hits.load(Ordering::SeqCst), 0);

        let card = store
            .list_escalations()
            .unwrap()
            .into_iter()
            .find(|e| e.run_id == run_id && is_pr_fallback_blocked_escalation(e))
            .expect("blocked-PR Decision Card");

        // Owner selects "Push and open PR" on the Decision Card -> creates branch, pushes, opens PR.
        hub.resolve_escalation_by_user(
            &reg.id,
            &card.id,
            None,
            Some(PR_FALLBACK_PUSH_OPTION),
            None,
            false,
        )
        .unwrap();

        for _ in 0..80 {
            if mock.hits.load(Ordering::SeqCst) > 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert_eq!(
            mock.hits.load(Ordering::SeqCst),
            1,
            "selecting Push and open PR on the blocked-PR card must hit POST /pulls"
        );
        let expected_branch = build_swarm_pr_branch(run_id, title);
        assert_eq!(*mock.head.lock().unwrap(), expected_branch);
        assert_eq!(git::current_branch(&repo_dir).as_deref(), Some("main"));
        let pushed_tip = Command::new("git")
            .args([
                "rev-parse",
                "--verify",
                &format!("refs/heads/{expected_branch}"),
            ])
            .current_dir(&bare)
            .output()
            .unwrap();
        assert!(pushed_tip.status.success());
        assert_eq!(String::from_utf8_lossy(&pushed_tip.stdout).trim(), head_sha);
        let pr_body = mock.body.lock().unwrap().clone();
        assert!(pr_body.contains("Closes #37"), "body: {pr_body}");
        assert!(
            pr_body.to_ascii_lowercase().contains("merge commit")
                && pr_body.to_ascii_lowercase().contains("squash"),
            "body: {pr_body}"
        );
        for _ in 0..40 {
            let linked = store
                .list_external_issue_links()
                .unwrap()
                .into_iter()
                .find(|l| l.id == "lnk-b2-37")
                .unwrap();
            if linked.pr_number == Some(202) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        let linked = store
            .list_external_issue_links()
            .unwrap()
            .into_iter()
            .find(|l| l.id == "lnk-b2-37")
            .unwrap();
        assert_eq!(linked.pr_number, Some(202));

        // Sanity check: selecting "Skip PR for now" on a separate blocked card must NOT hit POST /pulls.
        let skip_card = hub
            .ensure_pr_fallback_blocked_escalation(
                &reg.id,
                "run-b2-skip",
                "swarm/run-b2-skip",
                "main",
                "Skip test",
                "dirty tree",
            )
            .unwrap();
        hub.resolve_escalation_by_user(
            &reg.id,
            &skip_card.id,
            None,
            Some(PR_FALLBACK_SKIP_OPTION),
            None,
            false,
        )
        .unwrap();
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert_eq!(
            mock.hits.load(Ordering::SeqCst),
            1,
            "selecting Skip PR for now must not push or open a PR"
        );

        server.abort();
    }

    #[tokio::test]
    async fn pr_per_swarm_uses_per_project_token_and_surfaces_scope_aware_errors() {
        use std::net::SocketAddr;
        use std::sync::Mutex;

        use axum::{
            Json, Router,
            extract::State,
            http::{HeaderMap, Method, StatusCode, Uri, header},
            response::IntoResponse,
            routing::any as any_route,
        };
        use serde_json::{Value, json};

        use crate::adapters::integrations::IntegrationEndpoints;

        const HUB_TOK_403: &str = "ghp_hub_wide_missing_pr_write_secret_1234";
        const HUB_TOK_404: &str = "ghp_hub_wide_private_repo_404_secret_5678";
        const PROJ_TOK_OK: &str = "github_pat_project_override_pr_write_9999";

        #[derive(Default)]
        struct ScopeMock {
            seen_auth: Mutex<Vec<String>>,
        }

        async fn handler(
            State(st): State<Arc<ScopeMock>>,
            method: Method,
            uri: Uri,
            headers: HeaderMap,
            raw: String,
        ) -> impl IntoResponse {
            let auth = headers
                .get(header::AUTHORIZATION)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .to_owned();
            st.seen_auth.lock().unwrap().push(auth.clone());

            if auth == format!("Bearer {HUB_TOK_403}")
                && method == Method::POST
                && uri.path() == "/repos/acme/demo/pulls"
            {
                return (
                    StatusCode::FORBIDDEN,
                    [("x-accepted-github-permissions", "pull_requests=write")],
                    Json(json!({ "message": "Resource not accessible by personal access token" })),
                )
                    .into_response();
            }

            if auth == format!("Bearer {HUB_TOK_404}") {
                return (
                    StatusCode::NOT_FOUND,
                    Json(json!({ "message": "Not Found" })),
                )
                    .into_response();
            }

            if auth == format!("Bearer {PROJ_TOK_OK}")
                && method == Method::POST
                && uri.path() == "/repos/acme/demo/pulls"
            {
                let parsed: Value = serde_json::from_str(&raw).unwrap_or(Value::Null);
                let head = parsed["head"].as_str().unwrap_or("").to_owned();
                let base = parsed["base"].as_str().unwrap_or("main").to_owned();
                return (
                    StatusCode::CREATED,
                    Json(json!({
                        "number": 303,
                        "title": parsed["title"].as_str().unwrap_or("PR"),
                        "body": parsed["body"].as_str().unwrap_or(""),
                        "state": "open",
                        "draft": true,
                        "merged": false,
                        "mergeable_state": "clean",
                        "head": { "ref": head, "sha": "deadbeef" },
                        "base": { "ref": base },
                        "html_url": "https://github.com/acme/demo/pull/303",
                        "user": { "login": "swarm-bot" },
                        "additions": 1,
                        "deletions": 0,
                        "changed_files": 1,
                        "created_at": "2026-12-09T00:00:00Z",
                        "updated_at": "2026-12-09T00:00:00Z"
                    })),
                )
                    .into_response();
            }

            (
                StatusCode::UNAUTHORIZED,
                Json(json!({ "message": "unexpected token" })),
            )
                .into_response()
        }

        let mock = Arc::new(ScopeMock::default());
        let listener = tokio::net::TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0)))
            .await
            .unwrap();
        let addr = listener.local_addr().unwrap();
        let app = Router::new()
            .fallback(any_route(handler))
            .with_state(Arc::clone(&mock));
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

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

        let run_id = "run-scope-pr";
        let title = "Token scope PR";
        let branch = build_swarm_pr_branch(run_id, title);
        run_git(&repo_dir, &["checkout", "-q", "-b", &branch]);
        fs::write(repo_dir.join("work.txt"), "work\n").unwrap();
        run_git(&repo_dir, &["add", "."]);
        run_git(&repo_dir, &["commit", "-q", "-m", "work"]);

        let hub = Arc::new(SwarmHub::open(home.clone(), Arc::new(DummyExec)).unwrap());
        hub.set_integration_endpoints(IntegrationEndpoints::new(
            format!("http://{addr}"),
            format!("http://{addr}/graphql"),
        ));
        let reg = hub.register_repo(&repo_dir).unwrap();
        let project_key = repo_github_token_secret_key(&reg.id);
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
                    ..Default::default()
                }),
                linear: None,
            })
            .unwrap();

        // 1. Hub-wide token returning 403 surfaces Pull requests: write, token origin, and project key.
        set_secret(&home, "GITHUB_TOKEN", HUB_TOK_403).unwrap();
        let out_403 = run_post_completion_pr_hook(&hub, &reg.id, run_id, title, "Done").await;
        assert!(out_403.pr_number.is_none());
        let note_403 = out_403.notice.unwrap_or_default();
        assert!(
            note_403.contains("Pull requests: write"),
            "403 notice must name missing Pull requests: write permission: {note_403}"
        );
        assert!(
            note_403.contains("GITHUB_TOKEN") && note_403.contains(&project_key),
            "403 notice must name token origin and per-project vault key: {note_403}"
        );
        assert!(
            !note_403.contains(HUB_TOK_403),
            "403 notice must never leak raw token: {note_403}"
        );

        // 2. Hub-wide token returning 404 on private repo surfaces owner/repo, origin, and project key.
        set_secret(&home, "GITHUB_TOKEN", HUB_TOK_404).unwrap();
        let out_404 = run_post_completion_pr_hook(&hub, &reg.id, run_id, title, "Done").await;
        assert!(out_404.pr_number.is_none());
        let note_404 = out_404.notice.unwrap_or_default();
        assert!(
            note_404.contains("acme/demo")
                && note_404.contains("GITHUB_TOKEN")
                && note_404.contains(&project_key),
            "404 notice must name repo, token origin, and project key: {note_404}"
        );
        assert!(
            !note_404.contains(HUB_TOK_404),
            "404 notice must never leak raw token: {note_404}"
        );

        // 3. Per-project vault token overrides Hub-wide GITHUB_TOKEN and opens PR #303.
        set_secret(&home, &project_key, PROJ_TOK_OK).unwrap();
        let out_ok = run_post_completion_pr_hook(&hub, &reg.id, run_id, title, "Done").await;
        assert_eq!(out_ok.pr_number, Some(303), "notice: {:?}", out_ok.notice);
        assert_eq!(
            mock.seen_auth.lock().unwrap().last().map(String::as_str),
            Some(format!("Bearer {PROJ_TOK_OK}").as_str())
        );

        server.abort();
    }

    #[test]
    fn effective_base_branch_trims_and_defaults_to_main() {
        let mk = |base: Option<&str>| GitHubRepoBinding {
            owner: "acme".into(),
            repo: "demo".into(),
            pr_per_swarm: true,
            draft_pr_default: true,
            base_branch: base.map(str::to_owned),
            auto_detected: false,
            ..Default::default()
        };
        assert_eq!(effective_base_branch(&mk(None)), "main");
        assert_eq!(effective_base_branch(&mk(Some(""))), "main");
        assert_eq!(effective_base_branch(&mk(Some("   "))), "main");
        assert_eq!(effective_base_branch(&mk(Some("  develop  "))), "develop");
        assert_eq!(effective_base_branch(&mk(Some("release/v1"))), "release/v1");
    }
}
