//! [`GithubClient`] over the `gh` CLI, plus the pure JSON parsers it uses.

use std::fmt::Write as _;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use serde_json::Value;
use swarm_drivers::BoxFuture;
use tokio::io::AsyncWriteExt as _;

use crate::client::{
    CiCheckSummary, CreatePrRequest, GithubClient, PrDetails, PullRequestInfo, ReviewThreadSummary,
};
use crate::error::GithubError;

/// `gh pr view --json` fields of [`PullRequestInfo`].
const PR_FIELDS: &str =
    "number,url,title,state,headRefName,baseRefName,headRefOid,mergeable,isDraft";
/// Longest log tail handed to a repair agent.
const MAX_LOG_CHARS: usize = 16_000;

const THREADS_QUERY: &str = "query($owner: String!, $name: String!, $number: Int!) {
  repository(owner: $owner, name: $name) { pullRequest(number: $number) {
    reviewThreads(first: 100) { nodes {
      id isResolved isOutdated path line
      comments(first: 20) { nodes { author { login } authorAssociation body } }
    } }
  } }
}";

/// Talks to GitHub through the user's signed-in `gh` CLI, run in the owner's checkout.
#[derive(Debug, Clone)]
pub struct GhCliClient {
    timeout: Duration,
}

impl Default for GhCliClient {
    fn default() -> Self {
        Self::new(Duration::from_secs(120))
    }
}

impl GhCliClient {
    /// `timeout` bounds every single `gh` invocation; the process is killed when it expires.
    pub const fn new(timeout: Duration) -> Self {
        Self { timeout }
    }

    async fn gh(&self, repo: &Path, args: &[&str]) -> Result<String, GithubError> {
        self.gh_with_input(repo, args, None).await
    }

    /// Runs `gh`; `input` (a PR or comment body for `--body-file=-`) is written to its stdin,
    /// which is then closed. Bodies never go on argv (size limits, `ps` visibility).
    async fn gh_with_input(
        &self,
        repo: &Path,
        args: &[&str],
        input: Option<&str>,
    ) -> Result<String, GithubError> {
        let owned = || args.iter().map(|a| (*a).to_owned()).collect::<Vec<_>>();
        let mut cmd = swarm_sandbox::platform::command_with_path("gh");
        let stdin = if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        };
        cmd.current_dir(repo)
            .args(args)
            .stdin(stdin)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .env("GH_PROMPT_DISABLED", "1")
            .env("GH_NO_UPDATE_NOTIFIER", "1")
            .env("GH_PAGER", "")
            .env("NO_COLOR", "1")
            .env("GIT_TERMINAL_PROMPT", "0");
        let mut child = cmd.spawn().map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => GithubError::GhNotFound,
            _ => GithubError::Io(e),
        })?;
        let pipe = child.stdin.take();
        let run = async move {
            if let (Some(mut pipe), Some(body)) = (pipe, input) {
                pipe.write_all(body.as_bytes()).await?;
                pipe.shutdown().await?;
            }
            child.wait_with_output().await
        };
        let Ok(out) = tokio::time::timeout(self.timeout, run).await else {
            return Err(GithubError::CommandFailed {
                args: owned(),
                status: None,
                stderr: format!("timed out after {}s", self.timeout.as_secs()),
            });
        };
        let out = out?;
        if out.status.success() {
            return Ok(String::from_utf8_lossy(&out.stdout).into_owned());
        }
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_owned();
        if is_auth_failure(&stderr) {
            return Err(GithubError::NotAuthenticated(stderr));
        }
        Err(GithubError::CommandFailed {
            args: owned(),
            status: out.status.code(),
            stderr,
        })
    }

    async fn view(&self, repo: &Path, pr: &str, fields: &str) -> Result<Value, GithubError> {
        let raw = self.gh(repo, &["pr", "view", pr, "--json", fields]).await?;
        Ok(serde_json::from_str(&raw)?)
    }

    async fn get_details(&self, repo: &Path, number: u64) -> Result<PrDetails, GithubError> {
        let fields = format!("{PR_FIELDS},statusCheckRollup,latestReviews");
        let view = self.view(repo, &number.to_string(), &fields).await?;
        let query = format!("query={THREADS_QUERY}");
        let num = format!("number={number}");
        let threads = self
            .gh(
                repo,
                &[
                    "api",
                    "graphql",
                    "-f",
                    &query,
                    "-F",
                    "owner={owner}",
                    "-F",
                    "name={repo}",
                    "-F",
                    &num,
                ],
            )
            .await?;
        let mut details = parse_pr_view(&view)?;
        details.review_threads = parse_review_threads(&serde_json::from_str(&threads)?)?;
        Ok(details)
    }

    async fn failing_logs(
        &self,
        repo: &Path,
        number: u64,
        check: &str,
    ) -> Result<String, GithubError> {
        let fields = format!("{PR_FIELDS},statusCheckRollup");
        let details = parse_pr_view(&self.view(repo, &number.to_string(), &fields).await?)?;
        let Some(url) = details
            .checks
            .iter()
            .find(|c| c.name == check)
            .and_then(|c| c.details_url.clone())
        else {
            return Ok(format!("No log link is available for check `{check}`."));
        };
        let raw = if let Some(job) = id_after(&url, "/job/") {
            self.gh(repo, &["run", "view", "--job", &job, "--log-failed"])
                .await?
        } else if let Some(run) = id_after(&url, "/runs/") {
            self.gh(repo, &["run", "view", &run, "--log-failed"])
                .await?
        } else {
            return Ok(format!(
                "`{check}` is not a GitHub Actions check; see {url}"
            ));
        };
        Ok(tail(&raw, MAX_LOG_CHARS))
    }
}

fn is_auth_failure(stderr: &str) -> bool {
    let s = stderr.to_ascii_lowercase();
    [
        "gh auth login",
        "not logged in",
        "authentication",
        "bad credentials",
        "http 401",
    ]
    .iter()
    .any(|needle| s.contains(needle))
}

/// The run of ASCII digits right after `marker` in `url`.
fn id_after(url: &str, marker: &str) -> Option<String> {
    let rest = &url[url.find(marker)? + marker.len()..];
    let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
    (!digits.is_empty()).then_some(digits)
}

/// The last `max` characters of `text`.
fn tail(text: &str, max: usize) -> String {
    let count = text.chars().count();
    text.chars().skip(count.saturating_sub(max)).collect()
}

fn str_at<'v>(v: &'v Value, key: &str) -> Option<&'v str> {
    v.get(key).and_then(Value::as_str)
}

fn lower(v: &Value, key: &str) -> Option<String> {
    str_at(v, key)
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_lowercase)
}

/// Parses `gh pr view --json number,...,statusCheckRollup,latestReviews` output. Review threads
/// come from a separate GraphQL call ([`parse_review_threads`]) and are left empty here.
pub fn parse_pr_view(view: &Value) -> Result<PrDetails, GithubError> {
    let info: PullRequestInfo = serde_json::from_value(view.clone())?;
    let empty = Vec::new();
    let rollup = view
        .get("statusCheckRollup")
        .and_then(Value::as_array)
        .unwrap_or(&empty);
    let checks = rollup.iter().map(parse_check).collect();
    let reviews = view
        .get("latestReviews")
        .and_then(Value::as_array)
        .unwrap_or(&empty);
    let count = |state: &str| {
        let n = reviews
            .iter()
            .filter(|r| str_at(r, "state") == Some(state))
            .count();
        u32::try_from(n).unwrap_or(u32::MAX)
    };
    Ok(PrDetails {
        info,
        checks,
        review_threads: Vec::new(),
        reviews_approved_count: count("APPROVED"),
        reviews_changes_requested_count: count("CHANGES_REQUESTED"),
    })
}

/// A `CheckRun` or a legacy commit-status `StatusContext` from `statusCheckRollup`.
fn parse_check(item: &Value) -> CiCheckSummary {
    if str_at(item, "__typename") == Some("StatusContext") || item.get("context").is_some() {
        let state = lower(item, "state").unwrap_or_default();
        let (status, conclusion) = match state.as_str() {
            "success" => ("completed", Some("success")),
            "failure" | "error" => ("completed", Some("failure")),
            _ => ("pending", None),
        };
        return CiCheckSummary {
            name: str_at(item, "context").unwrap_or_default().to_owned(),
            status: status.to_owned(),
            conclusion: conclusion.map(str::to_owned),
            details_url: str_at(item, "targetUrl").map(str::to_owned),
        };
    }
    CiCheckSummary {
        name: str_at(item, "name").unwrap_or_default().to_owned(),
        status: lower(item, "status").unwrap_or_else(|| "pending".to_owned()),
        conclusion: lower(item, "conclusion"),
        details_url: str_at(item, "detailsUrl")
            .filter(|s| !s.is_empty())
            .map(str::to_owned),
    }
}

/// Parses the `reviewThreads` GraphQL response; replies are appended to the first comment.
pub fn parse_review_threads(resp: &Value) -> Result<Vec<ReviewThreadSummary>, GithubError> {
    let nodes = resp
        .pointer("/data/repository/pullRequest/reviewThreads/nodes")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            GithubError::InvalidState(format!("unexpected reviewThreads response: {resp}"))
        })?;
    Ok(nodes.iter().map(parse_thread).collect())
}

fn parse_thread(node: &Value) -> ReviewThreadSummary {
    let empty = Vec::new();
    let comments = node
        .pointer("/comments/nodes")
        .and_then(Value::as_array)
        .unwrap_or(&empty);
    let login = |c: &Value| {
        c.pointer("/author/login")
            .and_then(Value::as_str)
            .unwrap_or("ghost")
            .to_owned()
    };
    let mut body = comments
        .first()
        .and_then(|c| str_at(c, "body"))
        .unwrap_or_default()
        .to_owned();
    for reply in comments.iter().skip(1) {
        let text = str_at(reply, "body").unwrap_or_default();
        let _ = write!(body, "\n\n-- {}: {text}", login(reply));
    }
    let trusted = !comments.is_empty()
        && comments.iter().all(|c| {
            matches!(
                str_at(c, "authorAssociation"),
                Some("OWNER" | "MEMBER" | "COLLABORATOR")
            )
        });
    ReviewThreadSummary {
        id: str_at(node, "id").unwrap_or_default().to_owned(),
        path: str_at(node, "path").unwrap_or_default().to_owned(),
        line: node
            .get("line")
            .and_then(Value::as_u64)
            .and_then(|l| u32::try_from(l).ok()),
        author: comments.first().map_or_else(|| "ghost".to_owned(), login),
        body,
        is_resolved: node
            .get("isResolved")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        is_outdated: node
            .get("isOutdated")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        trusted,
    }
}

fn pr_arg(number: u64) -> String {
    number.to_string()
}

impl GithubClient for GhCliClient {
    fn check_auth<'a>(&'a self, repo_path: &'a Path) -> BoxFuture<'a, Result<(), GithubError>> {
        Box::pin(async move {
            match self.gh(repo_path, &["auth", "status"]).await {
                Err(GithubError::CommandFailed { stderr, .. }) => {
                    Err(GithubError::NotAuthenticated(stderr))
                }
                other => other.map(drop),
            }
        })
    }

    fn find_open_pr<'a>(
        &'a self,
        repo_path: &'a Path,
        head_branch: &'a str,
    ) -> BoxFuture<'a, Result<Option<PullRequestInfo>, GithubError>> {
        Box::pin(async move {
            let head = format!("--head={head_branch}");
            let args = [
                "pr", "list", "--state", "open", &head, "--limit", "1", "--json", PR_FIELDS,
            ];
            let raw = self.gh(repo_path, &args).await?;
            let mut prs: Vec<PullRequestInfo> = serde_json::from_str(&raw)?;
            Ok(prs.pop())
        })
    }

    fn create_pr<'a>(
        &'a self,
        repo_path: &'a Path,
        req: &'a CreatePrRequest,
    ) -> BoxFuture<'a, Result<PullRequestInfo, GithubError>> {
        Box::pin(async move {
            // `--flag=value` so a value starting with `-` is never read as a flag.
            let flags = [
                format!("--head={}", req.head_branch),
                format!("--base={}", req.base_branch),
                format!("--title={}", req.title),
            ];
            let mut args = vec!["pr", "create", "--body-file=-"];
            args.extend(flags.iter().map(String::as_str));
            if req.draft {
                args.push("--draft");
            }
            let url = self
                .gh_with_input(repo_path, &args, Some(&req.body))
                .await?;
            let url = url.lines().last().unwrap_or_default().trim().to_owned();
            let view = self.view(repo_path, &url, PR_FIELDS).await?;
            Ok(serde_json::from_value(view)?)
        })
    }

    fn update_pr_body<'a>(
        &'a self,
        repo_path: &'a Path,
        pr_number: u64,
        title: &'a str,
        body: &'a str,
    ) -> BoxFuture<'a, Result<(), GithubError>> {
        Box::pin(async move {
            let num = pr_arg(pr_number);
            let title = format!("--title={title}");
            let args = ["pr", "edit", &num, &title, "--body-file=-"];
            self.gh_with_input(repo_path, &args, Some(body))
                .await
                .map(drop)
        })
    }

    fn get_pr<'a>(
        &'a self,
        repo_path: &'a Path,
        pr_number: u64,
    ) -> BoxFuture<'a, Result<PrDetails, GithubError>> {
        Box::pin(self.get_details(repo_path, pr_number))
    }

    fn fetch_failing_check_logs<'a>(
        &'a self,
        repo_path: &'a Path,
        pr_number: u64,
        check_name: &'a str,
    ) -> BoxFuture<'a, Result<String, GithubError>> {
        Box::pin(self.failing_logs(repo_path, pr_number, check_name))
    }

    fn post_pr_comment<'a>(
        &'a self,
        repo_path: &'a Path,
        pr_number: u64,
        body: &'a str,
    ) -> BoxFuture<'a, Result<(), GithubError>> {
        Box::pin(async move {
            let num = pr_arg(pr_number);
            let args = ["pr", "comment", &num, "--body-file=-"];
            self.gh_with_input(repo_path, &args, Some(body))
                .await
                .map(drop)
        })
    }
}
