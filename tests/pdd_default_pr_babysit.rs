//! PDD Property & Invariant Specification for Ticket T3 (`feat-c4-default-pr-babysit`).
//! Spec ID: `t3-default-pr-babysit`
//!
//! Encodes all T3 (C4: Default PR Babysit Protocol) acceptance criteria:
//! - INV-T3-1: Default PR babysit ON whenever a swarm opens a PR (`PrBabysitMode::UntilReady`,
//!   `babysit_auto_merge == false`, `effective_babysit_auto_merge == false`), preserving explicit
//!   `PrBabysitMode::Off` / `"off"` / `--no-babysit-pr` opt-outs and never enabling silent
//!   auto-merge (unit + Hub hook + seeded proptest on `resolve_cli_pr_babysit_plan`).
//! - INV-T3-2: CLI `swarm-runner run` flag parsing (`--open-pr`, `--pr-base`, `--babysit-pr`,
//!   `--no-babysit-pr`, `--babysit-max-fix-rounds`), conflict rejection, post-run PR lifecycle
//!   hook (`handle_post_run_pr_lifecycle`) verified against mocked GitHub (`--open-pr --pr-base`,
//!   `--open-pr --no-babysit-pr`, no `--open-pr`), standalone `swarm-runner pr-babysit`
//!   subcommand parsing, exit-code `2` on invalid config, and live compiled-binary E2E execution
//!   (exit `0` + JSON stdout on green clean PR; exit `1` + escalated JSON on dirty PR).
//! - INV-T3-3: End-to-end mocked GitHub PR babysit loop (`run_pr_babysit_loop`): watches failing
//!   CI -> dispatches bounded isolated-worktree fix round -> pushes commit -> debounces green CI,
//!   clean base (`behindBy == 0` proven by `git merge-base --is-ancestor`), and zero unresolved
//!   threads -> transitions cleanly to `Ready` (without auto-merging); pins `max_polls` timeout
//!   behavior (`Watching`, `escalated == false`, zero Decision Cards); escalates early
//!   (`polls_executed < max_polls`) with descriptive `escalation_reason` on `max_fix_rounds`
//!   exhaustion and on real base merge conflict.
//! - INV-T3-4: Pure confidence-gated PR-comment triage (`apply_comment_triage_to_observation`
//!   using T1's `core::jev::PrCommentDisposition`, `DEFAULT_JEV_CONFIDENCE_THRESHOLD`, and
//!   `resolve_pr_comment_disposition`; seeded proptest across `confidence in 0.0..=1.0`).
//! - INV-T3-5: Hermetic mock Jev server (`POST /api/alpha/decisions` ONLY, T1 wire shape with
//!   `value` + `probabilities`) via T1's `JevDecisionClient`: asserts full request content
//!   (thread comment text + single `pr_comment_disposition` question); high-confidence
//!   `non_blocking_nit` skips needless fix round, reports dismissed threads in
//!   `PrBabysitLoopSummary.jev_dismissed_threads`, persists cache across cold reopen, and
//!   invalidates cache when the same thread receives a new comment; high-confidence
//!   `actionable_fix` triggers fix round; high-confidence `needs_human_answer` escalates early
//!   with descriptive reason and zero fix rounds; borderline `< 0.80`, HTTP 500, barrier-gated
//!   timeout (`timeout_ms: 150` bounded at `<= 1500ms`), and disabled/offline Jev fail open cleanly
//!   without leaking `OPENROUTER_API_KEY` or falsely marking `Ready`.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::too_many_lines,
    clippy::similar_names,
    reason = "PDD proof suite uses unwrap/expect for clear assertion counterexamples"
)]

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::extract::State;
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use axum::response::Json;
use axum::routing::{any as any_route, post};
use clap::Parser;
use proptest::prelude::*;
use proptest::test_runner::{Config as ProptestConfig, RngSeed};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::sync::Notify;
use tokio::time::timeout;

use swarm_runner::adapters::drivers::{BoxTurnFuture, TurnExecutor, TurnOutcome, TurnRequest};
use swarm_runner::adapters::hub::lifecycle::github_pr::run_post_completion_pr_hook;
use swarm_runner::adapters::hub::lifecycle::pr_babysit::{
    PrBabysitLoopOptions, poll_pr_babysitter_once_with_jev, run_pr_babysit_loop,
    start_pr_babysitter,
};
use swarm_runner::adapters::hub::{AdvisorStore, SwarmHub};
use swarm_runner::adapters::integrations::IntegrationEndpoints;
use swarm_runner::adapters::jev::JevDecisionClient;
use swarm_runner::adapters::secrets::set_secret;
use swarm_runner::cli::pr_babysit::{
    PrBabysitArgs, RunPrOptions, cmd_pr_babysit, handle_post_run_pr_lifecycle,
};
use swarm_runner::cli::{Cli, Commands};
use swarm_runner::core::escalation::EscalationStatus;
use swarm_runner::core::github::{GitHubCheckRun, GitHubMergeMethod, build_swarm_pr_branch};
use swarm_runner::core::integrations::{
    DEFAULT_BABYSIT_MAX_FIX_ROUNDS, GitHubRepoBinding, MAX_BABYSIT_FIX_ROUNDS, PrBabysitMode,
    RepoIntegrationsConfig, effective_babysit_auto_merge, validate_github_binding,
};
use swarm_runner::core::jev::{
    DEFAULT_JEV_CONFIDENCE_THRESHOLD, DEFAULT_JEV_MODEL, JevAnswer, JevDecisionReceipt,
    JevGatedDecision, JevPhase, JevPolicy, PrCommentDisposition, resolve_pr_comment_disposition,
};
use swarm_runner::core::pr_babysit::{
    MergeStateStatus, PrBabysitState, PrBabysitStatus, PrCommentTriageVerdict, PrPollObservation,
    PrReviewThread, PrWatcherKey, apply_comment_triage_to_observation,
    evaluate_review_gate_summary, resolve_cli_pr_babysit_plan,
};

// ============================================================================
// Shared Hermetic Test Infrastructure (Git + Mock GitHub + Mock Jev + Executor)
// ============================================================================

#[derive(Debug, Clone)]
struct RecordedTurn {
    cwd: PathBuf,
    branch: String,
    user_message: String,
}

#[derive(Debug)]
struct RecordingFixExec {
    turns: Mutex<Vec<RecordedTurn>>,
    apply_fix_on_turn: AtomicBool,
    fix_file_name: Mutex<String>,
}

impl Default for RecordingFixExec {
    fn default() -> Self {
        Self {
            turns: Mutex::new(Vec::new()),
            apply_fix_on_turn: AtomicBool::new(false),
            fix_file_name: Mutex::new("feat.txt".to_owned()),
        }
    }
}

impl RecordingFixExec {
    fn with_auto_fix(file_name: &str) -> Self {
        Self {
            turns: Mutex::new(Vec::new()),
            apply_fix_on_turn: AtomicBool::new(true),
            fix_file_name: Mutex::new(file_name.to_owned()),
        }
    }

    fn recorded(&self) -> Vec<RecordedTurn> {
        self.turns.lock().unwrap().clone()
    }
}

impl TurnExecutor for RecordingFixExec {
    fn execute_turn(&self, req: TurnRequest) -> BoxTurnFuture<'_> {
        let cwd = req.cwd.clone();
        let branch = Command::new("git")
            .args(["rev-parse", "--abbrev-ref", "HEAD"])
            .current_dir(&cwd)
            .output()
            .ok()
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
            .unwrap_or_default();
        let turn_idx = {
            let mut guard = self.turns.lock().unwrap();
            guard.push(RecordedTurn {
                cwd: cwd.clone(),
                branch,
                user_message: req.user_message,
            });
            guard.len()
        };
        if self.apply_fix_on_turn.load(Ordering::SeqCst) {
            let file_name = self.fix_file_name.lock().unwrap().clone();
            let target = cwd.join(file_name);
            let _ = fs::write(target, format!("fixed in round {turn_idx}\n"));
        }
        Box::pin(async move {
            Ok(TurnOutcome {
                session_id: None,
                final_text: "Applied bounded repair".to_owned(),
                quota_exhausted: false,
            })
        })
    }
}

fn run_git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .expect("git command");
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

/// Initializes a real temporary git repo (`main`) + bare `origin.git` + a `swarm/...` branch
/// pushed to origin while keeping the user's primary checkout strictly on `main`.
/// Persists `core.autocrlf = false` and `core.eol = lf` for cross-platform CI determinism.
fn init_repo_with_swarm_branch(
    tmp: &TempDir,
    branch_name: &str,
    file_name: &str,
    file_content: &str,
) -> (PathBuf, PathBuf, PathBuf, String, String) {
    let root = tmp.path();
    let hub_home = root.join("hub");
    let repo_dir = root.join("repo");
    let bare_dir = root.join("origin.git");
    fs::create_dir_all(&hub_home).unwrap();
    fs::create_dir_all(&repo_dir).unwrap();
    fs::create_dir_all(&bare_dir).unwrap();

    run_git(&bare_dir, &["init", "--bare", "-q", "-b", "main"]);
    run_git(&bare_dir, &["config", "core.autocrlf", "false"]);
    run_git(&bare_dir, &["config", "core.eol", "lf"]);

    run_git(&repo_dir, &["init", "-q", "-b", "main"]);
    run_git(&repo_dir, &["config", "core.autocrlf", "false"]);
    run_git(&repo_dir, &["config", "core.eol", "lf"]);
    run_git(&repo_dir, &["config", "user.email", "t3@test.local"]);
    run_git(&repo_dir, &["config", "user.name", "T3 Test"]);
    fs::write(repo_dir.join("base.txt"), "base line\n").unwrap();
    fs::write(repo_dir.join("shared.txt"), "original line\n").unwrap();
    run_git(&repo_dir, &["add", "."]);
    run_git(&repo_dir, &["commit", "-q", "-m", "initial base"]);
    let base_sha = run_git(&repo_dir, &["rev-parse", "HEAD"]);
    let bare_str = bare_dir.display().to_string();
    run_git(&repo_dir, &["remote", "add", "origin", &bare_str]);
    run_git(&repo_dir, &["push", "-q", "-u", "origin", "main"]);

    run_git(&repo_dir, &["checkout", "-q", "-b", branch_name]);
    let target_file = repo_dir.join(file_name);
    if let Some(parent) = target_file.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(&target_file, file_content).unwrap();
    run_git(&repo_dir, &["add", "."]);
    run_git(&repo_dir, &["commit", "-q", "-m", "swarm work"]);
    let branch_sha = run_git(&repo_dir, &["rev-parse", "HEAD"]);
    run_git(&repo_dir, &["push", "-q", "-u", "origin", branch_name]);
    run_git(&repo_dir, &["checkout", "-q", "main"]);

    (hub_home, repo_dir, bare_dir, base_sha, branch_sha)
}

#[derive(Debug, Clone)]
struct MockReviewThread {
    id: String,
    is_resolved: bool,
    author: String,
    path: Option<String>,
    line: Option<u32>,
    body: String,
}

struct MockGitHubState {
    pr_created_count: AtomicUsize,
    pr_create_bodies: Mutex<Vec<Value>>,
    head_ref: Mutex<String>,
    head_sha: Mutex<String>,
    base_ref: Mutex<String>,
    base_sha: Mutex<String>,
    mergeable_state: Mutex<String>,
    pr_files: Mutex<Vec<String>>,
    compare_files: Mutex<Vec<String>>,
    check_runs: Mutex<Value>,
    required_checks: Mutex<Vec<String>>,
    review_threads: Mutex<Vec<MockReviewThread>>,
    merge_requests: Mutex<Vec<Value>>,
    /// Optional bare repo path so the mock GitHub server automatically reflects real `git push`
    /// updates on `head_ref` and `main`.
    bare_repo_dir: Mutex<Option<PathBuf>>,
    /// If set, once the live `head_sha` advances past this SHA, checks automatically turn green
    /// and `mergeable_state` turns `"clean"`.
    flip_green_after_sha: Mutex<Option<String>>,
    /// If set, once the live `head_sha` advances past this SHA, `mergeable_state` flips to `"clean"`.
    flip_clean_after_sha: Mutex<Option<String>>,
}

impl Default for MockGitHubState {
    fn default() -> Self {
        Self {
            pr_created_count: AtomicUsize::new(0),
            pr_create_bodies: Mutex::new(Vec::new()),
            head_ref: Mutex::new("swarm/run-t3-001-default-pr-babysit".to_owned()),
            head_sha: Mutex::new("abcdef1234567890abcdef1234567890abcdef12".to_owned()),
            base_ref: Mutex::new("main".to_owned()),
            base_sha: Mutex::new("1111111111111111111111111111111111111111".to_owned()),
            mergeable_state: Mutex::new("clean".to_owned()),
            pr_files: Mutex::new(vec!["feat.txt".to_owned()]),
            compare_files: Mutex::new(Vec::new()),
            check_runs: Mutex::new(json!([
                {
                    "id": 1,
                    "name": "ci / rust-linux",
                    "status": "completed",
                    "conclusion": "success",
                    "html_url": "https://github.com/acme/demo/runs/1"
                }
            ])),
            required_checks: Mutex::new(vec!["ci / rust-linux".to_owned()]),
            review_threads: Mutex::new(Vec::new()),
            merge_requests: Mutex::new(Vec::new()),
            bare_repo_dir: Mutex::new(None),
            flip_green_after_sha: Mutex::new(None),
            flip_clean_after_sha: Mutex::new(None),
        }
    }
}

impl MockGitHubState {
    fn sync_from_bare(&self) {
        let bare = self.bare_repo_dir.lock().unwrap().clone();
        let Some(bare_dir) = bare else {
            return;
        };
        let head_ref = self.head_ref.lock().unwrap().clone();
        if let Ok(out) = Command::new("git")
            .args(["rev-parse", &format!("refs/heads/{head_ref}")])
            .current_dir(&bare_dir)
            .output()
            && out.status.success()
        {
            let live_sha = String::from_utf8_lossy(&out.stdout).trim().to_owned();
            if !live_sha.is_empty() {
                *self.head_sha.lock().unwrap() = live_sha.clone();
                if let Some(old_sha) = self.flip_green_after_sha.lock().unwrap().clone()
                    && live_sha != old_sha
                {
                    *self.check_runs.lock().unwrap() = json!([
                        {
                            "id": 2,
                            "name": "ci / rust-linux",
                            "status": "completed",
                            "conclusion": "success",
                            "html_url": "https://github.com/acme/demo/runs/2"
                        }
                    ]);
                    *self.mergeable_state.lock().unwrap() = "clean".to_owned();
                }
                if let Some(old_sha) = self.flip_clean_after_sha.lock().unwrap().clone()
                    && live_sha != old_sha
                {
                    *self.mergeable_state.lock().unwrap() = "clean".to_owned();
                }
            }
        }
        let base_ref = self.base_ref.lock().unwrap().clone();
        if let Ok(out) = Command::new("git")
            .args(["rev-parse", &format!("refs/heads/{base_ref}")])
            .current_dir(&bare_dir)
            .output()
            && out.status.success()
        {
            let live_base = String::from_utf8_lossy(&out.stdout).trim().to_owned();
            if !live_base.is_empty() {
                *self.base_sha.lock().unwrap() = live_base;
            }
        }
    }
}

fn mock_pr_json(st: &MockGitHubState) -> Value {
    st.sync_from_bare();
    let head_ref = st.head_ref.lock().unwrap().clone();
    let head_sha = st.head_sha.lock().unwrap().clone();
    let base_ref = st.base_ref.lock().unwrap().clone();
    let base_sha = st.base_sha.lock().unwrap().clone();
    let mergeable_state = st.mergeable_state.lock().unwrap().clone();
    json!({
        "number": 58,
        "title": "T3 Default PR Babysit",
        "body": "Automated PR",
        "state": "open",
        "draft": false,
        "merged": false,
        "mergeable_state": mergeable_state,
        "head": { "ref": head_ref, "sha": head_sha },
        "base": { "ref": base_ref, "sha": base_sha },
        "html_url": "https://github.com/acme/demo/pull/58",
        "user": { "login": "swarm-bot" },
        "additions": 10,
        "deletions": 2,
        "changed_files": 1,
        "created_at": "2026-12-12T00:00:00Z",
        "updated_at": "2026-12-12T00:00:00Z"
    })
}

async fn mock_github_handler(
    State(st): State<Arc<MockGitHubState>>,
    method: Method,
    uri: Uri,
    raw: String,
) -> (StatusCode, Json<Value>) {
    let path = uri.path();

    if method == Method::POST && path == "/graphql" {
        let threads = st.review_threads.lock().unwrap().clone();
        let nodes: Vec<Value> = threads
            .into_iter()
            .map(|t| {
                json!({
                    "id": t.id,
                    "isResolved": t.is_resolved,
                    "path": t.path,
                    "line": t.line,
                    "originalLine": t.line,
                    "comments": {
                        "nodes": [
                            {
                                "author": { "login": t.author },
                                "body": t.body
                            }
                        ]
                    }
                })
            })
            .collect();
        return (
            StatusCode::OK,
            Json(json!({
                "data": {
                    "repository": {
                        "pullRequest": {
                            "reviewThreads": {
                                "nodes": nodes
                            }
                        }
                    }
                }
            })),
        );
    }

    if method == Method::POST && path == "/repos/acme/demo/pulls" {
        let prev = st.pr_created_count.fetch_add(1, Ordering::SeqCst);
        let parsed: Value = serde_json::from_str(&raw).unwrap_or(Value::Null);
        st.pr_create_bodies.lock().unwrap().push(parsed.clone());
        if let Some(h) = parsed["head"].as_str() {
            *st.head_ref.lock().unwrap() = h.to_owned();
        }
        if let Some(b) = parsed["base"].as_str() {
            *st.base_ref.lock().unwrap() = b.to_owned();
        }
        if prev == 0 {
            return (StatusCode::CREATED, Json(mock_pr_json(&st)));
        }
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({ "message": "A pull request already exists" })),
        );
    }

    if method == Method::GET && path == "/repos/acme/demo/pulls" {
        return (StatusCode::OK, Json(json!([mock_pr_json(&st)])));
    }

    if method == Method::GET && path == "/repos/acme/demo/pulls/58" {
        return (StatusCode::OK, Json(mock_pr_json(&st)));
    }

    if method == Method::GET && path == "/repos/acme/demo/pulls/58/files" {
        let files: Vec<Value> = st
            .pr_files
            .lock()
            .unwrap()
            .iter()
            .map(|f| {
                json!({
                    "filename": f,
                    "status": "modified",
                    "additions": 5,
                    "deletions": 1
                })
            })
            .collect();
        return (StatusCode::OK, Json(Value::Array(files)));
    }

    if method == Method::GET && path == "/repos/acme/demo/pulls/58/reviews" {
        return (StatusCode::OK, Json(json!([])));
    }

    if method == Method::GET && path == "/repos/acme/demo/pulls/58/comments" {
        return (StatusCode::OK, Json(json!([])));
    }

    if method == Method::GET && path == "/repos/acme/demo/issues/58/comments" {
        return (StatusCode::OK, Json(json!([])));
    }

    if method == Method::POST && path == "/repos/acme/demo/issues/58/comments" {
        return (
            StatusCode::CREATED,
            Json(json!({
                "id": 9001,
                "user": { "login": "swarm-bot" },
                "body": "ok",
                "html_url": "https://github.com/acme/demo/pull/58#issuecomment-9001",
                "created_at": "2026-12-12T00:05:00Z"
            })),
        );
    }

    if method == Method::GET
        && path.starts_with("/repos/acme/demo/commits/")
        && path.ends_with("/check-runs")
    {
        st.sync_from_bare();
        let runs = st.check_runs.lock().unwrap().clone();
        return (StatusCode::OK, Json(json!({ "check_runs": runs })));
    }

    if method == Method::GET && path.starts_with("/repos/acme/demo/actions/jobs/") {
        return (StatusCode::OK, Json(json!("failing test log output")));
    }

    if method == Method::GET && path.starts_with("/repos/acme/demo/compare/") {
        let files: Vec<Value> = st
            .compare_files
            .lock()
            .unwrap()
            .iter()
            .map(|f| json!({ "filename": f, "status": "modified" }))
            .collect();
        return (
            StatusCode::OK,
            Json(json!({ "status": "ahead", "ahead_by": 1, "files": files })),
        );
    }

    if method == Method::GET
        && path.starts_with("/repos/acme/demo/branches/")
        && path.ends_with("/protection/required_status_checks")
    {
        let reqs = st.required_checks.lock().unwrap().clone();
        return (StatusCode::OK, Json(json!({ "contexts": reqs })));
    }

    if method == Method::GET && path.starts_with("/repos/acme/demo/rules/branches/") {
        return (StatusCode::OK, Json(json!([])));
    }

    if method == Method::PUT && path == "/repos/acme/demo/pulls/58/merge" {
        let parsed: Value = serde_json::from_str(&raw).unwrap_or(Value::Null);
        st.merge_requests.lock().unwrap().push(parsed);
        return (
            StatusCode::OK,
            Json(json!({
                "merged": true,
                "sha": "merged_commit_sha_585858",
                "message": "Pull Request successfully merged"
            })),
        );
    }

    (
        StatusCode::NOT_FOUND,
        Json(json!({ "message": format!("unmocked route {method} {path}") })),
    )
}

async fn spawn_mock_github() -> (
    Arc<MockGitHubState>,
    SocketAddr,
    tokio::task::JoinHandle<()>,
) {
    let mock = Arc::new(MockGitHubState::default());
    let listener = tokio::net::TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0)))
        .await
        .expect("bind mock github");
    let addr = listener.local_addr().expect("local addr");
    let app = Router::new()
        .fallback(any_route(mock_github_handler))
        .with_state(Arc::clone(&mock));
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (mock, addr, handle)
}

#[derive(Clone)]
enum MockJevMode {
    Choice {
        disposition: String,
        confidence: f64,
    },
    HttpError(u16),
    BlockUntilNotified(Arc<Notify>),
}

struct MockJevState {
    mode: Mutex<MockJevMode>,
    hit_count: AtomicUsize,
    requests: Mutex<Vec<Value>>,
    auth_headers: Mutex<Vec<String>>,
}

impl MockJevState {
    fn new(mode: MockJevMode) -> Self {
        Self {
            mode: Mutex::new(mode),
            hit_count: AtomicUsize::new(0),
            requests: Mutex::new(Vec::new()),
            auth_headers: Mutex::new(Vec::new()),
        }
    }

    fn hits(&self) -> usize {
        self.hit_count.load(Ordering::SeqCst)
    }

    fn set_mode(&self, mode: MockJevMode) {
        *self.mode.lock().unwrap() = mode;
    }
}

/// Strictly serves ONLY `POST /api/alpha/decisions` using T1's exact `OpenRouter` Decisions
/// wire shape (`value` + `probabilities`, no top-level `confidence`).
async fn mock_jev_handler(
    State(st): State<Arc<MockJevState>>,
    headers: HeaderMap,
    raw: String,
) -> (StatusCode, Json<Value>) {
    st.hit_count.fetch_add(1, Ordering::SeqCst);
    if let Some(auth) = headers.get("authorization").and_then(|v| v.to_str().ok()) {
        st.auth_headers.lock().unwrap().push(auth.to_owned());
    }
    let parsed: Value = serde_json::from_str(&raw).unwrap_or(Value::Null);
    st.requests.lock().unwrap().push(parsed);

    let mode = st.mode.lock().unwrap().clone();
    match mode {
        MockJevMode::Choice {
            disposition,
            confidence,
        } => {
            let rem = ((1.0 - confidence).max(0.0)) / 3.0;
            let mut probs = serde_json::Map::new();
            for key in [
                "actionable_fix",
                "needs_human_answer",
                "non_blocking_nit",
                "resolved",
            ] {
                let p = if key == disposition { confidence } else { rem };
                probs.insert(key.to_owned(), json!(p));
            }
            (
                StatusCode::OK,
                Json(json!({
                    "id": "dec_t3_mock_001",
                    "model": DEFAULT_JEV_MODEL,
                    "answers": {
                        "pr_comment_disposition": {
                            "type": "choice",
                            "value": disposition,
                            "probabilities": Value::Object(probs)
                        }
                    },
                    "usage": {
                        "prompt_tokens": 90,
                        "completion_tokens": 0,
                        "cost": 0.00011
                    }
                })),
            )
        }
        MockJevMode::HttpError(code) => (
            StatusCode::from_u16(code).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
            Json(json!({ "error": { "message": "mock jev upstream failure" } })),
        ),
        MockJevMode::BlockUntilNotified(notify) => {
            let _ = timeout(Duration::from_secs(5), notify.notified()).await;
            (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({ "error": "cancelled after timeout test" })),
            )
        }
    }
}

/// Spawns a hermetic mock Jev server answering strictly on `POST /api/alpha/decisions`
/// (returning the full endpoint URL `http://127.0.0.1:<port>/api/alpha/decisions` matching T1).
async fn spawn_mock_jev(
    mode: MockJevMode,
) -> (Arc<MockJevState>, String, tokio::task::JoinHandle<()>) {
    let mock = Arc::new(MockJevState::new(mode));
    let listener = tokio::net::TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0)))
        .await
        .expect("bind mock jev");
    let addr = listener.local_addr().expect("local addr");
    let app = Router::new()
        .route("/api/alpha/decisions", post(mock_jev_handler))
        .with_state(Arc::clone(&mock));
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (mock, format!("http://{addr}/api/alpha/decisions"), handle)
}

fn seed_babysit_state(
    store: &AdvisorStore,
    key: &PrWatcherKey,
    branch: &str,
    head_sha: &str,
    base_oid: &str,
    max_fix_rounds: u32,
) {
    let state = PrBabysitState {
        key: key.clone(),
        run_id: "run-t3-seed".to_owned(),
        branch: branch.to_owned(),
        mode: PrBabysitMode::UntilReady,
        auto_merge_enabled: false,
        head_sha: head_sha.to_owned(),
        base_oid: base_oid.to_owned(),
        last_snapshot: None,
        reported_keys: BTreeSet::new(),
        bot_summaries: BTreeMap::new(),
        merge_state: MergeStateStatus::Unknown,
        fix_rounds_used: 0,
        max_fix_rounds,
        status: PrBabysitStatus::Watching,
        last_poll_epoch_secs: None,
        updated_at_utc: "2026-12-12T00:00:00Z".to_owned(),
    };
    store.upsert_pr_babysit_state(&state).unwrap();
}

fn mk_observation_with_threads(head_sha: &str, threads: Vec<PrReviewThread>) -> PrPollObservation {
    PrPollObservation {
        now_epoch_secs: 1_700_000_000,
        pr_state: "open".to_owned(),
        is_draft: false,
        merged: false,
        pr_author: "swarm-bot".to_owned(),
        viewer: None,
        head_sha: head_sha.to_owned(),
        base_oid: "1111111111111111111111111111111111111111".to_owned(),
        merge_state: MergeStateStatus::Clean,
        checks: vec![GitHubCheckRun {
            id: 1,
            name: "ci / rust-linux".to_owned(),
            status: "completed".to_owned(),
            conclusion: Some("success".to_owned()),
            html_url: Some("https://github.com/acme/demo/runs/1".to_owned()),
        }],
        required_checks: vec!["ci / rust-linux".to_owned()],
        comments: Vec::new(),
        reviews: Vec::new(),
        review_threads: threads,
        pr_files: vec!["feat.txt".to_owned()],
        base_diff_files: Vec::new(),
    }
}

// ============================================================================
// INV-T3-1: Default PR Babysit ON (`UntilReady`, Never Silent Auto-Merge) + Explicit Opt-Out
// ============================================================================

#[test]
fn test_github_repo_binding_defaults_to_until_ready_never_auto_merge_and_preserves_explicit_off() {
    let default_binding = GitHubRepoBinding::default();
    assert_eq!(
        default_binding.babysit_pr,
        PrBabysitMode::UntilReady,
        "default GitHubRepoBinding must enable safe watch+fix babysitting (UntilReady)"
    );
    assert!(!default_binding.babysit_auto_merge);
    assert!(!effective_babysit_auto_merge(&default_binding));
    assert_eq!(
        default_binding.babysit_max_fix_rounds,
        DEFAULT_BABYSIT_MAX_FIX_ROUNDS
    );
    assert_eq!(
        default_binding.babysit_merge_method,
        GitHubMergeMethod::Squash
    );

    // JSON omitting `babysit_pr` must default to safe `UntilReady` with `auto_merge == false`.
    let omitted_json = r#"{
        "owner": "acme",
        "repo": "demo",
        "pr_per_swarm": true,
        "draft_pr_default": false,
        "base_branch": "main",
        "auto_detected": false
    }"#;
    let omitted: GitHubRepoBinding = serde_json::from_str(omitted_json).expect("omitted json");
    assert_eq!(omitted.babysit_pr, PrBabysitMode::UntilReady);
    assert!(!omitted.babysit_auto_merge);
    assert!(!effective_babysit_auto_merge(&omitted));
    assert!(validate_github_binding(&omitted).is_ok());

    // Explicit `"babysit_pr": "off"` must NEVER be overridden.
    let explicit_off_json = r#"{
        "owner": "acme",
        "repo": "demo",
        "pr_per_swarm": true,
        "babysit_pr": "off"
    }"#;
    let explicit_off: GitHubRepoBinding =
        serde_json::from_str(explicit_off_json).expect("explicit off json");
    assert_eq!(explicit_off.babysit_pr, PrBabysitMode::Off);
    assert!(!explicit_off.babysit_pr.is_enabled());
    assert!(!effective_babysit_auto_merge(&explicit_off));
}

#[tokio::test]
async fn test_hub_pr_hook_default_binding_auto_starts_until_ready_without_auto_merge() {
    let (mock, addr, server) = spawn_mock_github().await;
    let tmp = TempDir::new().unwrap();
    let run_id = "run-t3-default-on";
    let title = "Default PR Babysit";
    let branch = build_swarm_pr_branch(run_id, title);
    let (home, repo_dir, _bare, _base_sha, branch_sha) =
        init_repo_with_swarm_branch(&tmp, &branch, "feat.txt", "change\n");
    *mock.head_sha.lock().unwrap() = branch_sha;

    set_secret(&home, "GITHUB_TOKEN", "ghp_T3DefaultOnToken1234567890").unwrap();
    let hub = Arc::new(SwarmHub::open(home, Arc::new(RecordingFixExec::default())).unwrap());
    hub.set_integration_endpoints(IntegrationEndpoints::new(
        format!("http://{addr}"),
        format!("http://{addr}/graphql"),
    ));
    let reg = hub.register_repo(&repo_dir).unwrap();
    let store = AdvisorStore::open(&repo_dir).unwrap();

    // Use `..Default::default()` WITHOUT specifying `babysit_pr`: must default to UntilReady!
    store
        .save_repo_integrations(&RepoIntegrationsConfig {
            github: Some(GitHubRepoBinding {
                owner: "acme".into(),
                repo: "demo".into(),
                pr_per_swarm: true,
                base_branch: Some("main".into()),
                ..Default::default()
            }),
            linear: None,
        })
        .unwrap();

    let out = run_post_completion_pr_hook(&hub, &reg.id, run_id, title, "Done").await;
    assert_eq!(out.pr_number, Some(58), "notice: {:?}", out.notice);

    let key = PrWatcherKey::new("acme", "demo", 58).unwrap();
    let state = store
        .get_pr_babysit_state(&key)
        .unwrap()
        .expect("default PR hook must register a babysitter state row");
    assert_eq!(state.mode, PrBabysitMode::UntilReady);
    assert!(
        !state.auto_merge_enabled,
        "default PR babysit must NEVER silently enable auto-merge"
    );
    assert_eq!(state.status, PrBabysitStatus::Watching);
    assert_eq!(hub.pr_babysit_active_count(), 1);
    assert!(mock.merge_requests.lock().unwrap().is_empty());

    server.abort();
}

#[tokio::test]
async fn test_hub_pr_hook_explicit_off_opt_out_starts_zero_watchers() {
    let (mock, addr, server) = spawn_mock_github().await;
    let tmp = TempDir::new().unwrap();
    let run_id = "run-t3-explicit-off";
    let title = "Explicit Off";
    let branch = build_swarm_pr_branch(run_id, title);
    let (home, repo_dir, _bare, _base_sha, branch_sha) =
        init_repo_with_swarm_branch(&tmp, &branch, "feat.txt", "change\n");
    *mock.head_sha.lock().unwrap() = branch_sha;

    set_secret(&home, "GITHUB_TOKEN", "ghp_T3ExplicitOffToken1234567890").unwrap();
    let hub = Arc::new(SwarmHub::open(home, Arc::new(RecordingFixExec::default())).unwrap());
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
                base_branch: Some("main".into()),
                babysit_pr: PrBabysitMode::Off,
                ..Default::default()
            }),
            linear: None,
        })
        .unwrap();

    let out = run_post_completion_pr_hook(&hub, &reg.id, run_id, title, "Done").await;
    assert_eq!(out.pr_number, Some(58), "notice: {:?}", out.notice);
    assert_eq!(store.list_pr_babysit_states().unwrap(), Vec::new());
    assert_eq!(hub.pr_babysit_active_count(), 0);

    server.abort();
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 256,
        failure_persistence: None,
        rng_seed: RngSeed::Fixed(0x5EED_00C4_0001),
        ..ProptestConfig::default()
    })]

    #[test]
    fn prop_cli_pr_babysit_plan_defaults_on_respects_opt_out_and_never_auto_merges(
        open_pr in any::<bool>(),
        babysit_pr in any::<bool>(),
        no_babysit_pr in any::<bool>(),
        max_rounds in proptest::option::of(0u32..=30u32),
    ) {
        let res = resolve_cli_pr_babysit_plan(open_pr, babysit_pr, no_babysit_pr, max_rounds);
        if babysit_pr && no_babysit_pr {
            prop_assert!(res.is_err(), "contradictory --babysit-pr and --no-babysit-pr must fail closed");
            return Ok(());
        }
        if max_rounds.is_some_and(|r| r > MAX_BABYSIT_FIX_ROUNDS) {
            prop_assert!(res.is_err(), "max_fix_rounds > MAX_BABYSIT_FIX_ROUNDS must fail closed");
            return Ok(());
        }
        let plan = res.expect("valid flag combination must resolve");
        prop_assert_eq!(plan.open_pr, open_pr);
        prop_assert!(!plan.auto_merge_enabled, "CLI default PR babysit must NEVER enable silent auto-merge");
        prop_assert_eq!(plan.max_fix_rounds, max_rounds.unwrap_or(DEFAULT_BABYSIT_MAX_FIX_ROUNDS));
        if no_babysit_pr {
            prop_assert_eq!(plan.mode, PrBabysitMode::Off);
        } else if open_pr || babysit_pr {
            prop_assert_eq!(plan.mode, PrBabysitMode::UntilReady);
        } else {
            prop_assert_eq!(plan.mode, PrBabysitMode::Off);
        }
    }
}

// ============================================================================
// INV-T3-2: CLI `run` Flags, Post-Run Hook, & Real Binary `pr-babysit` Subcommand
// ============================================================================

#[test]
fn test_cli_run_and_pr_babysit_flag_parsing_and_validation() {
    // 1. `--open-pr` alone defaults babysitting ON (`UntilReady`), never auto-merge.
    let parsed_default = Cli::try_parse_from(["swarm-runner", "run", "Ship feature", "--open-pr"])
        .expect("parse --open-pr");
    match parsed_default.command {
        Commands::Run {
            open_pr,
            pr_base,
            babysit_pr,
            no_babysit_pr,
            babysit_max_fix_rounds,
            ..
        } => {
            assert!(open_pr);
            assert_eq!(pr_base, None);
            assert!(!babysit_pr);
            assert!(!no_babysit_pr);
            assert_eq!(babysit_max_fix_rounds, None);
            let plan = resolve_cli_pr_babysit_plan(
                open_pr,
                babysit_pr,
                no_babysit_pr,
                babysit_max_fix_rounds,
            )
            .expect("resolve plan");
            assert_eq!(plan.mode, PrBabysitMode::UntilReady);
            assert!(!plan.auto_merge_enabled);
            assert_eq!(plan.max_fix_rounds, DEFAULT_BABYSIT_MAX_FIX_ROUNDS);
        }
        other => unreachable!("expected Commands::Run, got {other:?}"),
    }

    // 2. `--open-pr --pr-base develop --babysit-max-fix-rounds 5`
    let parsed_custom = Cli::try_parse_from([
        "swarm-runner",
        "run",
        "Ship feature",
        "--open-pr",
        "--pr-base",
        "develop",
        "--babysit-max-fix-rounds",
        "5",
    ])
    .expect("parse custom run pr flags");
    match parsed_custom.command {
        Commands::Run {
            open_pr,
            pr_base,
            babysit_pr,
            no_babysit_pr,
            babysit_max_fix_rounds,
            ..
        } => {
            assert!(open_pr);
            assert_eq!(pr_base.as_deref(), Some("develop"));
            assert!(!babysit_pr);
            assert!(!no_babysit_pr);
            assert_eq!(babysit_max_fix_rounds, Some(5));
        }
        other => unreachable!("expected Commands::Run, got {other:?}"),
    }

    // 3. `--open-pr --no-babysit-pr` opts out cleanly.
    let parsed_opt_out = Cli::try_parse_from([
        "swarm-runner",
        "run",
        "Ship feature",
        "--open-pr",
        "--no-babysit-pr",
    ])
    .expect("parse --no-babysit-pr");
    match parsed_opt_out.command {
        Commands::Run {
            open_pr,
            babysit_pr,
            no_babysit_pr,
            babysit_max_fix_rounds,
            ..
        } => {
            let plan = resolve_cli_pr_babysit_plan(
                open_pr,
                babysit_pr,
                no_babysit_pr,
                babysit_max_fix_rounds,
            )
            .expect("resolve opt-out");
            assert!(plan.open_pr);
            assert_eq!(plan.mode, PrBabysitMode::Off);
            assert!(!plan.auto_merge_enabled);
        }
        other => unreachable!("expected Commands::Run, got {other:?}"),
    }

    // 4. Conflicting `--babysit-pr` and `--no-babysit-pr` rejected by clap.
    assert!(
        Cli::try_parse_from([
            "swarm-runner",
            "run",
            "Ship feature",
            "--babysit-pr",
            "--no-babysit-pr",
        ])
        .is_err(),
        "clap must reject conflicting --babysit-pr and --no-babysit-pr"
    );

    // 5. Standalone `swarm-runner pr-babysit` subcommand parsing.
    let parsed_sub = Cli::try_parse_from([
        "swarm-runner",
        "pr-babysit",
        "--target",
        "/tmp/repo",
        "--pr",
        "42",
        "--pr-base",
        "main",
        "--max-fix-rounds",
        "4",
        "--poll-interval-ms",
        "25",
        "--max-polls",
        "8",
        "--no-jev",
        "--json",
    ])
    .expect("parse pr-babysit subcommand");
    match parsed_sub.command {
        Commands::PrBabysit(args) => {
            assert_eq!(args.target, PathBuf::from("/tmp/repo"));
            assert_eq!(args.pr, 42);
            assert_eq!(args.pr_base.as_deref(), Some("main"));
            assert_eq!(args.max_fix_rounds, Some(4));
            assert_eq!(args.poll_interval_ms, Some(25));
            assert_eq!(args.max_polls, Some(8));
            assert!(args.no_jev);
            assert!(args.json);
        }
        other => unreachable!("expected Commands::PrBabysit, got {other:?}"),
    }
}

#[tokio::test]
async fn test_post_run_pr_lifecycle_open_pr_base_opt_out_and_noop() {
    // Case 1: `--open-pr --pr-base develop` -> creates 1 PR with `base == "develop"`,
    // registers babysitter row with `UntilReady` and `auto_merge_enabled == false`.
    {
        let (mock, addr, server) = spawn_mock_github().await;
        let tmp = TempDir::new().unwrap();
        let run_id = "run-cli-open-pr";
        let title = "CLI Open PR Develop";
        let branch = build_swarm_pr_branch(run_id, title);
        let (home, repo_dir, _bare, _base_sha, branch_sha) =
            init_repo_with_swarm_branch(&tmp, &branch, "feat.txt", "cli change\n");
        *mock.head_sha.lock().unwrap() = branch_sha;

        set_secret(&home, "GITHUB_TOKEN", "ghp_T3CliOpenPrToken1234567890").unwrap();
        let hub = Arc::new(SwarmHub::open(home, Arc::new(RecordingFixExec::default())).unwrap());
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
                    pr_per_swarm: false,
                    base_branch: Some("main".into()),
                    ..Default::default()
                }),
                linear: None,
            })
            .unwrap();

        let run_pr = RunPrOptions {
            open_pr: true,
            pr_base: Some("develop".to_owned()),
            babysit_pr: false,
            no_babysit_pr: false,
            babysit_max_fix_rounds: Some(4),
        };
        let outcome =
            handle_post_run_pr_lifecycle(&hub, &reg.id, run_id, title, "Run complete", &run_pr)
                .await
                .expect("post-run PR lifecycle must succeed");

        assert_eq!(mock.pr_created_count.load(Ordering::SeqCst), 1);
        let bodies = mock.pr_create_bodies.lock().unwrap();
        assert_eq!(bodies.len(), 1);
        assert_eq!(
            bodies[0]["base"].as_str(),
            Some("develop"),
            "POST /pulls body must honour `--pr-base develop`, got: {}",
            bodies[0]
        );
        assert_eq!(outcome.pr_number, Some(58));
        assert_eq!(outcome.babysit_mode, PrBabysitMode::UntilReady);
        assert!(!outcome.auto_merge_enabled);
        assert!(outcome.babysitter_registered);

        let key = PrWatcherKey::new("acme", "demo", 58).unwrap();
        let state = store
            .get_pr_babysit_state(&key)
            .unwrap()
            .expect("babysitter row must be persisted for `--open-pr`");
        assert_eq!(state.mode, PrBabysitMode::UntilReady);
        assert!(!state.auto_merge_enabled);
        assert_eq!(state.max_fix_rounds, 4);

        server.abort();
    }

    // Case 2: `--open-pr --no-babysit-pr` -> creates 1 PR, registers ZERO babysitter rows.
    {
        let (mock, addr, server) = spawn_mock_github().await;
        let tmp = TempDir::new().unwrap();
        let run_id = "run-cli-no-babysit";
        let title = "CLI Open PR No Babysit";
        let branch = build_swarm_pr_branch(run_id, title);
        let (home, repo_dir, _bare, _base_sha, branch_sha) =
            init_repo_with_swarm_branch(&tmp, &branch, "feat.txt", "cli opt-out\n");
        *mock.head_sha.lock().unwrap() = branch_sha;

        set_secret(&home, "GITHUB_TOKEN", "ghp_T3CliNoBabysitToken123456").unwrap();
        let hub = Arc::new(SwarmHub::open(home, Arc::new(RecordingFixExec::default())).unwrap());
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
                    pr_per_swarm: false,
                    base_branch: Some("main".into()),
                    ..Default::default()
                }),
                linear: None,
            })
            .unwrap();

        let run_pr = RunPrOptions {
            open_pr: true,
            pr_base: None,
            babysit_pr: false,
            no_babysit_pr: true,
            babysit_max_fix_rounds: None,
        };
        let outcome =
            handle_post_run_pr_lifecycle(&hub, &reg.id, run_id, title, "Run complete", &run_pr)
                .await
                .expect("post-run PR opt-out must succeed");

        assert_eq!(mock.pr_created_count.load(Ordering::SeqCst), 1);
        assert_eq!(outcome.pr_number, Some(58));
        assert_eq!(outcome.babysit_mode, PrBabysitMode::Off);
        assert!(!outcome.auto_merge_enabled);
        assert!(!outcome.babysitter_registered);
        assert_eq!(store.list_pr_babysit_states().unwrap(), Vec::new());
        assert_eq!(hub.pr_babysit_active_count(), 0);

        server.abort();
    }

    // Case 3: No `--open-pr` -> ZERO PR creation calls and ZERO babysitter rows.
    {
        let (mock, addr, server) = spawn_mock_github().await;
        let tmp = TempDir::new().unwrap();
        let run_id = "run-cli-noop";
        let title = "CLI No Open PR";
        let branch = build_swarm_pr_branch(run_id, title);
        let (home, repo_dir, _bare, _base_sha, branch_sha) =
            init_repo_with_swarm_branch(&tmp, &branch, "feat.txt", "cli noop\n");
        *mock.head_sha.lock().unwrap() = branch_sha;

        set_secret(&home, "GITHUB_TOKEN", "ghp_T3CliNoopToken1234567890").unwrap();
        let hub = Arc::new(SwarmHub::open(home, Arc::new(RecordingFixExec::default())).unwrap());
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
                    pr_per_swarm: false,
                    base_branch: Some("main".into()),
                    ..Default::default()
                }),
                linear: None,
            })
            .unwrap();

        let run_pr = RunPrOptions::default();
        let outcome =
            handle_post_run_pr_lifecycle(&hub, &reg.id, run_id, title, "Run complete", &run_pr)
                .await
                .expect("post-run no-op must succeed");

        assert_eq!(mock.pr_created_count.load(Ordering::SeqCst), 0);
        assert_eq!(outcome.pr_number, None);
        assert_eq!(outcome.babysit_mode, PrBabysitMode::Off);
        assert!(!outcome.babysitter_registered);
        assert_eq!(store.list_pr_babysit_states().unwrap(), Vec::new());

        server.abort();
    }
}

#[tokio::test]
async fn test_cli_pr_babysit_invalid_config_exits_with_code_2() {
    let tmp = TempDir::new().unwrap();
    let bad_pr_args = PrBabysitArgs {
        target: tmp.path().to_path_buf(),
        pr: 0,
        pr_base: None,
        max_fix_rounds: None,
        no_jev: true,
        hub_home: Some(tmp.path().join("hub")),
        poll_interval_ms: Some(10),
        max_polls: Some(5),
        json: true,
    };
    assert_eq!(
        cmd_pr_babysit(&bad_pr_args).await,
        ExitCode::from(2),
        "--pr 0 must exit with config error code 2"
    );

    let bad_budget_args = PrBabysitArgs {
        target: tmp.path().to_path_buf(),
        pr: 58,
        pr_base: None,
        max_fix_rounds: Some(MAX_BABYSIT_FIX_ROUNDS + 1),
        no_jev: true,
        hub_home: Some(tmp.path().join("hub")),
        poll_interval_ms: Some(10),
        max_polls: Some(5),
        json: true,
    };
    assert_eq!(
        cmd_pr_babysit(&bad_budget_args).await,
        ExitCode::from(2),
        "--max-fix-rounds > MAX must exit with config error code 2"
    );
}

#[tokio::test]
async fn test_cli_pr_babysit_binary_happy_ready_and_dirty_escalated() {
    let bin = env!("CARGO_BIN_EXE_swarm-runner");

    // Subcase A: Green, clean PR -> exit 0, stdout parses strictly as JSON with status == "ready"
    // and auto_merge_enabled == false (diagnostics go to stderr only).
    {
        let (mock, addr, server) = spawn_mock_github().await;
        let tmp = TempDir::new().unwrap();
        let branch = "swarm/run-t3-bin-ready";
        let (home, repo_dir, _bare, base_sha, head_sha) =
            init_repo_with_swarm_branch(&tmp, branch, "feat.txt", "clean binary run\n");

        *mock.head_ref.lock().unwrap() = branch.to_owned();
        *mock.head_sha.lock().unwrap() = head_sha;
        *mock.base_sha.lock().unwrap() = base_sha;
        *mock.mergeable_state.lock().unwrap() = "clean".to_owned();

        set_secret(&home, "GITHUB_TOKEN", "ghp_T3BinReadyToken1234567890").unwrap();
        let store = AdvisorStore::open(&repo_dir).unwrap();
        store
            .save_repo_integrations(&RepoIntegrationsConfig {
                github: Some(GitHubRepoBinding {
                    owner: "acme".into(),
                    repo: "demo".into(),
                    pr_per_swarm: true,
                    base_branch: Some("main".into()),
                    babysit_pr: PrBabysitMode::UntilReady,
                    babysit_max_fix_rounds: 3,
                    babysit_auto_merge: false,
                    ..Default::default()
                }),
                linear: None,
            })
            .unwrap();

        let repo_arg = repo_dir.clone();
        let home_arg = home.clone();
        let api_base = format!("http://{addr}");
        let lin_url = format!("http://{addr}/graphql");
        let output = timeout(
            Duration::from_secs(15),
            tokio::task::spawn_blocking(move || {
                Command::new(bin)
                    .args([
                        "pr-babysit",
                        "--target",
                        repo_arg.to_str().unwrap(),
                        "--hub-home",
                        home_arg.to_str().unwrap(),
                        "--pr",
                        "58",
                        "--poll-interval-ms",
                        "10",
                        "--max-polls",
                        "10",
                        "--no-jev",
                        "--json",
                    ])
                    .env("SWARM_GITHUB_API_BASE", api_base)
                    .env("SWARM_LINEAR_API_URL", lin_url)
                    .output()
                    .expect("spawn swarm-runner pr-babysit")
            }),
        )
        .await
        .expect("binary pr-babysit ready run timed out")
        .expect("spawn_blocking join");

        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(
            output.status.code(),
            Some(0),
            "expected exit 0 on green clean PR; stdout={stdout} stderr={stderr}"
        );
        let parsed: Value = serde_json::from_str(&stdout).unwrap_or_else(|e| {
            unreachable!(
                "stdout must be pure valid JSON (diagnostics to stderr): {e}\nstdout={stdout}"
            )
        });
        assert_eq!(parsed["status"], json!("ready"));
        assert_eq!(parsed["ready_to_merge"], json!(true));
        assert_eq!(parsed["auto_merge_enabled"], json!(false));
        assert_eq!(parsed["escalated"], json!(false));
        assert_eq!(parsed["pr_number"], json!(58));
        assert!(mock.merge_requests.lock().unwrap().is_empty());

        server.abort();
    }

    // Subcase B: Dirty PR with `--max-fix-rounds 0` -> exit 1 and escalated JSON on stdout.
    {
        let (mock, addr, server) = spawn_mock_github().await;
        let tmp = TempDir::new().unwrap();
        let branch = "swarm/run-t3-bin-dirty";
        let (home, repo_dir, _bare, base_sha, head_sha) =
            init_repo_with_swarm_branch(&tmp, branch, "feat.txt", "dirty binary run\n");

        *mock.head_ref.lock().unwrap() = branch.to_owned();
        *mock.head_sha.lock().unwrap() = head_sha;
        *mock.base_sha.lock().unwrap() = base_sha;
        *mock.mergeable_state.lock().unwrap() = "dirty".to_owned();

        set_secret(&home, "GITHUB_TOKEN", "ghp_T3BinDirtyToken1234567890").unwrap();
        let store = AdvisorStore::open(&repo_dir).unwrap();
        store
            .save_repo_integrations(&RepoIntegrationsConfig {
                github: Some(GitHubRepoBinding {
                    owner: "acme".into(),
                    repo: "demo".into(),
                    pr_per_swarm: true,
                    base_branch: Some("main".into()),
                    babysit_pr: PrBabysitMode::UntilReady,
                    babysit_max_fix_rounds: 0,
                    babysit_auto_merge: false,
                    ..Default::default()
                }),
                linear: None,
            })
            .unwrap();

        let repo_arg = repo_dir.clone();
        let home_arg = home.clone();
        let api_base = format!("http://{addr}");
        let lin_url = format!("http://{addr}/graphql");
        let output = timeout(
            Duration::from_secs(15),
            tokio::task::spawn_blocking(move || {
                Command::new(bin)
                    .args([
                        "pr-babysit",
                        "--target",
                        repo_arg.to_str().unwrap(),
                        "--hub-home",
                        home_arg.to_str().unwrap(),
                        "--pr",
                        "58",
                        "--max-fix-rounds",
                        "0",
                        "--poll-interval-ms",
                        "10",
                        "--max-polls",
                        "10",
                        "--no-jev",
                        "--json",
                    ])
                    .env("SWARM_GITHUB_API_BASE", api_base)
                    .env("SWARM_LINEAR_API_URL", lin_url)
                    .output()
                    .expect("spawn swarm-runner pr-babysit dirty")
            }),
        )
        .await
        .expect("binary pr-babysit dirty run timed out")
        .expect("spawn_blocking join");

        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(
            output.status.code(),
            Some(1),
            "expected exit 1 on dirty PR with max-fix-rounds 0; stdout={stdout} stderr={stderr}"
        );
        let parsed: Value = serde_json::from_str(&stdout).unwrap_or_else(|e| {
            unreachable!("stdout must be pure valid JSON on escalation: {e}\nstdout={stdout}")
        });
        assert_eq!(parsed["status"], json!("blocked"));
        assert_eq!(parsed["escalated"], json!(true));
        assert_eq!(parsed["ready_to_merge"], json!(false));
        assert_eq!(parsed["auto_merge_enabled"], json!(false));

        server.abort();
    }
}

// ============================================================================
// INV-T3-3: End-to-End Mocked GitHub PR Babysit Loop
//   (Fix -> Green -> Ready, Behind Ancestry, Max-Polls Pin, Budget/Conflict Escalation)
// ============================================================================

#[tokio::test]
async fn test_e2e_mocked_github_loop_failing_ci_to_fix_round_to_green_ready() {
    let (mock, addr, server) = spawn_mock_github().await;
    let tmp = TempDir::new().unwrap();
    let branch = "swarm/run-t3-ci-fix";
    let (home, repo_dir, bare_dir, base_sha, initial_sha) =
        init_repo_with_swarm_branch(&tmp, branch, "feat.txt", "broken\n");

    *mock.head_ref.lock().unwrap() = branch.to_owned();
    *mock.head_sha.lock().unwrap() = initial_sha.clone();
    *mock.base_sha.lock().unwrap() = base_sha.clone();
    *mock.bare_repo_dir.lock().unwrap() = Some(bare_dir);
    *mock.flip_green_after_sha.lock().unwrap() = Some(initial_sha.clone());
    *mock.check_runs.lock().unwrap() = json!([
        {
            "id": 1,
            "name": "ci / rust-linux",
            "status": "completed",
            "conclusion": "failure",
            "html_url": "https://github.com/acme/demo/runs/1"
        }
    ]);

    set_secret(&home, "GITHUB_TOKEN", "ghp_T3LoopFixToken1234567890").unwrap();
    let exec = Arc::new(RecordingFixExec::with_auto_fix("feat.txt"));
    let hub = Arc::new(SwarmHub::open(home, Arc::clone(&exec)).unwrap());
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
                base_branch: Some("main".into()),
                babysit_pr: PrBabysitMode::UntilReady,
                babysit_max_fix_rounds: 3,
                babysit_auto_merge: false,
                ..Default::default()
            }),
            linear: None,
        })
        .unwrap();

    let key = PrWatcherKey::new("acme", "demo", 58).unwrap();
    seed_babysit_state(&store, &key, branch, &initial_sha, &base_sha, 3);
    let user_status_before = run_git(&repo_dir, &["status", "--porcelain"]);

    let opts = PrBabysitLoopOptions {
        poll_interval: Duration::from_millis(5),
        max_polls: 10,
        jev_client: None,
    };
    let summary = timeout(
        Duration::from_secs(15),
        run_pr_babysit_loop(&hub, &reg.id, &key, &opts),
    )
    .await
    .expect("babysit loop must complete within timeout")
    .expect("babysit loop must succeed");

    assert_eq!(summary.status, PrBabysitStatus::Ready);
    assert!(summary.ready_to_merge);
    assert!(!summary.escalated);
    assert!(!summary.auto_merge_enabled);
    assert_eq!(summary.fix_rounds_used, 1);
    assert_ne!(
        summary.head_sha, initial_sha,
        "fix round must push a new commit SHA to origin"
    );
    assert_eq!(exec.recorded().len(), 1);
    assert_eq!(exec.recorded()[0].branch, branch);
    assert_ne!(
        exec.recorded()[0].cwd,
        repo_dir,
        "repair turn must execute inside an isolated worktree, never the primary repo checkout"
    );
    assert!(
        mock.merge_requests.lock().unwrap().is_empty(),
        "UntilReady must NEVER auto-merge"
    );
    assert_eq!(
        run_git(&repo_dir, &["rev-parse", "--abbrev-ref", "HEAD"]),
        "main"
    );
    assert_eq!(
        run_git(&repo_dir, &["status", "--porcelain"]),
        user_status_before
    );

    server.abort();
}

#[tokio::test]
async fn test_e2e_mocked_github_loop_enforces_behind_by_zero_before_ready() {
    let (mock, addr, server) = spawn_mock_github().await;
    let tmp = TempDir::new().unwrap();
    let branch = "swarm/run-t3-behind-rebase";
    let (home, repo_dir, bare_dir, _base_sha, initial_sha) =
        init_repo_with_swarm_branch(&tmp, branch, "feat.txt", "feature\n");

    // Advance `main` on a disjoint file so the PR branch is genuinely behind `main`.
    fs::write(repo_dir.join("base.txt"), "base line updated on main\n").unwrap();
    run_git(&repo_dir, &["add", "base.txt"]);
    run_git(&repo_dir, &["commit", "-q", "-m", "advance main"]);
    let new_base_sha = run_git(&repo_dir, &["rev-parse", "HEAD"]);
    run_git(&repo_dir, &["push", "-q", "origin", "main"]);

    *mock.head_ref.lock().unwrap() = branch.to_owned();
    *mock.head_sha.lock().unwrap() = initial_sha.clone();
    *mock.base_sha.lock().unwrap() = new_base_sha.clone();
    *mock.mergeable_state.lock().unwrap() = "behind".to_owned();
    *mock.bare_repo_dir.lock().unwrap() = Some(bare_dir.clone());
    *mock.flip_clean_after_sha.lock().unwrap() = Some(initial_sha.clone());

    set_secret(&home, "GITHUB_TOKEN", "ghp_T3BehindToken1234567890").unwrap();
    let exec = Arc::new(RecordingFixExec::default());
    let hub = Arc::new(SwarmHub::open(home, Arc::clone(&exec)).unwrap());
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
                base_branch: Some("main".into()),
                babysit_pr: PrBabysitMode::UntilReady,
                babysit_max_fix_rounds: 3,
                babysit_auto_merge: false,
                ..Default::default()
            }),
            linear: None,
        })
        .unwrap();

    let key = PrWatcherKey::new("acme", "demo", 58).unwrap();
    seed_babysit_state(&store, &key, branch, &initial_sha, &new_base_sha, 3);

    let opts = PrBabysitLoopOptions {
        poll_interval: Duration::from_millis(5),
        max_polls: 10,
        jev_client: None,
    };
    let summary = timeout(
        Duration::from_secs(15),
        run_pr_babysit_loop(&hub, &reg.id, &key, &opts),
    )
    .await
    .expect("behind rebase loop must finish within timeout")
    .expect("behind rebase loop must succeed");

    assert_eq!(summary.status, PrBabysitStatus::Ready);
    assert!(summary.ready_to_merge);
    assert!(!summary.escalated);
    assert_ne!(
        summary.head_sha, initial_sha,
        "behind PR must be rebased onto base (behindBy == 0) before transitioning to Ready"
    );
    let ancestor_status = Command::new("git")
        .args([
            "merge-base",
            "--is-ancestor",
            &new_base_sha,
            &summary.head_sha,
        ])
        .current_dir(&bare_dir)
        .status()
        .expect("git merge-base --is-ancestor");
    assert!(
        ancestor_status.success(),
        "rebased PR head {} must have new base {} as ancestor (`behindBy == 0`)",
        summary.head_sha,
        new_base_sha
    );
    assert_eq!(
        *mock.mergeable_state.lock().unwrap(),
        "clean",
        "must only become Ready once mergeable_state is clean"
    );

    server.abort();
}

#[tokio::test]
async fn test_e2e_mocked_github_loop_max_polls_stays_watching_without_false_escalation() {
    let (mock, addr, server) = spawn_mock_github().await;
    let tmp = TempDir::new().unwrap();
    let branch = "swarm/run-t3-max-polls";
    let (home, repo_dir, _bare, base_sha, initial_sha) =
        init_repo_with_swarm_branch(&tmp, branch, "feat.txt", "pending ci\n");

    *mock.head_ref.lock().unwrap() = branch.to_owned();
    *mock.head_sha.lock().unwrap() = initial_sha.clone();
    *mock.base_sha.lock().unwrap() = base_sha.clone();
    *mock.check_runs.lock().unwrap() = json!([
        {
            "id": 1,
            "name": "ci / rust-linux",
            "status": "in_progress",
            "conclusion": null,
            "html_url": "https://github.com/acme/demo/runs/1"
        }
    ]);

    set_secret(&home, "GITHUB_TOKEN", "ghp_T3MaxPollsToken1234567890").unwrap();
    let exec = Arc::new(RecordingFixExec::default());
    let hub = Arc::new(SwarmHub::open(home, Arc::clone(&exec)).unwrap());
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
                base_branch: Some("main".into()),
                babysit_pr: PrBabysitMode::UntilReady,
                babysit_max_fix_rounds: 3,
                babysit_auto_merge: false,
                ..Default::default()
            }),
            linear: None,
        })
        .unwrap();

    let key = PrWatcherKey::new("acme", "demo", 58).unwrap();
    seed_babysit_state(&store, &key, branch, &initial_sha, &base_sha, 3);

    let opts = PrBabysitLoopOptions {
        poll_interval: Duration::from_millis(5),
        max_polls: 2,
        jev_client: None,
    };
    let summary = timeout(
        Duration::from_secs(10),
        run_pr_babysit_loop(&hub, &reg.id, &key, &opts),
    )
    .await
    .expect("max_polls loop must return promptly")
    .expect("max_polls loop must return clean summary");

    assert_eq!(summary.polls_executed, 2);
    assert_eq!(
        summary.status,
        PrBabysitStatus::Watching,
        "hitting max_polls while CI is still pending must stay Watching (never falsely Blocked)"
    );
    assert!(!summary.escalated);
    assert!(!summary.ready_to_merge);
    assert_eq!(summary.escalation_reason, None);
    assert_eq!(
        store.list_escalations().unwrap(),
        Vec::new(),
        "hitting max_polls must write zero Decision Cards"
    );

    server.abort();
}

#[tokio::test]
async fn test_e2e_mocked_github_loop_escalates_on_budget_exhausted_and_merge_conflict() {
    // Subcase A: Budget exhausted while CI remains failing -> early Blocked + descriptive reason.
    {
        let (mock, addr, server) = spawn_mock_github().await;
        let tmp = TempDir::new().unwrap();
        let branch = "swarm/run-t3-budget-exhausted";
        let (home, repo_dir, _bare, base_sha, initial_sha) =
            init_repo_with_swarm_branch(&tmp, branch, "feat.txt", "broken\n");

        *mock.head_ref.lock().unwrap() = branch.to_owned();
        *mock.head_sha.lock().unwrap() = initial_sha.clone();
        *mock.base_sha.lock().unwrap() = base_sha.clone();
        *mock.check_runs.lock().unwrap() = json!([
            {
                "id": 1,
                "name": "ci / rust-linux",
                "status": "completed",
                "conclusion": "failure",
                "html_url": "https://github.com/acme/demo/runs/1"
            }
        ]);

        set_secret(&home, "GITHUB_TOKEN", "ghp_T3BudgetToken1234567890").unwrap();
        let exec = Arc::new(RecordingFixExec::default());
        let hub = Arc::new(SwarmHub::open(home, Arc::clone(&exec)).unwrap());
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
                    base_branch: Some("main".into()),
                    babysit_pr: PrBabysitMode::UntilReady,
                    babysit_max_fix_rounds: 1,
                    babysit_auto_merge: false,
                    ..Default::default()
                }),
                linear: None,
            })
            .unwrap();

        let key = PrWatcherKey::new("acme", "demo", 58).unwrap();
        seed_babysit_state(&store, &key, branch, &initial_sha, &base_sha, 1);

        let max_polls = 6;
        let opts = PrBabysitLoopOptions {
            poll_interval: Duration::from_millis(5),
            max_polls,
            jev_client: None,
        };
        let summary = timeout(
            Duration::from_secs(15),
            run_pr_babysit_loop(&hub, &reg.id, &key, &opts),
        )
        .await
        .expect("exhaustion loop must finish within timeout")
        .expect("exhaustion loop must return clean summary");

        assert_eq!(summary.status, PrBabysitStatus::Blocked);
        assert!(!summary.ready_to_merge);
        assert!(summary.escalated);
        assert!(
            summary.polls_executed < max_polls,
            "budget exhaustion must escalate early (< {max_polls} polls), got {}",
            summary.polls_executed
        );
        let reason = summary
            .escalation_reason
            .as_deref()
            .expect("escalation_reason must be set on budget exhaustion")
            .to_ascii_lowercase();
        assert!(
            reason.contains("budget") || reason.contains("round") || reason.contains("exhaust"),
            "escalation_reason must describe fix-budget exhaustion, got: {reason:?}"
        );
        assert_eq!(summary.fix_rounds_used, 1);
        assert_eq!(exec.recorded().len(), 1);
        let cards = store.list_escalations().unwrap();
        assert!(
            cards
                .iter()
                .any(|c| c.status == EscalationStatus::AwaitingUser),
            "budget exhaustion must persist an AwaitingUser Decision Card"
        );

        server.abort();
    }

    // Subcase B: Real merge conflict (`mergeable_state == "dirty"`) -> early Blocked + reason.
    {
        let (mock, addr, server) = spawn_mock_github().await;
        let tmp = TempDir::new().unwrap();
        let branch = "swarm/run-t3-conflict";
        let (home, repo_dir, _bare, _base_sha, initial_sha) =
            init_repo_with_swarm_branch(&tmp, branch, "shared.txt", "swarm branch edit\n");

        // Create a conflicting edit on `main` and push it to `origin`.
        fs::write(repo_dir.join("shared.txt"), "main conflicting edit\n").unwrap();
        run_git(&repo_dir, &["add", "shared.txt"]);
        run_git(&repo_dir, &["commit", "-q", "-m", "conflicting main edit"]);
        let new_base_sha = run_git(&repo_dir, &["rev-parse", "HEAD"]);
        run_git(&repo_dir, &["push", "-q", "origin", "main"]);

        *mock.head_ref.lock().unwrap() = branch.to_owned();
        *mock.head_sha.lock().unwrap() = initial_sha.clone();
        *mock.base_sha.lock().unwrap() = new_base_sha.clone();
        *mock.mergeable_state.lock().unwrap() = "dirty".to_owned();

        set_secret(&home, "GITHUB_TOKEN", "ghp_T3ConflictToken1234567890").unwrap();
        let exec = Arc::new(RecordingFixExec::default());
        let hub = Arc::new(SwarmHub::open(home, Arc::clone(&exec)).unwrap());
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
                    base_branch: Some("main".into()),
                    babysit_pr: PrBabysitMode::UntilReady,
                    babysit_max_fix_rounds: 3,
                    babysit_auto_merge: false,
                    ..Default::default()
                }),
                linear: None,
            })
            .unwrap();

        let key = PrWatcherKey::new("acme", "demo", 58).unwrap();
        seed_babysit_state(&store, &key, branch, &initial_sha, &new_base_sha, 3);
        let user_status_before = run_git(&repo_dir, &["status", "--porcelain"]);

        let max_polls = 6;
        let opts = PrBabysitLoopOptions {
            poll_interval: Duration::from_millis(5),
            max_polls,
            jev_client: None,
        };
        let summary = timeout(
            Duration::from_secs(15),
            run_pr_babysit_loop(&hub, &reg.id, &key, &opts),
        )
        .await
        .expect("conflict loop must finish within timeout")
        .expect("conflict loop must return clean summary");

        assert_eq!(summary.status, PrBabysitStatus::Blocked);
        assert!(!summary.ready_to_merge);
        assert!(summary.escalated);
        assert!(
            summary.polls_executed < max_polls,
            "merge conflict must escalate early (< {max_polls} polls), got {}",
            summary.polls_executed
        );
        let reason = summary
            .escalation_reason
            .as_deref()
            .expect("escalation_reason must be set on merge conflict")
            .to_ascii_lowercase();
        assert!(
            reason.contains("conflict") || reason.contains("rebase") || reason.contains("dirty"),
            "escalation_reason must name the merge/rebase conflict, got: {reason:?}"
        );
        let cards = store.list_escalations().unwrap();
        assert!(
            cards
                .iter()
                .any(|c| c.status == EscalationStatus::AwaitingUser),
            "merge conflict must persist an AwaitingUser Decision Card"
        );
        assert_eq!(
            run_git(&repo_dir, &["rev-parse", "--abbrev-ref", "HEAD"]),
            "main"
        );
        assert_eq!(
            run_git(&repo_dir, &["status", "--porcelain"]),
            user_status_before
        );

        server.abort();
    }
}

// ============================================================================
// INV-T3-4: Pure Confidence-Gated PR-Comment Triage (using T1 `core::jev`)
// ============================================================================

fn arb_disposition() -> impl Strategy<Value = PrCommentDisposition> {
    prop_oneof![
        Just(PrCommentDisposition::ActionableFix),
        Just(PrCommentDisposition::NeedsHumanAnswer),
        Just(PrCommentDisposition::NonBlockingNit),
        Just(PrCommentDisposition::Resolved),
    ]
}

fn disposition_wire_str(d: PrCommentDisposition) -> &'static str {
    match d {
        PrCommentDisposition::ActionableFix => "actionable_fix",
        PrCommentDisposition::NeedsHumanAnswer => "needs_human_answer",
        PrCommentDisposition::NonBlockingNit => "non_blocking_nit",
        PrCommentDisposition::Resolved => "resolved",
    }
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 256,
        failure_persistence: None,
        rng_seed: RngSeed::Fixed(0x5EED_00C4_0004),
        ..ProptestConfig::default()
    })]

    #[test]
    fn prop_pure_comment_triage_enforces_confidence_threshold_and_never_drops_borderline(
        disposition in arb_disposition(),
        confidence_bps in 0u32..=1000u32,
        locked in any::<bool>(),
        fallback_used in any::<bool>(),
    ) {
        let confidence = f64::from(confidence_bps) / 1000.0;
        let threshold = DEFAULT_JEV_CONFIDENCE_THRESHOLD;
        let obs = mk_observation_with_threads(
            "abcdef1234567890abcdef1234567890abcdef12",
            vec![PrReviewThread {
                id: "rt-prop-1".to_owned(),
                is_resolved: false,
                author: "reviewer-alice".to_owned(),
                path: Some("src/lib.rs".to_owned()),
                line: Some(12),
                body: "Review feedback body".to_owned(),
            }],
        );

        // Verify T1's `resolve_pr_comment_disposition` agrees on threshold & fallback gating.
        let wire_choice = disposition_wire_str(disposition);
        let mut probs = BTreeMap::new();
        probs.insert(wire_choice.to_owned(), confidence);
        let mut answers = BTreeMap::new();
        answers.insert(
            "pr_comment_disposition".to_owned(),
            JevAnswer {
                choice: wire_choice.to_owned(),
                probabilities: probs,
                confidence,
            },
        );
        let receipt = JevDecisionReceipt {
            id: "dec_prop_t3".to_owned(),
            model: DEFAULT_JEV_MODEL.to_owned(),
            phase: JevPhase::PrTriage,
            answers,
            latency_ms: 12,
            cost_usd: 0.0001,
            fallback_used,
            fallback_reason: None,
        };
        let policy = JevPolicy {
            confidence_threshold: threshold,
            ..JevPolicy::default()
        };
        let (resolved_disp, gated) = resolve_pr_comment_disposition(Some(&receipt), &policy);
        if !fallback_used && confidence >= threshold {
            prop_assert_eq!(resolved_disp, Some(disposition));
            prop_assert!(
                matches!(gated, JevGatedDecision::Locked { .. }),
                "expected Locked, got {gated:?}"
            );
        } else {
            prop_assert_eq!(resolved_disp, None);
            prop_assert!(
                matches!(gated, JevGatedDecision::Advisory { .. }),
                "expected Advisory, got {gated:?}"
            );
        }

        let verdicts = vec![PrCommentTriageVerdict {
            thread_id: "rt-prop-1".to_owned(),
            disposition,
            confidence,
            locked,
            fallback_used,
        }];

        let out = apply_comment_triage_to_observation(&obs, &verdicts, threshold);
        let review_summary = evaluate_review_gate_summary(
            &out.observation.head_sha,
            &out.observation.pr_author,
            out.observation.viewer.as_deref(),
            &out.observation.checks,
            &out.observation.comments,
            &out.observation.reviews,
            &out.observation.review_threads,
        );

        let is_effective_lock = !fallback_used && locked && confidence >= threshold;
        if is_effective_lock {
            match disposition {
                PrCommentDisposition::NonBlockingNit | PrCommentDisposition::Resolved => {
                    prop_assert_eq!(review_summary.unresolved_blocking_threads, 0);
                    prop_assert_eq!(out.skipped_nit_thread_ids, vec!["rt-prop-1".to_owned()]);
                    prop_assert!(out.human_answer_threads.is_empty());
                }
                PrCommentDisposition::ActionableFix => {
                    prop_assert_eq!(review_summary.unresolved_blocking_threads, 1);
                    prop_assert_eq!(out.actionable_thread_ids, vec!["rt-prop-1".to_owned()]);
                    prop_assert!(out.skipped_nit_thread_ids.is_empty());
                }
                PrCommentDisposition::NeedsHumanAnswer => {
                    prop_assert_eq!(out.human_answer_threads, vec!["rt-prop-1".to_owned()]);
                    prop_assert!(out.skipped_nit_thread_ids.is_empty());
                }
            }
        } else {
            // Borderline (< 0.80), unlocked, or fallback MUST NEVER suppress the human thread!
            prop_assert_eq!(review_summary.unresolved_blocking_threads, 1);
            prop_assert!(out.skipped_nit_thread_ids.is_empty());
            prop_assert!(out.human_answer_threads.is_empty());
            prop_assert_eq!(out.fallback_thread_ids, vec!["rt-prop-1".to_owned()]);
        }
    }
}

// ============================================================================
// INV-T3-5: Hermetic Mock Jev Server Triage (T1 JevDecisionClient) + Cache + Fail-Open
// ============================================================================

#[tokio::test]
async fn test_jev_high_confidence_nit_skips_fix_round_caches_across_reopen_and_invalidates_on_new_comment()
 {
    let nit_body = "tiny optional nit: consider renaming var later";
    let (gh_mock, gh_addr, gh_server) = spawn_mock_github().await;
    let (jev_mock, jev_endpoint, jev_server) = spawn_mock_jev(MockJevMode::Choice {
        disposition: "non_blocking_nit".to_owned(),
        confidence: 0.94,
    })
    .await;

    let tmp = TempDir::new().unwrap();
    let branch = "swarm/run-t3-jev-nit";
    let (home, repo_dir, _bare, base_sha, head_sha) =
        init_repo_with_swarm_branch(&tmp, branch, "feat.txt", "clean\n");

    *gh_mock.head_ref.lock().unwrap() = branch.to_owned();
    *gh_mock.head_sha.lock().unwrap() = head_sha.clone();
    *gh_mock.base_sha.lock().unwrap() = base_sha.clone();
    *gh_mock.review_threads.lock().unwrap() = vec![MockReviewThread {
        id: "rt-nit-1".to_owned(),
        is_resolved: false,
        author: "reviewer-alice".to_owned(),
        path: Some("feat.txt".to_owned()),
        line: Some(1),
        body: nit_body.to_owned(),
    }];

    set_secret(&home, "GITHUB_TOKEN", "ghp_T3JevNitToken1234567890").unwrap();
    let jev_client = JevDecisionClient::with_endpoint(
        JevPolicy::default(),
        Some("sk-or-v1-t3-nit-key-0001".to_owned()),
        jev_endpoint.clone(),
    );
    let key = PrWatcherKey::new("acme", "demo", 58).unwrap();

    // Poll 1: debounces CI, sends exact `POST /api/alpha/decisions` request with comment text
    // and single `pr_comment_disposition` question, skips fix round, persists cache to SQLite.
    let reg_id = {
        let exec = Arc::new(RecordingFixExec::default());
        let hub = Arc::new(SwarmHub::open(home.clone(), Arc::clone(&exec)).unwrap());
        hub.set_integration_endpoints(IntegrationEndpoints::new(
            format!("http://{gh_addr}"),
            format!("http://{gh_addr}/graphql"),
        ));
        let reg = hub.register_repo(&repo_dir).unwrap();
        let store = AdvisorStore::open(&repo_dir).unwrap();
        store
            .save_repo_integrations(&RepoIntegrationsConfig {
                github: Some(GitHubRepoBinding {
                    owner: "acme".into(),
                    repo: "demo".into(),
                    pr_per_swarm: true,
                    base_branch: Some("main".into()),
                    babysit_pr: PrBabysitMode::UntilReady,
                    babysit_max_fix_rounds: 3,
                    babysit_auto_merge: false,
                    ..Default::default()
                }),
                linear: None,
            })
            .unwrap();
        seed_babysit_state(&store, &key, branch, &head_sha, &base_sha, 3);

        let st1 = poll_pr_babysitter_once_with_jev(&hub, &reg.id, &key, &jev_client)
            .await
            .expect("poll 1 must succeed");
        assert_eq!(st1.status, PrBabysitStatus::Watching);
        assert_eq!(st1.fix_rounds_used, 0);
        assert!(exec.recorded().is_empty());
        assert_eq!(
            jev_mock.hits(),
            1,
            "Jev must be called once on poll 1 to classify the unresolved human thread"
        );
        {
            let auths = jev_mock.auth_headers.lock().unwrap();
            assert_eq!(
                auths.first().map(String::as_str),
                Some("Bearer sk-or-v1-t3-nit-key-0001"),
                "Jev request must include Authorization: Bearer <key>"
            );
            let reqs = jev_mock.requests.lock().unwrap();
            let first = reqs.first().expect("recorded Jev request body");
            assert_eq!(first["model"], json!(DEFAULT_JEV_MODEL));
            let state_str = first["state"]
                .as_str()
                .expect("Jev request `state` must be a string");
            assert!(
                state_str.contains(nit_body),
                "Jev request `state` must contain the review thread comment text, got: {state_str:?}"
            );
            let questions = first["questions"]
                .as_object()
                .expect("Jev request `questions` must be an object");
            assert_eq!(
                questions.len(),
                1,
                "t=pr Jev request must ask exactly 1 question, got: {questions:?}"
            );
            assert!(
                questions.contains_key("pr_comment_disposition"),
                "t=pr Jev request must ask `pr_comment_disposition`, got: {questions:?}"
            );
        }
        reg.id
    };

    // Cold reopen: reconstruct brand-new SwarmHub & AdvisorStore from disk!
    // Poll 2 via `run_pr_babysit_loop`: CI hits 2-poll Green, cached `non_blocking_nit` skips
    // duplicate Jev HTTP call AND skips any fix round, transitions cleanly to Ready, and lists
    // `"rt-nit-1"` in `summary.jev_dismissed_threads`!
    let exec2 = Arc::new(RecordingFixExec::default());
    let hub2 = Arc::new(SwarmHub::open(home.clone(), Arc::clone(&exec2)).unwrap());
    hub2.set_integration_endpoints(IntegrationEndpoints::new(
        format!("http://{gh_addr}"),
        format!("http://{gh_addr}/graphql"),
    ));
    let loop_opts = PrBabysitLoopOptions {
        poll_interval: Duration::from_millis(5),
        max_polls: 4,
        jev_client: Some(jev_client.clone()),
    };
    let summary = timeout(
        Duration::from_secs(10),
        run_pr_babysit_loop(&hub2, &reg_id, &key, &loop_opts),
    )
    .await
    .expect("post-reopen nit loop timed out")
    .expect("post-reopen nit loop must succeed");

    assert_eq!(
        summary.status,
        PrBabysitStatus::Ready,
        "high-confidence non_blocking_nit must allow PR to become Ready without a fix round"
    );
    assert!(summary.ready_to_merge);
    assert_eq!(summary.fix_rounds_used, 0);
    assert!(exec2.recorded().is_empty());
    assert_eq!(
        jev_mock.hits(),
        1,
        "cached triage verdict must persist across cold reopen without re-calling Jev"
    );
    assert!(
        summary
            .jev_dismissed_threads
            .iter()
            .any(|id| id == "rt-nit-1"),
        "PrBabysitLoopSummary must surface Jev auto-dismissed thread IDs, got: {:?}",
        summary.jev_dismissed_threads
    );

    // Phase 2: Cache invalidation when the SAME thread id (`rt-nit-1`) receives a new comment!
    // Re-arm watching state with the persisted `reported_keys` intact, update `rt-nit-1`'s body
    // to a real bug report, switch mock Jev to `actionable_fix @ 0.95`, and verify Jev IS
    // re-queried and a fix round IS dispatched (never silently skipped by stale thread-only cache).
    {
        let store = AdvisorStore::open(&repo_dir).unwrap();
        let mut persisted = store.get_pr_babysit_state(&key).unwrap().unwrap();
        persisted.status = PrBabysitStatus::Watching;
        store.upsert_pr_babysit_state(&persisted).unwrap();
    }
    let bug_followup = "Actually, looking closer this panics on empty slices — please fix!";
    *gh_mock.review_threads.lock().unwrap() = vec![MockReviewThread {
        id: "rt-nit-1".to_owned(),
        is_resolved: false,
        author: "reviewer-alice".to_owned(),
        path: Some("feat.txt".to_owned()),
        line: Some(1),
        body: bug_followup.to_owned(),
    }];
    jev_mock.set_mode(MockJevMode::Choice {
        disposition: "actionable_fix".to_owned(),
        confidence: 0.95,
    });

    let st_followup = poll_pr_babysitter_once_with_jev(&hub2, &reg_id, &key, &jev_client)
        .await
        .expect("follow-up poll on updated thread comment must succeed");
    assert_eq!(
        jev_mock.hits(),
        2,
        "a new/updated comment on an already-dismissed thread must invalidate the cache and re-query Jev"
    );
    assert_eq!(st_followup.fix_rounds_used, 1);
    assert_eq!(exec2.recorded().len(), 1);
    assert_ne!(st_followup.status, PrBabysitStatus::Ready);

    gh_server.abort();
    jev_server.abort();
}

#[tokio::test]
async fn test_jev_high_confidence_actionable_fix_triggers_fix_round_and_human_answer_escalates() {
    // Subcase A: High-confidence `actionable_fix` triggers bounded fix round.
    {
        let (gh_mock, gh_addr, gh_server) = spawn_mock_github().await;
        let (jev_mock, jev_endpoint, jev_server) = spawn_mock_jev(MockJevMode::Choice {
            disposition: "actionable_fix".to_owned(),
            confidence: 0.96,
        })
        .await;

        let tmp = TempDir::new().unwrap();
        let branch = "swarm/run-t3-jev-actionable";
        let (home, repo_dir, _bare, base_sha, head_sha) =
            init_repo_with_swarm_branch(&tmp, branch, "feat.txt", "needs fix\n");

        *gh_mock.head_ref.lock().unwrap() = branch.to_owned();
        *gh_mock.head_sha.lock().unwrap() = head_sha.clone();
        *gh_mock.base_sha.lock().unwrap() = base_sha.clone();
        *gh_mock.review_threads.lock().unwrap() = vec![MockReviewThread {
            id: "rt-bug-1".to_owned(),
            is_resolved: false,
            author: "reviewer-alice".to_owned(),
            path: Some("feat.txt".to_owned()),
            line: Some(1),
            body: "This panics on empty input; please return an Err".to_owned(),
        }];

        set_secret(&home, "GITHUB_TOKEN", "ghp_T3JevActToken1234567890").unwrap();
        let exec = Arc::new(RecordingFixExec::default());
        let hub = Arc::new(SwarmHub::open(home, Arc::clone(&exec)).unwrap());
        hub.set_integration_endpoints(IntegrationEndpoints::new(
            format!("http://{gh_addr}"),
            format!("http://{gh_addr}/graphql"),
        ));
        let reg = hub.register_repo(&repo_dir).unwrap();
        let store = AdvisorStore::open(&repo_dir).unwrap();
        store
            .save_repo_integrations(&RepoIntegrationsConfig {
                github: Some(GitHubRepoBinding {
                    owner: "acme".into(),
                    repo: "demo".into(),
                    pr_per_swarm: true,
                    base_branch: Some("main".into()),
                    babysit_pr: PrBabysitMode::UntilReady,
                    babysit_max_fix_rounds: 3,
                    babysit_auto_merge: false,
                    ..Default::default()
                }),
                linear: None,
            })
            .unwrap();

        let key = PrWatcherKey::new("acme", "demo", 58).unwrap();
        seed_babysit_state(&store, &key, branch, &head_sha, &base_sha, 3);

        let jev_client = JevDecisionClient::with_endpoint(
            JevPolicy::default(),
            Some("sk-or-v1-t3-actionable-key".to_owned()),
            jev_endpoint,
        );

        let _ = poll_pr_babysitter_once_with_jev(&hub, &reg.id, &key, &jev_client)
            .await
            .expect("poll 1");
        let st2 = poll_pr_babysitter_once_with_jev(&hub, &reg.id, &key, &jev_client)
            .await
            .expect("poll 2");

        assert_eq!(st2.fix_rounds_used, 1);
        assert_eq!(exec.recorded().len(), 1);
        assert_ne!(st2.status, PrBabysitStatus::Ready);
        assert!(jev_mock.hits() >= 1);

        gh_server.abort();
        jev_server.abort();
    }

    // Subcase B: High-confidence `needs_human_answer` escalates early (< max_polls) with
    // descriptive `escalation_reason` and zero fix rounds burned.
    {
        let question_body = "Should we break v1 config compatibility here or keep a shim?";
        let (gh_mock, gh_addr, gh_server) = spawn_mock_github().await;
        let (_jev_mock, jev_endpoint, jev_server) = spawn_mock_jev(MockJevMode::Choice {
            disposition: "needs_human_answer".to_owned(),
            confidence: 0.91,
        })
        .await;

        let tmp = TempDir::new().unwrap();
        let branch = "swarm/run-t3-jev-human";
        let (home, repo_dir, _bare, base_sha, head_sha) =
            init_repo_with_swarm_branch(&tmp, branch, "feat.txt", "question\n");

        *gh_mock.head_ref.lock().unwrap() = branch.to_owned();
        *gh_mock.head_sha.lock().unwrap() = head_sha.clone();
        *gh_mock.base_sha.lock().unwrap() = base_sha.clone();
        *gh_mock.review_threads.lock().unwrap() = vec![MockReviewThread {
            id: "rt-human-q".to_owned(),
            is_resolved: false,
            author: "reviewer-alice".to_owned(),
            path: Some("feat.txt".to_owned()),
            line: Some(1),
            body: question_body.to_owned(),
        }];

        set_secret(&home, "GITHUB_TOKEN", "ghp_T3JevHumanToken1234567890").unwrap();
        let exec = Arc::new(RecordingFixExec::default());
        let hub = Arc::new(SwarmHub::open(home, Arc::clone(&exec)).unwrap());
        hub.set_integration_endpoints(IntegrationEndpoints::new(
            format!("http://{gh_addr}"),
            format!("http://{gh_addr}/graphql"),
        ));
        let reg = hub.register_repo(&repo_dir).unwrap();
        let store = AdvisorStore::open(&repo_dir).unwrap();
        store
            .save_repo_integrations(&RepoIntegrationsConfig {
                github: Some(GitHubRepoBinding {
                    owner: "acme".into(),
                    repo: "demo".into(),
                    pr_per_swarm: true,
                    base_branch: Some("main".into()),
                    babysit_pr: PrBabysitMode::UntilReady,
                    babysit_max_fix_rounds: 3,
                    babysit_auto_merge: false,
                    ..Default::default()
                }),
                linear: None,
            })
            .unwrap();

        let key = PrWatcherKey::new("acme", "demo", 58).unwrap();
        seed_babysit_state(&store, &key, branch, &head_sha, &base_sha, 3);

        let max_polls = 6;
        let opts = PrBabysitLoopOptions {
            poll_interval: Duration::from_millis(5),
            max_polls,
            jev_client: Some(JevDecisionClient::with_endpoint(
                JevPolicy::default(),
                Some("sk-or-v1-t3-human-key".to_owned()),
                jev_endpoint,
            )),
        };
        let summary = timeout(
            Duration::from_secs(10),
            run_pr_babysit_loop(&hub, &reg.id, &key, &opts),
        )
        .await
        .expect("needs_human_answer loop must finish within timeout")
        .expect("needs_human_answer loop must return clean summary");

        assert_eq!(summary.status, PrBabysitStatus::Blocked);
        assert!(summary.escalated);
        assert!(!summary.ready_to_merge);
        assert!(
            summary.polls_executed < max_polls,
            "needs_human_answer must escalate early (< {max_polls} polls), got {}",
            summary.polls_executed
        );
        let reason = summary
            .escalation_reason
            .as_deref()
            .expect("escalation_reason must describe the human question")
            .to_ascii_lowercase();
        assert!(
            reason.contains("human")
                || reason.contains("answer")
                || reason.contains("compatibility")
                || reason.contains("shim")
                || reason.contains("rt-human-q"),
            "escalation_reason must name the human question or thread, got: {reason:?}"
        );
        assert_eq!(
            summary.fix_rounds_used, 0,
            "needs_human_answer must escalate directly without burning a fix round"
        );
        assert!(exec.recorded().is_empty());
        let cards = store.list_escalations().unwrap();
        assert!(
            cards
                .iter()
                .any(|c| c.status == EscalationStatus::AwaitingUser)
        );

        gh_server.abort();
        jev_server.abort();
    }
}

#[tokio::test]
async fn test_jev_borderline_confidence_falls_back_to_deterministic_pr_babysit() {
    let (gh_mock, gh_addr, gh_server) = spawn_mock_github().await;
    let (jev_mock, jev_endpoint, jev_server) = spawn_mock_jev(MockJevMode::Choice {
        disposition: "non_blocking_nit".to_owned(),
        confidence: 0.62,
    })
    .await;

    let tmp = TempDir::new().unwrap();
    let branch = "swarm/run-t3-jev-borderline";
    let (home, repo_dir, _bare, base_sha, head_sha) =
        init_repo_with_swarm_branch(&tmp, branch, "feat.txt", "ambiguous\n");

    *gh_mock.head_ref.lock().unwrap() = branch.to_owned();
    *gh_mock.head_sha.lock().unwrap() = head_sha.clone();
    *gh_mock.base_sha.lock().unwrap() = base_sha.clone();
    *gh_mock.review_threads.lock().unwrap() = vec![MockReviewThread {
        id: "rt-borderline-1".to_owned(),
        is_resolved: false,
        author: "reviewer-alice".to_owned(),
        path: Some("feat.txt".to_owned()),
        line: Some(1),
        body: "This looks off, could cause a subtle edge case".to_owned(),
    }];

    set_secret(&home, "GITHUB_TOKEN", "ghp_T3BorderlineToken1234567890").unwrap();
    let exec = Arc::new(RecordingFixExec::default());
    let hub = Arc::new(SwarmHub::open(home, Arc::clone(&exec)).unwrap());
    hub.set_integration_endpoints(IntegrationEndpoints::new(
        format!("http://{gh_addr}"),
        format!("http://{gh_addr}/graphql"),
    ));
    let reg = hub.register_repo(&repo_dir).unwrap();
    let store = AdvisorStore::open(&repo_dir).unwrap();
    store
        .save_repo_integrations(&RepoIntegrationsConfig {
            github: Some(GitHubRepoBinding {
                owner: "acme".into(),
                repo: "demo".into(),
                pr_per_swarm: true,
                base_branch: Some("main".into()),
                babysit_pr: PrBabysitMode::UntilReady,
                babysit_max_fix_rounds: 3,
                babysit_auto_merge: false,
                ..Default::default()
            }),
            linear: None,
        })
        .unwrap();

    let key = PrWatcherKey::new("acme", "demo", 58).unwrap();
    seed_babysit_state(&store, &key, branch, &head_sha, &base_sha, 3);

    let jev_client = JevDecisionClient::with_endpoint(
        JevPolicy::default(),
        Some("sk-or-v1-t3-borderline-key".to_owned()),
        jev_endpoint,
    );

    let _ = poll_pr_babysitter_once_with_jev(&hub, &reg.id, &key, &jev_client)
        .await
        .expect("poll 1");
    let st2 = poll_pr_babysitter_once_with_jev(&hub, &reg.id, &key, &jev_client)
        .await
        .expect("poll 2");

    assert!(jev_mock.hits() >= 1);
    assert_eq!(
        st2.fix_rounds_used, 1,
        "borderline (< 0.80) non_blocking_nit must NEVER suppress a human review thread"
    );
    assert_eq!(exec.recorded().len(), 1);
    assert_ne!(
        st2.status,
        PrBabysitStatus::Ready,
        "unresolved human thread must never transition to Ready on borderline Jev output"
    );

    gh_server.abort();
    jev_server.abort();
}

#[tokio::test]
async fn test_jev_http_error_timeout_and_disabled_fail_open_without_leaking_key() {
    let secret_key = "sk-or-v1-t3-secret-never-leak-998877";

    // Subcase A: HTTP 500 + mixed human & advisory-bot threads -> fail-open, advisory suppressed,
    // human thread triggers bounded fix round, status != Ready, API key never leaked.
    {
        let (gh_mock, gh_addr, gh_server) = spawn_mock_github().await;
        let (_jev_mock, jev_endpoint, jev_server) =
            spawn_mock_jev(MockJevMode::HttpError(500)).await;

        let tmp = TempDir::new().unwrap();
        let branch = "swarm/run-t3-jev-500";
        let (home, repo_dir, _bare, base_sha, head_sha) =
            init_repo_with_swarm_branch(&tmp, branch, "feat.txt", "code\n");

        *gh_mock.head_ref.lock().unwrap() = branch.to_owned();
        *gh_mock.head_sha.lock().unwrap() = head_sha.clone();
        *gh_mock.base_sha.lock().unwrap() = base_sha.clone();
        *gh_mock.review_threads.lock().unwrap() = vec![
            MockReviewThread {
                id: "rt-human-500".to_owned(),
                is_resolved: false,
                author: "reviewer-alice".to_owned(),
                path: Some("feat.txt".to_owned()),
                line: Some(1),
                body: "Missing bounds check".to_owned(),
            },
            MockReviewThread {
                id: "rt-advisory-500".to_owned(),
                is_resolved: false,
                author: "coderabbitai[bot]".to_owned(),
                path: Some("feat.txt".to_owned()),
                line: Some(1),
                body: "Advisory doc suggestion".to_owned(),
            },
        ];

        set_secret(&home, "GITHUB_TOKEN", "ghp_T3Jev500Token1234567890").unwrap();
        let exec = Arc::new(RecordingFixExec::default());
        let hub = Arc::new(SwarmHub::open(home, Arc::clone(&exec)).unwrap());
        hub.set_integration_endpoints(IntegrationEndpoints::new(
            format!("http://{gh_addr}"),
            format!("http://{gh_addr}/graphql"),
        ));
        let reg = hub.register_repo(&repo_dir).unwrap();
        let store = AdvisorStore::open(&repo_dir).unwrap();
        store
            .save_repo_integrations(&RepoIntegrationsConfig {
                github: Some(GitHubRepoBinding {
                    owner: "acme".into(),
                    repo: "demo".into(),
                    pr_per_swarm: true,
                    base_branch: Some("main".into()),
                    babysit_pr: PrBabysitMode::UntilReady,
                    babysit_max_fix_rounds: 3,
                    babysit_auto_merge: false,
                    ..Default::default()
                }),
                linear: None,
            })
            .unwrap();

        let key = PrWatcherKey::new("acme", "demo", 58).unwrap();
        seed_babysit_state(&store, &key, branch, &head_sha, &base_sha, 3);

        let jev_client = JevDecisionClient::with_endpoint(
            JevPolicy {
                timeout_ms: 1500,
                ..JevPolicy::default()
            },
            Some(secret_key.to_owned()),
            jev_endpoint,
        );

        let _ = poll_pr_babysitter_once_with_jev(&hub, &reg.id, &key, &jev_client)
            .await
            .expect("HTTP 500 from Jev must fail open cleanly");
        let st2 = poll_pr_babysitter_once_with_jev(&hub, &reg.id, &key, &jev_client)
            .await
            .expect("poll 2 must fail open cleanly");

        assert_eq!(st2.fix_rounds_used, 1);
        assert_eq!(exec.recorded().len(), 1);
        assert_ne!(st2.status, PrBabysitStatus::Ready);
        assert!(
            !exec.recorded()[0].user_message.contains(secret_key),
            "OPENROUTER_API_KEY must never leak into repair prompts"
        );
        for esc in store.list_escalations().unwrap() {
            assert!(
                !esc.user_summary
                    .as_deref()
                    .unwrap_or("")
                    .contains(secret_key)
            );
        }

        gh_server.abort();
        jev_server.abort();
    }

    // Subcase B: Barrier-gated slow Jev exceeding `timeout_ms: 150` fails open within `<= 1500ms`
    // (strictly below the 3000ms default, proving `policy.timeout_ms` is honoured!).
    {
        let gate = Arc::new(Notify::new());
        let (gh_mock, gh_addr, gh_server) = spawn_mock_github().await;
        let (jev_mock, jev_endpoint, jev_server) =
            spawn_mock_jev(MockJevMode::BlockUntilNotified(Arc::clone(&gate))).await;

        let tmp = TempDir::new().unwrap();
        let branch = "swarm/run-t3-jev-timeout";
        let (home, repo_dir, _bare, base_sha, head_sha) =
            init_repo_with_swarm_branch(&tmp, branch, "feat.txt", "timeout\n");

        *gh_mock.head_ref.lock().unwrap() = branch.to_owned();
        *gh_mock.head_sha.lock().unwrap() = head_sha.clone();
        *gh_mock.base_sha.lock().unwrap() = base_sha.clone();
        *gh_mock.review_threads.lock().unwrap() = vec![MockReviewThread {
            id: "rt-timeout-1".to_owned(),
            is_resolved: false,
            author: "reviewer-alice".to_owned(),
            path: Some("feat.txt".to_owned()),
            line: Some(1),
            body: "Please handle error path".to_owned(),
        }];

        set_secret(&home, "GITHUB_TOKEN", "ghp_T3JevTimeoutToken1234567890").unwrap();
        let exec = Arc::new(RecordingFixExec::default());
        let hub = Arc::new(SwarmHub::open(home, Arc::clone(&exec)).unwrap());
        hub.set_integration_endpoints(IntegrationEndpoints::new(
            format!("http://{gh_addr}"),
            format!("http://{gh_addr}/graphql"),
        ));
        let reg = hub.register_repo(&repo_dir).unwrap();
        let store = AdvisorStore::open(&repo_dir).unwrap();
        store
            .save_repo_integrations(&RepoIntegrationsConfig {
                github: Some(GitHubRepoBinding {
                    owner: "acme".into(),
                    repo: "demo".into(),
                    pr_per_swarm: true,
                    base_branch: Some("main".into()),
                    babysit_pr: PrBabysitMode::UntilReady,
                    babysit_max_fix_rounds: 3,
                    babysit_auto_merge: false,
                    ..Default::default()
                }),
                linear: None,
            })
            .unwrap();

        let key = PrWatcherKey::new("acme", "demo", 58).unwrap();
        seed_babysit_state(&store, &key, branch, &head_sha, &base_sha, 3);

        let jev_client = JevDecisionClient::with_endpoint(
            JevPolicy {
                timeout_ms: 150,
                ..JevPolicy::default()
            },
            Some(secret_key.to_owned()),
            jev_endpoint,
        );

        // Poll 1 has zero git subprocesses: bounding it at <= 1500ms strictly rejects any client
        // that ignores `policy.timeout_ms` (150ms) and hardcodes the 3000ms default.
        let st1 = timeout(
            Duration::from_millis(1500),
            poll_pr_babysitter_once_with_jev(&hub, &reg.id, &key, &jev_client),
        )
        .await
        .expect("poll 1 must honour policy.timeout_ms (150ms) well under 1500ms")
        .expect("poll 1 must fail open on timeout");
        assert_ne!(st1.status, PrBabysitStatus::Ready);
        assert!(jev_mock.hits() >= 1);

        let st2 = timeout(
            Duration::from_secs(5),
            poll_pr_babysitter_once_with_jev(&hub, &reg.id, &key, &jev_client),
        )
        .await
        .expect("poll 2 must fail open without hanging")
        .expect("poll 2 must fail open on timeout");

        assert_eq!(st2.fix_rounds_used, 1);
        assert_eq!(exec.recorded().len(), 1);
        assert_ne!(st2.status, PrBabysitStatus::Ready);

        gate.notify_waiters();
        gh_server.abort();
        jev_server.abort();
    }

    // Subcase C: `JevPolicy { enabled: false, .. }` makes zero Jev requests and uses deterministic
    // fallback without falsely marking Ready.
    {
        let (gh_mock, gh_addr, gh_server) = spawn_mock_github().await;
        let (jev_mock, jev_endpoint, jev_server) = spawn_mock_jev(MockJevMode::Choice {
            disposition: "non_blocking_nit".to_owned(),
            confidence: 0.99,
        })
        .await;

        let tmp = TempDir::new().unwrap();
        let branch = "swarm/run-t3-jev-disabled";
        let (home, repo_dir, _bare, base_sha, head_sha) =
            init_repo_with_swarm_branch(&tmp, branch, "feat.txt", "disabled\n");

        *gh_mock.head_ref.lock().unwrap() = branch.to_owned();
        *gh_mock.head_sha.lock().unwrap() = head_sha.clone();
        *gh_mock.base_sha.lock().unwrap() = base_sha.clone();
        *gh_mock.review_threads.lock().unwrap() = vec![MockReviewThread {
            id: "rt-disabled-1".to_owned(),
            is_resolved: false,
            author: "reviewer-alice".to_owned(),
            path: Some("feat.txt".to_owned()),
            line: Some(1),
            body: "Even a nit is handled deterministically when Jev is disabled".to_owned(),
        }];

        set_secret(&home, "GITHUB_TOKEN", "ghp_T3JevDisabledToken1234567890").unwrap();
        let exec = Arc::new(RecordingFixExec::default());
        let hub = Arc::new(SwarmHub::open(home, Arc::clone(&exec)).unwrap());
        hub.set_integration_endpoints(IntegrationEndpoints::new(
            format!("http://{gh_addr}"),
            format!("http://{gh_addr}/graphql"),
        ));
        let reg = hub.register_repo(&repo_dir).unwrap();
        let store = AdvisorStore::open(&repo_dir).unwrap();
        store
            .save_repo_integrations(&RepoIntegrationsConfig {
                github: Some(GitHubRepoBinding {
                    owner: "acme".into(),
                    repo: "demo".into(),
                    pr_per_swarm: true,
                    base_branch: Some("main".into()),
                    babysit_pr: PrBabysitMode::UntilReady,
                    babysit_max_fix_rounds: 3,
                    babysit_auto_merge: false,
                    ..Default::default()
                }),
                linear: None,
            })
            .unwrap();

        let key = PrWatcherKey::new("acme", "demo", 58).unwrap();
        seed_babysit_state(&store, &key, branch, &head_sha, &base_sha, 3);

        let jev_client = JevDecisionClient::with_endpoint(
            JevPolicy {
                enabled: false,
                ..JevPolicy::default()
            },
            Some(secret_key.to_owned()),
            jev_endpoint,
        );

        let _ = poll_pr_babysitter_once_with_jev(&hub, &reg.id, &key, &jev_client)
            .await
            .expect("poll 1");
        let st2 = poll_pr_babysitter_once_with_jev(&hub, &reg.id, &key, &jev_client)
            .await
            .expect("poll 2");

        assert_eq!(
            jev_mock.hits(),
            0,
            "disabled Jev must make zero HTTP requests"
        );
        assert_eq!(st2.fix_rounds_used, 1);
        assert_eq!(exec.recorded().len(), 1);
        assert_ne!(st2.status, PrBabysitStatus::Ready);

        // Sanity-check `start_pr_babysitter` still honors default UntilReady when no explicit Off is set.
        let started = start_pr_babysitter(&hub, &reg.id, "run-t3-sanity", branch, 58, &head_sha)
            .await
            .expect("start_pr_babysitter");
        assert!(started);

        gh_server.abort();
        jev_server.abort();
    }
}
