//! Lands a completed run as a GitHub pull request: push `swarm/<run-id>` and open or refresh
//! the PR. Opening a PR does not stamp the run applied: that happens on a local apply or merge.

use std::borrow::Cow;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use swarm_core::council::CouncilRound;
use swarm_core::ports::DomainEvent;
use swarm_core::scheduler::RunState;
use swarm_core::types::Rigour;
use swarm_store::{HubRunEntry, HubStore};

use crate::client::{CreatePrRequest, GithubClient, PullRequestInfo};
use crate::error::GithubError;
use crate::git::{Git, check_branch, push};

/// Per-judge review coverage summary reported on a pull request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JudgeCoverageSummary {
    pub judge: String,
    pub reviewed_count: usize,
    pub total_count: usize,
    #[serde(default)]
    pub unreviewed_files: Vec<String>,
}

/// What the PR body reports about a run.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RunPrSummary {
    pub goal: String,
    pub rigour: Rigour,
    pub ticket_count: usize,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cost_usd: Option<f64>,
    /// The blind council ran with one model family only.
    pub degraded_single_family: bool,
    /// Audit notes on council adjustments (reduced council, owner cross-family overrides).
    #[serde(default)]
    pub council_notes: Vec<String>,
    /// Gate codes waived by an owner decision or the CLI, for audit.
    pub waived_gates: Vec<String>,
    /// Blind council per-judge review coverage from the final round.
    #[serde(default)]
    pub council_coverage: Vec<JudgeCoverageSummary>,
    /// Generated/vendored files excluded from line-by-line council review.
    #[serde(default)]
    pub generated_files: Vec<String>,
    /// Final check failures verified as inherited from an owner-acknowledged red baseline.
    #[serde(default)]
    pub inherited_baseline_failures: Vec<String>,
    /// Why the run must not be published: its confirmed P0/P1 findings are unresolved.
    #[serde(default)]
    pub delivery_refusal: Option<String>,
}

impl RunPrSummary {
    /// Goal, rigour and spend from the hub row; the rest from the caller.
    pub fn from_run(run: &HubRunEntry, ticket_count: usize, degraded_single_family: bool) -> Self {
        Self {
            goal: run.goal.clone(),
            rigour: run.rigour,
            ticket_count,
            input_tokens: run.total_input_tokens,
            output_tokens: run.total_output_tokens,
            cost_usd: run.total_cost_usd,
            degraded_single_family,
            council_notes: Vec::new(),
            waived_gates: Vec::new(),
            council_coverage: Vec::new(),
            generated_files: Vec::new(),
            inherited_baseline_failures: Vec::new(),
            delivery_refusal: None,
        }
    }

    /// Populates blind council coverage and generated-file exclusions from `round`.
    #[must_use]
    pub fn with_council_round(mut self, round: Option<&CouncilRound>) -> Self {
        let Some(round) = round else {
            return self;
        };
        self.degraded_single_family = round.degraded_single_family;
        self.council_coverage = round
            .judge_coverage
            .iter()
            .map(|(judge, cov)| JudgeCoverageSummary {
                judge: judge.as_str().to_owned(),
                reviewed_count: cov.reviewed_files.len(),
                total_count: cov.files_to_review.len(),
                unreviewed_files: cov.unreviewed_files(),
            })
            .collect();
        let mut generated = Vec::new();
        for cov in round.judge_coverage.values() {
            for path in &cov.generated_files {
                if !generated.contains(path) {
                    generated.push(path.clone());
                }
            }
        }
        generated.sort();
        self.generated_files = generated;
        self
    }
}

const MAX_PR_GOAL_CHARS: usize = 1_500;
const GOAL_TRUNCATION_MARKER: &str = "\n\n… [truncated]";

fn truncate_goal(trimmed: &str) -> Cow<'_, str> {
    match trimmed.char_indices().nth(MAX_PR_GOAL_CHARS) {
        Some((byte_idx, _)) => {
            Cow::Owned(format!("{}{GOAL_TRUNCATION_MARKER}", &trimmed[..byte_idx]))
        }
        None => Cow::Borrowed(trimmed),
    }
}

/// The PR description: a short Markdown report of the run.
pub fn render_pr_body(summary: &RunPrSummary) -> String {
    let mut out = String::from("## swarm-runner run\n\n");
    if summary.degraded_single_family {
        out.push_str(
            "> [!WARNING]\n> **Single-Family Blind Review**: the blind council used one model \
             family only, so its verdicts are not independent.\n\n",
        );
    }
    if !summary.council_notes.is_empty() {
        out.push_str("> [!WARNING]\n> **Council adjustments:**\n");
        for note in &summary.council_notes {
            let _ = writeln!(out, "> - {note}");
        }
        out.push('\n');
    }
    let incomplete_council = summary
        .council_coverage
        .iter()
        .any(|c| !c.unreviewed_files.is_empty());
    if incomplete_council {
        out.push_str(
            "> [!WARNING]\n> **Incomplete Blind Council Review**: one or more hand-written files \
             were not reviewed by every judge.\n\n",
        );
    }
    let goal = truncate_goal(summary.goal.trim());
    let _ = writeln!(out, "**Goal:** {goal}\n");
    let cost = summary
        .cost_usd
        .map_or_else(|| "unknown".to_owned(), |c| format!("${c:.2}"));
    let _ = writeln!(out, "| Rigour | Tickets | Tokens (in / out) | Cost |");
    let _ = writeln!(out, "| --- | --- | --- | --- |");
    let _ = writeln!(
        out,
        "| {} | {} | {} / {} | {cost} |",
        summary.rigour.as_str(),
        summary.ticket_count,
        summary.input_tokens,
        summary.output_tokens,
    );
    if !summary.council_notes.is_empty()
        || !summary.council_coverage.is_empty()
        || !summary.generated_files.is_empty()
    {
        out.push_str("\n### Blind council\n\n");
        for note in &summary.council_notes {
            let _ = writeln!(out, "- {note}");
        }
        for cov in &summary.council_coverage {
            if cov.unreviewed_files.is_empty() {
                let _ = writeln!(
                    out,
                    "- `{}`: {}/{} hand-written file(s) reviewed (complete)",
                    cov.judge, cov.reviewed_count, cov.total_count
                );
            } else {
                let unreviewed = cov
                    .unreviewed_files
                    .iter()
                    .map(|p| format!("`{p}`"))
                    .collect::<Vec<_>>()
                    .join(", ");
                let _ = writeln!(
                    out,
                    "- `{}`: {}/{} hand-written file(s) reviewed — **unreviewed**: {unreviewed}",
                    cov.judge, cov.reviewed_count, cov.total_count
                );
            }
        }
        if !summary.generated_files.is_empty() {
            let list = summary
                .generated_files
                .iter()
                .map(|p| format!("`{p}`"))
                .collect::<Vec<_>>()
                .join(", ");
            let _ = writeln!(
                out,
                "- Generated / vendored files excluded from line-by-line review ({}): {list}",
                summary.generated_files.len()
            );
        }
    }
    if !summary.inherited_baseline_failures.is_empty() {
        out.push_str("\n### Inherited baseline failures\n\n");
        for failure in &summary.inherited_baseline_failures {
            let _ = writeln!(out, "- {failure}");
        }
    }
    if !summary.waived_gates.is_empty() {
        out.push_str("\n### Waived gates\n\n");
        for gate in &summary.waived_gates {
            let _ = writeln!(out, "- `{gate}`");
        }
    }
    out.push_str("\n_Opened by swarm-runner. It never merges: review and merge it yourself._\n");
    out
}

/// Pushes finished runs to `origin` and keeps exactly one open PR per run branch.
#[derive(Clone)]
pub struct PrLandingService {
    hub: HubStore,
    client: Arc<dyn GithubClient>,
    lock: Arc<tokio::sync::Mutex<()>>,
}

impl std::fmt::Debug for PrLandingService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PrLandingService").finish_non_exhaustive()
    }
}

impl PrLandingService {
    pub fn new(hub: HubStore, client: Arc<dyn GithubClient>) -> Self {
        Self {
            hub,
            client,
            lock: Arc::new(tokio::sync::Mutex::new(())),
        }
    }

    /// Publish an agent-selected feature branch for review, including an unfinished
    /// draft. This records no delivery receipt, gate waiver, application or merge.
    pub async fn open_feature_pr(
        &self,
        repo: &swarm_store::HubRepoEntry,
        request: &CreatePrRequest,
        expected: &swarm_core::ids::CommitSha,
    ) -> Result<PullRequestInfo, GithubError> {
        let _guard = self.lock.lock().await;
        let root = Path::new(&repo.path);
        let branch = &request.head_branch;
        if !repo.github_enabled
            || request.base_branch != repo.default_base_branch
            || branch == &request.base_branch
            || matches!(branch.as_str(), "main" | "master" | "HEAD")
            || request.title.trim().is_empty()
        {
            return Err(GithubError::InvalidState(
                "expected a feature branch and a PR title".into(),
            ));
        }
        check_branch(root, branch).await?;
        check_branch(root, &request.base_branch).await?;
        let full = format!("refs/heads/{branch}");
        let tip = swarm_git::tree::rev_parse(root, &full).await?;
        if &tip != expected {
            return Err(GithubError::InvalidState(
                "feature branch moved, inspect its new head".into(),
            ));
        }
        self.client.check_auth(root).await?;
        let existing = self.client.find_open_pr(root, branch).await?;
        if existing
            .as_ref()
            .is_some_and(|pr| pr.base_ref != request.base_branch || pr.head_ref != *branch)
        {
            return Err(GithubError::InvalidState(
                "existing PR targets another base or head".into(),
            ));
        }
        push(&Git::at(root), &format!("{tip}:{full}"), false).await?;
        if let Some(mut pr) = existing {
            self.client
                .update_pr_body(root, pr.number, &request.title, &request.body)
                .await?;
            pr.title.clone_from(&request.title);
            pr.head_sha = tip.to_string();
            return Ok(pr);
        }
        self.client.create_pr(root, request).await
    }

    /// Pushes `run.run_branch` to `origin` and opens its PR (or refreshes the open one's title
    /// and body). Safe to repeat or call concurrently with auto-land: it never opens a second PR.
    /// Every PR goes through here, so here is where a run with open blockers is refused.
    pub async fn land_run_as_pr(
        &self,
        repo_path: &Path,
        run: &HubRunEntry,
        summary: &RunPrSummary,
        draft: bool,
    ) -> Result<PullRequestInfo, GithubError> {
        self.land_pinned(repo_path, run, summary, draft, None).await
    }

    async fn land_pinned(
        &self,
        repo_path: &Path,
        run: &HubRunEntry,
        summary: &RunPrSummary,
        draft: bool,
        reviewed: Option<&swarm_core::ids::CommitSha>,
    ) -> Result<PullRequestInfo, GithubError> {
        let _guard = self.lock.lock().await;
        if run.state != RunState::Completed {
            return Err(GithubError::InvalidState(format!(
                "run {} is {}, not completed",
                run.id,
                run.state.as_str()
            )));
        }
        if let Some(refusal) = &summary.delivery_refusal {
            return Err(GithubError::InvalidState(refusal.clone()));
        }
        check_branch(repo_path, &run.run_branch).await?;
        check_branch(repo_path, &run.base_branch).await?;
        self.client.check_auth(repo_path).await?;
        let branch = format!("refs/heads/{}", run.run_branch);
        let tip = swarm_git::tree::rev_parse(repo_path, &branch).await?;
        if reviewed.is_some_and(|head| *head != tip) {
            return Err(GithubError::InvalidState(
                "run branch moved after review".into(),
            ));
        }
        // Resolve before push, then name exactly that object in the refspec.
        // A concurrent branch update must not be uploaded under an old review.
        let refspec = format!("{tip}:{branch}");
        push(&Git::at(repo_path), &refspec, false).await?;

        let title = run.title.clone();
        let body = render_pr_body(summary);
        let pr = if let Some(mut pr) = self.client.find_open_pr(repo_path, &run.run_branch).await? {
            self.client
                .update_pr_body(repo_path, pr.number, &title, &body)
                .await?;
            pr.title = title;
            pr
        } else {
            let req = CreatePrRequest {
                head_branch: run.run_branch.clone(),
                base_branch: run.base_branch.clone(),
                title,
                body,
                draft,
            };
            self.client.create_pr(repo_path, &req).await?
        };
        Ok(pr)
    }

    /// Lands the run of a `RunCompleted` event when its repo has GitHub enabled; `Ok(None)` for
    /// every other event or repo. The event's waived gates and head are authoritative: the run
    /// branch must still point at `head_sha`.
    pub async fn handle_domain_event(
        &self,
        event: &DomainEvent,
        summary: &RunPrSummary,
        draft: bool,
    ) -> Result<Option<PullRequestInfo>, GithubError> {
        let DomainEvent::RunCompleted {
            run_id,
            repo_id,
            head_sha,
            waived_gates,
        } = event
        else {
            return Ok(None);
        };
        let repo = self
            .hub
            .get_repo(repo_id)
            .await?
            .ok_or_else(|| GithubError::InvalidState(format!("unknown repo {repo_id}")))?;
        if !repo.github_enabled {
            return Ok(None);
        }
        let run = self
            .hub
            .get_run(run_id)
            .await?
            .ok_or_else(|| GithubError::InvalidState(format!("unknown run {run_id}")))?;
        let repo_path = PathBuf::from(&repo.path);
        let tip = swarm_git::tree::rev_parse(&repo_path, &format!("refs/heads/{}", run.run_branch))
            .await?;
        if &tip != head_sha {
            return Err(GithubError::InvalidState(format!(
                "{} is at {tip}, but run {run_id} completed at {head_sha}",
                run.run_branch
            )));
        }
        let mut summary = summary.clone();
        summary.waived_gates.clone_from(waived_gates);
        self.land_pinned(&repo_path, &run, &summary, draft, Some(head_sha))
            .await
            .map(Some)
    }
}

pub(crate) fn now_utc() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}
