//! Council integrity, Slice A: acceptance tests for the blind council's guards and plumbing.
//!
//! - A1 Blinding and sandbox: a blind council member (`council-judge-*` on any restart attempt,
//!   `spec-council-*`) gets a first message with its assignment only (no run goal, no project
//!   notes path, no member notes), runs read-only with no shell on every driver (ACP, Claude
//!   Code, Codex, pi), and is offered and allowed a reduced tool list (`council_submit` +
//!   `impact_scan` for a judge, `council_submit` for a spec delegate; never `verify`,
//!   `post_message` or a `.swarm` argument). Its accepted submission answers its mentions, so
//!   the stall watchdog does not report it stuck once it parks.
//! - A2 Restart, launch guard, no override: a restart on a new `HEAD` uses the next unused judge
//!   prefix (`council-judge-r2-*`, `-r3-*`), retires the earlier judges, replaces the snapshot and
//!   refuses a retired or killed judge's submission; a restart that fails part-way changes
//!   nothing; `stage:"start"` is refused while the repository root
//!   is dirty or a live builder has unmerged or uncommitted work; `override_gate_reason` never
//!   passes a council gate that is pending, needs remediation, escalates or lacks hard gates.
//! - A3 Plumbing: `council_submit{stage:"status"}` and the `council` field of
//!   `verify{action:"status"}`; board posts that wake the next actor after Stage 1, after a trace
//!   audit that needs appeals, and after appeals or fix verification complete; typed item schemas.
//! - A4 Routing: `ModelsConfig::configured_target_for_member` resolves a `[council].judges`
//!   model to its own driver, effort and billing; reviewer model selection skips an unhealthy
//!   provider, as recorded from a provider catalog.
//! - A5 Integrity gates: P0/P1 findings need `trigger_scenario` and `root_cause`;
//!   `BaselineProven` is refused on a file the run changed; `@coordinator` may not trace-audit
//!   while an independent verifier lives; `.council-diff/` gains `DIFF_STAT.txt`, `base/`,
//!   `CHECK_RESULTS.txt` and lockfiles-last ordering, at launch and after a fix round; a fix
//!   round needs a regression test.
//!
//! Each test gathers every contract point it finds broken and fails once, listing them all.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::too_many_lines,
    reason = "acceptance tests fail loudly with the reason"
)]

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, header};
use serde_json::{Value, json};
use tempfile::TempDir;
use tower::ServiceExt;

use swarm_runner::adapters::broker::{AddWorkerParams, AddedWorker, SwarmBroker};
use swarm_runner::adapters::council::{
    materialize_blind_snapshot_with_artifacts, materialize_blind_snapshot_with_base,
};
use swarm_runner::adapters::drivers::acp::is_acp_turn_tool_allowed;
use swarm_runner::adapters::drivers::claude_cli::prepare_claude_command;
use swarm_runner::adapters::drivers::codex_cli::build_codex_exec_args;
use swarm_runner::adapters::drivers::pi_rpc::build_pi_rpc_args;
use swarm_runner::adapters::drivers::{BoxTurnFuture, TurnExecutor, TurnOutcome, TurnRequest};
use swarm_runner::adapters::hub::SwarmHub;
use swarm_runner::adapters::mcp::build_mcp_router;
use swarm_runner::adapters::supervisor::{
    is_member_read_only, prepend_parked_brief_if_any, resolve_member_turn_target,
    worker_first_message,
};
use swarm_runner::core::board::{BoardPost, MemberRecord};
use swarm_runner::core::completion::{
    CompletionGateContext, VerificationLedger, evaluate_completion_gate,
};
use swarm_runner::core::council::{
    AppealBullet, AppealDecision, AppealRuling, AppealSubmission, CouncilFinding,
    CouncilGateDecision, CouncilState, CouncilSubmitPayload, CouncilVerdict,
    DEFAULT_COUNCIL_RUBRIC_CATEGORIES, FindingSeverity, FixVerifyItem, FixVerifyStatus,
    FixVerifySubmission, JudgeSubmission, Rule5Tag, SpecReviewSubmission, TraceAuditSubmission,
    TriageDisposition, TriageEntry, allocate_council_judge_ids, check_council_judge_mcp_access,
    fix_round_has_regression_test, is_blind_council_member, is_council_judge_identity,
    is_council_lockfile_path, is_safe_council_base_rel_path,
};
use swarm_runner::core::providers::{
    Billing, CouncilConfig, CouncilJudgeSpec, DiscoveredProvider, ModelFamily, ModelsConfig,
    ProviderCatalog, ProviderId, RoleModelTarget,
};
use swarm_runner::core::reasoning::ReasoningEffort;
use swarm_runner::core::ticket::Ticket;
use swarm_runner::core::types::{
    MemberName, MemberState, ProofTier, RoleId, Seq, WorkflowMode, WorkspaceMode,
};

// ---------------------------------------------------------------------------------------------
// Fixtures
// ---------------------------------------------------------------------------------------------

const GOAL_MARKER: &str = "OWNER-GOAL-MARKER-5512: ship the ledger export";
const ADVISOR_MARKER: &str = "ADVISOR-NOTES-MARKER-8841";
const TWO_FAMILIES: [ProviderId; 2] = [ProviderId::Antigravity, ProviderId::Claude];
const J1: &str = "council-judge-1";
const J2: &str = "council-judge-2";

/// Every broken contract point of one test, reported together.
#[derive(Default)]
struct Checks(Vec<String>);

impl Checks {
    fn check(&mut self, ok: bool, what: impl Into<String>) {
        if !ok {
            self.0.push(what.into());
        }
    }

    fn has(&mut self, haystack: &str, needle: &str, what: &str) {
        self.check(
            haystack.contains(needle),
            format!("{what}: expected to find `{needle}` in:\n{haystack}"),
        );
    }

    fn lacks(&mut self, haystack: &str, needle: &str, what: &str) {
        self.check(
            !haystack.contains(needle),
            format!("{what}: must not contain `{needle}`:\n{haystack}"),
        );
    }

    fn finish(self) {
        assert!(
            self.0.is_empty(),
            "{} contract point(s) not met:\n- {}",
            self.0.len(),
            self.0.join("\n- ")
        );
    }
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .expect("spawn git");
    assert!(
        out.status.success(),
        "git {args:?} in {} failed: {}",
        dir.display(),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

fn write_f(path: &Path, body: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("mkdir parent");
    }
    fs::write(path, body).expect("write file");
}

/// A fresh repository with LF line endings on every platform; returns its first commit.
fn init_repo(dir: &Path) -> String {
    fs::create_dir_all(dir).expect("mkdir repo");
    git(dir, &["init", "-q", "-b", "main"]);
    git(dir, &["config", "core.autocrlf", "false"]);
    git(dir, &["config", "core.eol", "lf"]);
    git(dir, &["config", "user.email", "integrity@test.local"]);
    git(dir, &["config", "user.name", "Council Integrity"]);
    write_f(&dir.join("src/lib.rs"), "pub fn v() -> u32 { 1 }\n");
    write_f(&dir.join("src/old.rs"), "pub fn old() -> u32 { 7 }\n");
    write_f(&dir.join(".swarm/advisor.md"), ADVISOR_MARKER);
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-q", "-m", "base"]);
    git(dir, &["rev-parse", "HEAD"])
}

fn target(driver: &str, provider: &str, model: &str) -> RoleModelTarget {
    RoleModelTarget {
        driver: driver.to_owned(),
        provider: provider.to_owned(),
        model: model.to_owned(),
        command: Vec::new(),
        reasoning_effort: None,
        billing: None,
        fallbacks: Vec::new(),
    }
}

/// Reviewer on Claude, everything else on Antigravity: two model families for a 2-judge panel.
fn two_family_models() -> ModelsConfig {
    let mut roles = BTreeMap::new();
    roles.insert("reviewer".to_owned(), target("claude", "claude", "opus"));
    ModelsConfig {
        defaults: target("acp", "antigravity", "carbon"),
        roles,
        ..ModelsConfig::default()
    }
}

fn member(name: &str) -> MemberName {
    MemberName::parse_any(name).expect("valid member name")
}

fn worker(
    name: &str,
    role: RoleId,
    workspace: WorkspaceMode,
    model: Option<&str>,
) -> AddWorkerParams {
    AddWorkerParams {
        name: name.to_owned(),
        role,
        brief: format!("ASSIGNMENT-FOR-{name}"),
        model: model.map(ToOwned::to_owned),
        workspace,
        channels: vec!["main".to_owned()],
        fork: None,
        owned_paths: Vec::new(),
    }
}

/// A read-only turn of member `name` in `dir`, as the supervisor or the Hub builds it.
fn read_only_turn(dir: &Path, role: RoleId, name: &str) -> TurnRequest {
    TurnRequest {
        member: member(name),
        role,
        driver: "claude".to_owned(),
        model: "opus".to_owned(),
        acp_command: Vec::new(),
        billing: None,
        cwd: dir.to_path_buf(),
        run_dir: dir.join("run"),
        system_prompt: String::new(),
        user_message: "next".to_owned(),
        attachments: Vec::new(),
        mcp_url: "http://127.0.0.1:9/mcp".to_owned(),
        mcp_token: "token".to_owned(),
        resume_session_id: None,
        fork_session: false,
        read_only: true,
        keep_warm: false,
        reasoning_effort: None,
        activity_tx: None,
    }
}

/// A live run: a repository, its broker, one builder in its own worktree and one reviewer.
struct Run {
    _tmp: TempDir,
    repo: PathBuf,
    broker: Arc<SwarmBroker>,
    coord_token: String,
    coord: MemberName,
    builder: MemberName,
    reviewer: MemberName,
    base_sha: String,
    slug: String,
}

impl Run {
    fn open(label: &str) -> Self {
        Self::open_with(label, two_family_models())
    }

    fn open_with(label: &str, models: ModelsConfig) -> Self {
        let tmp = TempDir::new().expect("tempdir");
        let repo = tmp.path().join("repo");
        let base_sha = init_repo(&repo);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.subsec_nanos());
        let slug = format!("integrity-{label}-{}-{nanos}", std::process::id());
        let (broker, coord_token) =
            SwarmBroker::open_with_models_config(repo.clone(), tmp.path().join(&slug), models)
                .expect("open broker");
        broker.set_proof_tier(ProofTier::Fast).expect("fast tier");
        let coord = MemberName::coordinator();
        let builder = broker
            .add_worker(
                &coord,
                worker("bob-builder", RoleId::Builder, WorkspaceMode::Share, None),
            )
            .expect("add builder")
            .name;
        let reviewer = broker
            .add_worker(
                &coord,
                worker(
                    "rita-reviewer",
                    RoleId::Reviewer,
                    WorkspaceMode::Inherit,
                    None,
                ),
            )
            .expect("add reviewer")
            .name;
        Self {
            _tmp: tmp,
            repo,
            broker: Arc::new(broker),
            coord_token,
            coord,
            builder,
            reviewer,
            base_sha,
            slug,
        }
    }

    fn builder_worktree(&self) -> PathBuf {
        self.broker
            .member_workspace_path(&self.builder)
            .expect("builder worktree")
    }

    /// Commits `files` in the builder's worktree without merging; returns the commit.
    fn builder_commit(&self, files: &[(&str, &str)], msg: &str) -> String {
        let wt = self.builder_worktree();
        for (rel, body) in files {
            write_f(&wt.join(rel), body);
        }
        git(&wt, &["add", "-A"]);
        git(&wt, &["commit", "-q", "-m", msg]);
        git(&wt, &["rev-parse", "HEAD"])
    }

    /// Lands `files` through the builder: commit, the reviewer's approval (which merges), the
    /// whole-run approval and a full check at the new `HEAD`, which is returned.
    fn land(&self, files: &[(&str, &str)], msg: &str) -> String {
        self.builder_commit(files, msg);
        self.broker
            .record_qa_signoff(
                &self.reviewer,
                Some(&self.builder),
                true,
                msg,
                "",
                Vec::new(),
            )
            .expect("builder sign-off and merge");
        self.broker
            .record_qa_signoff(&self.reviewer, None, true, msg, "", Vec::new())
            .expect("whole-run sign-off");
        self.broker
            .run_checks(&self.coord, None, true, None)
            .expect("full check");
        self.head()
    }

    fn head(&self) -> String {
        self.broker.current_head_sha().expect("HEAD")
    }

    /// `git status` lines of the repository root, without `.swarm`.
    fn root_dirt(&self) -> Vec<String> {
        git(&self.repo, &["status", "--porcelain"])
            .lines()
            .filter(|l| !l.contains(".swarm"))
            .map(ToOwned::to_owned)
            .collect()
    }

    fn launch(&self) -> Result<Value, String> {
        self.broker
            .launch_blind_council(&self.coord, Some(&TWO_FAMILIES), Some(true))
            .map_err(|e| e.to_string())
    }

    fn submit(&self, actor: &str, payload: CouncilSubmitPayload) -> Result<Value, String> {
        self.broker
            .submit_council(&member(actor), payload)
            .map_err(|e| e.to_string())
    }

    fn state(&self) -> Option<CouncilState> {
        self.broker.get_council_state().expect("council state")
    }

    fn record(&self, name: &str) -> Option<MemberRecord> {
        self.broker
            .list_members()
            .expect("members")
            .into_iter()
            .find(|m| m.name.as_str() == name)
    }

    fn members(&self) -> Vec<MemberRecord> {
        self.broker.list_members().expect("members")
    }

    fn token(&self, name: &str) -> String {
        self.broker
            .list_members_with_tokens()
            .expect("members with tokens")
            .into_iter()
            .find(|(m, _)| m.name.as_str() == name)
            .map_or_else(|| format!("no-such-member-{name}"), |(_, token)| token)
    }

    /// Every `#main` post, read as a non-member so no cursor moves.
    fn posts(&self) -> Vec<BoardPost> {
        self.broker
            .read_board(
                &member("integrity-observer"),
                Seq::ZERO,
                Some("main"),
                10_000,
            )
            .expect("read board")
    }

    fn last_seq(&self) -> Seq {
        self.posts().last().map_or(Seq::ZERO, |p| p.seq)
    }

    fn posts_after(&self, since: Seq) -> Vec<BoardPost> {
        self.posts().into_iter().filter(|p| p.seq > since).collect()
    }

    /// Posts after `since` that wake `name` (see `MemberRecord::is_addressed_by`).
    fn wakeups_for(&self, name: &str, since: Seq) -> Vec<BoardPost> {
        let Some(rec) = self.record(name) else {
            return Vec::new();
        };
        self.posts_after(since)
            .into_iter()
            .filter(|p| rec.is_addressed_by(p))
            .collect()
    }

    /// Names of every member `post` wakes.
    fn woken_by(&self, post: &BoardPost) -> Vec<String> {
        self.members()
            .iter()
            .filter(|m| m.is_addressed_by(post))
            .map(|m| m.name.as_str().to_owned())
            .collect()
    }

    /// A first-message input for a member that exists in the run, or a made-up one.
    fn added(&self, name: &str) -> AddedWorker {
        let rec = self.record(name);
        AddedWorker {
            name: member(name),
            role: rec.as_ref().map_or(RoleId::Reviewer, |r| r.role),
            brief: format!("ASSIGNMENT-FOR-{name}"),
            model: rec
                .as_ref()
                .map_or_else(|| "opus".to_owned(), |r| r.model.clone()),
            workspace_path: rec.map_or_else(
                || self.repo.to_string_lossy().into_owned(),
                |r| r.workspace_path,
            ),
            auth_token: String::new(),
            brief_seq: Seq(1),
            fork_from: None,
            start_parked: false,
        }
    }
}

impl Drop for Run {
    fn drop(&mut self) {
        self.broker.cleanup_blind_council_snapshot();
        self.broker.cleanup_spec_council_snapshots();
        // A failed restart can leave an earlier snapshot behind; remove every one this run made.
        let root = std::env::temp_dir().join("swarm-runner-council-snapshots");
        if let Ok(entries) = fs::read_dir(root) {
            for entry in entries.flatten() {
                if entry.file_name().to_string_lossy().starts_with(&self.slug) {
                    let _ = fs::remove_dir_all(entry.path());
                }
            }
        }
    }
}

fn scores(deduction: u32) -> BTreeMap<String, u32> {
    let mut out = BTreeMap::new();
    let mut rem = deduction;
    for (name, max) in DEFAULT_COUNCIL_RUBRIC_CATEGORIES {
        let d = rem.min(max);
        rem -= d;
        out.insert(name.to_owned(), max - d);
    }
    out
}

/// A complete finding: P0/P1 carry the trigger scenario and root cause Slice A requires.
fn finding(id: &str, severity: FindingSeverity, file: &str) -> CouncilFinding {
    CouncilFinding {
        id: id.to_owned(),
        severity,
        file: file.to_owned(),
        line: Some(1),
        mechanism: format!("mechanism of {id}"),
        trigger_scenario: Some(format!("call v() as {id} describes")),
        root_cause: Some(format!("{id}: the constant is wrong")),
        suggested_fix: None,
        rule5_tag: Rule5Tag::None,
    }
}

fn judge_sub(judge_id: &str, findings: Vec<CouncilFinding>) -> JudgeSubmission {
    let blocking = findings.iter().any(|f| f.severity != FindingSeverity::P2);
    JudgeSubmission {
        judge_id: judge_id.to_owned(),
        family: if judge_id.ends_with('1') {
            ModelFamily::Google
        } else {
            ModelFamily::Anthropic
        },
        verdict: if blocking {
            CouncilVerdict::Rework
        } else {
            CouncilVerdict::Ship
        },
        category_scores: scores(if blocking { 15 } else { 3 }),
        findings,
        strengths: vec!["Clean".to_owned()],
        weaknesses: Vec::new(),
    }
}

fn judge(judge_id: &str, findings: Vec<CouncilFinding>) -> CouncilSubmitPayload {
    CouncilSubmitPayload::Judge(judge_sub(judge_id, findings))
}

fn triage(
    finding_id: &str,
    judge_id: &str,
    disposition: TriageDisposition,
    appeal_bullets: Vec<AppealBullet>,
) -> TriageEntry {
    TriageEntry {
        finding_id: finding_id.to_owned(),
        judge_id: judge_id.to_owned(),
        severity: FindingSeverity::P1,
        disposition,
        rationale: format!("AUDITOR-ONLY-NOTE-9912 for {finding_id}: see the board thread"),
        appeal_bullets,
    }
}

fn audit(entries: Vec<TriageEntry>) -> CouncilSubmitPayload {
    CouncilSubmitPayload::TraceAudit(TraceAuditSubmission { entries })
}

fn bullet(tag: &str, line: u32) -> AppealBullet {
    AppealBullet {
        file: format!("src/{tag}_evidence.rs"),
        line: Some(line),
        citation: format!("CITATION-{tag}-7731"),
        rationale: format!("RATIONALE-{tag}-4406 the value is checked earlier"),
    }
}

fn appeal(judge_id: &str, finding_id: &str, ruling: AppealRuling) -> CouncilSubmitPayload {
    CouncilSubmitPayload::Appeal(AppealSubmission {
        judge_id: judge_id.to_owned(),
        decisions: vec![AppealDecision {
            finding_id: finding_id.to_owned(),
            ruling,
            rationale: "ruling rationale".to_owned(),
            score_delta: 0,
        }],
        adjusted_total_score: None,
    })
}

fn fix_verify(judge_id: &str, finding_id: &str, status: FixVerifyStatus) -> CouncilSubmitPayload {
    CouncilSubmitPayload::FixVerify(FixVerifySubmission {
        judge_id: judge_id.to_owned(),
        fix_round: 1,
        items: vec![FixVerifyItem {
            finding_id: finding_id.to_owned(),
            status,
            note: "checked".to_owned(),
        }],
    })
}

async fn mcp(router: &axum::Router, token: &str, method: &str, params: Value) -> Value {
    let body = json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params });
    let req = Request::builder()
        .method("POST")
        .uri("/mcp")
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(serde_json::to_vec(&body).expect("json body")))
        .expect("build request");
    let resp = router.clone().oneshot(req).await.expect("oneshot");
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .expect("read body");
    serde_json::from_slice(&bytes).unwrap_or(Value::Null)
}

async fn call(router: &axum::Router, token: &str, tool: &str, args: Value) -> Value {
    mcp(
        router,
        token,
        "tools/call",
        json!({ "name": tool, "arguments": args }),
    )
    .await
}

/// `true` unless the call returned a tool result that is not an error.
fn is_error(resp: &Value) -> bool {
    resp.pointer("/result/isError").and_then(Value::as_bool) != Some(false)
}

fn tool_text(resp: &Value) -> String {
    resp.pointer("/result/content/0/text")
        .and_then(Value::as_str)
        .map_or_else(|| resp.to_string(), ToOwned::to_owned)
}

/// The tool's JSON payload, or `Null` for an error or unparsable result.
fn tool_json(resp: &Value) -> Value {
    if is_error(resp) {
        return Value::Null;
    }
    serde_json::from_str(&tool_text(resp)).unwrap_or(Value::Null)
}

async fn tool_names(router: &axum::Router, token: &str) -> Vec<String> {
    let resp = mcp(router, token, "tools/list", json!({})).await;
    let mut names: Vec<String> = resp
        .pointer("/result/tools")
        .and_then(Value::as_array)
        .map(|tools| {
            tools
                .iter()
                .filter_map(|t| t["name"].as_str().map(ToOwned::to_owned))
                .collect()
        })
        .unwrap_or_default();
    names.sort();
    names
}

fn strings(value: &Value) -> Vec<String> {
    value
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(|v| v.as_str().map(ToOwned::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

// ---------------------------------------------------------------------------------------------
// A1. Blinding and read-only sandbox
// ---------------------------------------------------------------------------------------------

#[test]
fn a1_blind_members_get_no_goal_project_notes_or_member_notes() {
    let run = Run::open("a1-first-message");
    run.broker.set_goal(GOAL_MARKER).expect("set goal");
    let notes_path = run
        .broker
        .write_notes(&run.reviewer, "REVIEWER-NOTES-MARKER-3307")
        .expect("write notes");
    let notes_path = notes_path.to_string_lossy().into_owned();
    let mut c = Checks::default();

    for (name, blind) in [
        (J1, true),
        ("council-judge-r2-1", true),
        ("council-judge-r3-2", true),
        ("spec-council-1", true),
        ("spec-council-12", true),
        ("rita-reviewer", false),
        ("bob-builder", false),
        ("coordinator", false),
        ("council-watcher", false),
    ] {
        c.check(
            is_blind_council_member(name) == blind,
            format!("is_blind_council_member({name:?}) must be {blind}"),
        );
    }

    // A member launched with its first turn (`worker_first_message`).
    for name in [J1, "council-judge-r2-1", "spec-council-1"] {
        let msg = worker_first_message(&run.broker, &run.added(name));
        let what = format!("first message of blind `{name}`");
        c.has(&msg, &format!("ASSIGNMENT-FOR-{name}"), &what);
        c.lacks(&msg, GOAL_MARKER, &what);
        c.lacks(&msg, "advisor.md", &what);
        c.lacks(&msg, &notes_path, &what);
        c.lacks(&msg, "Notes from other members", &what);
    }

    // A member added parked, on its first wake-up (`prepend_parked_brief_if_any`).
    for name in [J2, "spec-council-2"] {
        run.broker
            .add_worker_on_ticket_with_options(
                &run.coord,
                worker(name, RoleId::Reviewer, WorkspaceMode::Inherit, Some("opus")),
                None,
                true,
            )
            .expect("add parked blind member");
        let msg = prepend_parked_brief_if_any(&run.broker, &member(name), "WAKE-DELTA".to_owned());
        let what = format!("first wake-up of parked blind `{name}`");
        c.has(&msg, &format!("ASSIGNMENT-FOR-{name}"), &what);
        c.has(&msg, "WAKE-DELTA", &what);
        c.lacks(&msg, GOAL_MARKER, &what);
        c.lacks(&msg, "advisor.md", &what);
        c.lacks(&msg, &notes_path, &what);
    }

    // An ordinary reviewer still gets all three, on both paths.
    let msg = worker_first_message(&run.broker, &run.added("rita-reviewer"));
    c.has(&msg, GOAL_MARKER, "reviewer first message");
    c.has(&msg, "advisor.md", "reviewer first message");
    c.has(&msg, &notes_path, "reviewer first message");
    run.broker
        .add_worker_on_ticket_with_options(
            &run.coord,
            worker(
                "paula-reviewer",
                RoleId::Reviewer,
                WorkspaceMode::Inherit,
                Some("opus"),
            ),
            None,
            true,
        )
        .expect("add parked reviewer");
    let msg = prepend_parked_brief_if_any(
        &run.broker,
        &member("paula-reviewer"),
        "WAKE-DELTA".to_owned(),
    );
    c.has(&msg, GOAL_MARKER, "parked reviewer first wake-up");
    c.has(&msg, "advisor.md", "parked reviewer first wake-up");
    c.has(&msg, &notes_path, "parked reviewer first wake-up");
    c.finish();
}

#[test]
fn a1_blind_members_run_in_a_read_only_sandbox() {
    let mut c = Checks::default();
    for (role, name, read_only) in [
        (RoleId::Reviewer, J1, true),
        (RoleId::Reviewer, "council-judge-r2-2", true),
        (RoleId::Reviewer, "council-judge-r3-1", true),
        (RoleId::Reviewer, "spec-council-1", true),
        (RoleId::Scout, "scout-1", true),
        (RoleId::Reviewer, "reviewer", false),
        (RoleId::Reviewer, "rita-reviewer", false),
        (RoleId::Builder, "builder", false),
        (RoleId::Qa, "qa", false),
    ] {
        c.check(
            is_member_read_only(role, &member(name)) == read_only,
            format!("is_member_read_only({role:?}, {name:?}) must be {read_only}"),
        );
    }

    // What each driver does with a blind member's read-only turn: no shell and no edits, while
    // reads, searches and its own swarm tools still run.
    let tmp = TempDir::new().expect("tempdir");
    let dir = tmp.path();
    let args_with = |args: &[String], flag: &str, value: &str| {
        args.windows(2).any(|w| w[0] == flag && w[1] == value)
    };
    let has_flag = |args: &[String], flag: &str| args.iter().any(|a| a == flag);
    let claude_args = |req: &TurnRequest| -> Vec<String> {
        prepare_claude_command(req, &dir.join("mcp.json"), &dir.join("hub"), false)
            .expect("prepare claude command")
            .command
            .as_std()
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect()
    };
    let submit_title = "Run mcp_swarm_council_submit";
    let scan_title = "Run mcp_swarm_impact_scan";
    let scout = read_only_turn(dir, RoleId::Scout, "scout-1");
    assert!(
        is_acp_turn_tool_allowed(&scout, Some("other"), Some(submit_title))
            && is_acp_turn_tool_allowed(&scout, None, Some(scan_title))
            && !is_acp_turn_tool_allowed(&scout, Some("execute"), Some("ls")),
        "fixture: a scout's turn allows swarm tool titles and no shell"
    );

    for (name, is_judge) in [
        (J1, true),
        ("council-judge-r2-1", true),
        ("spec-council-1", false),
    ] {
        let req = read_only_turn(dir, RoleId::Reviewer, name);
        let mut allowed = vec![
            (Some("other"), submit_title),
            (None, submit_title),
            (Some("execute"), "MCP Tool council_submit"),
            (Some("read"), "Read src/lib.rs"),
            (Some("search"), "Search for `fn v`"),
        ];
        if is_judge {
            allowed.push((Some("other"), scan_title));
            allowed.push((None, scan_title));
            allowed.push((Some("execute"), "MCP Tool impact_scan"));
        }
        for (kind, title) in allowed {
            c.check(
                is_acp_turn_tool_allowed(&req, kind, Some(title)),
                format!("ACP: blind `{name}` must be allowed {kind:?} `{title}`"),
            );
        }
        for (kind, title) in [
            ("execute", "ls"),
            ("execute", "cat run.db"),
            ("execute", "git status"),
            ("execute", "MCP Tool ls"),
            ("execute", "council_submit"),
            ("edit", "Edit src/lib.rs"),
        ] {
            c.check(
                !is_acp_turn_tool_allowed(&req, Some(kind), Some(title)),
                format!("ACP: blind `{name}` must be denied {kind} `{title}`"),
            );
        }

        let claude = claude_args(&req);
        c.check(
            args_with(&claude, "--tools", "Read,Glob,Grep"),
            format!(
                "Claude Code: blind `{name}` must get `--tools Read,Glob,Grep` (no Bash), got {claude:?}"
            ),
        );
        let codex = build_codex_exec_args(&req, None);
        c.check(
            args_with(&codex, "--sandbox", "read-only"),
            format!("Codex: blind `{name}` must get `--sandbox read-only`, got {codex:?}"),
        );
        let pi = build_pi_rpc_args(&req, None);
        c.check(
            args_with(&pi, "--tools", "read,grep,find,ls") && has_flag(&pi, "--no-extensions"),
            format!(
                "pi: blind `{name}` must get `--tools read,grep,find,ls` and `--no-extensions`, got {pi:?}"
            ),
        );
    }

    // The Advisor's read-only turn keeps its shell for read-only commands on every driver.
    let advisor = read_only_turn(dir, RoleId::Coordinator, "advisor");
    c.check(
        is_acp_turn_tool_allowed(&advisor, Some("execute"), Some("git status"))
            && !is_acp_turn_tool_allowed(&advisor, Some("edit"), Some("Edit src/lib.rs")),
        "ACP: the Advisor must keep `git status` and stay denied edits",
    );
    let claude = claude_args(&advisor);
    c.check(
        !has_flag(&claude, "--tools") && has_flag(&claude, "--disallowedTools"),
        format!("Claude Code: the Advisor must keep its shell (no `--tools`), got {claude:?}"),
    );
    let pi = build_pi_rpc_args(&advisor, None);
    c.check(
        !has_flag(&pi, "--no-extensions"),
        format!("pi: the Advisor must not get `--no-extensions`, got {pi:?}"),
    );
    c.finish();
}

#[tokio::test]
async fn a1_tools_list_is_reduced_for_blind_members() {
    let run = Run::open("a1-tools");
    for name in [J1, "council-judge-r2-1", "spec-council-1"] {
        run.broker
            .add_worker(
                &run.coord,
                worker(name, RoleId::Reviewer, WorkspaceMode::Inherit, Some("opus")),
            )
            .expect("add blind member");
    }
    let router = build_mcp_router(Arc::clone(&run.broker));
    let mut c = Checks::default();

    for judge in [J1, "council-judge-r2-1"] {
        let names = tool_names(&router, &run.token(judge)).await;
        c.check(
            names == ["council_submit", "impact_scan"],
            format!(
                "`{judge}` tools/list must be exactly council_submit + impact_scan, got {names:?}"
            ),
        );
    }
    let names = tool_names(&router, &run.token("spec-council-1")).await;
    c.check(
        names == ["council_submit"],
        format!("`spec-council-1` tools/list must be exactly council_submit, got {names:?}"),
    );

    let names = tool_names(&router, &run.token("rita-reviewer")).await;
    for tool in [
        "post_message",
        "read_board",
        "pdd",
        "verify",
        "run_check",
        "impact_scan",
        "council_submit",
        "write_notes",
    ] {
        c.check(
            names.iter().any(|n| n == tool),
            format!("an ordinary reviewer must still be offered `{tool}`, got {names:?}"),
        );
    }

    // tools/call follows the same allowlist: nothing but council_submit and impact_scan, and no
    // `.swarm` argument in either.
    let swarm_path_submission = |judge_id: &str| {
        let mut payload = serde_json::to_value(judge_sub(
            judge_id,
            vec![finding("f-swarm", FindingSeverity::P2, ".swarm/advisor.md")],
        ))
        .expect("judge json");
        payload["stage"] = json!("judge");
        payload
    };
    for judge_id in [J1, "council-judge-r2-1"] {
        for (tool, args) in [
            ("verify", json!({ "action": "status" })),
            ("post_message", json!({ "text": "hi" })),
            ("council_submit", swarm_path_submission(judge_id)),
        ] {
            c.check(
                check_council_judge_mcp_access(judge_id, tool, &args).is_err(),
                format!("check_council_judge_mcp_access must refuse `{judge_id}` `{tool}` {args}"),
            );
        }
        for (tool, args) in [
            (
                "council_submit",
                json!({ "stage": "judge", "judge_id": judge_id, "findings": [] }),
            ),
            ("impact_scan", json!({ "targets": ["src/lib.rs"] })),
        ] {
            c.check(
                check_council_judge_mcp_access(judge_id, tool, &args).is_ok(),
                format!("check_council_judge_mcp_access must allow `{judge_id}` `{tool}` {args}"),
            );
        }
    }
    let token = run.token(J1);
    let since = run.last_seq();
    let resp = call(&router, &token, "verify", json!({ "action": "status" })).await;
    c.check(
        is_error(&resp),
        format!("`{J1}` must be refused verify{{action:\"status\"}}: {resp}"),
    );
    let resp = call(&router, &token, "post_message", json!({ "text": "hi" })).await;
    c.check(
        is_error(&resp)
            && !run
                .posts_after(since)
                .iter()
                .any(|p| p.sender.as_str() == J1),
        format!("`{J1}` must be refused post_message and post nothing: {resp}"),
    );
    let resp = call(&router, &token, "council_submit", swarm_path_submission(J1)).await;
    c.check(
        is_error(&resp) && tool_text(&resp).contains(".swarm"),
        format!(
            "`{J1}` must be refused a council_submit that references `.swarm/advisor.md`, with an \
             error naming `.swarm`: {resp}"
        ),
    );
    drop(run);

    // A blind member cannot post, so its accepted submission answers its brief: once it parks,
    // the stall watchdog must not report it stuck.
    let run = Run::open("a1-parked");
    run.broker
        .set_proof_tier(ProofTier::Standard)
        .expect("standard tier");
    let author = run
        .broker
        .add_worker(
            &run.coord,
            worker(
                "sam-author",
                RoleId::SpecAuthor,
                WorkspaceMode::Inherit,
                None,
            ),
        )
        .expect("add spec author");
    run.broker
        .submit_pdd_spec(
            &author.name,
            "pdd_integrity_spec".to_owned(),
            vec!["INV-1".to_owned()],
            vec!["tests/t1.rs".to_owned()],
            Some(ProofTier::Standard),
            Some("cargo test --test t1".to_owned()),
            Some("cargo test --test t1 --no-run".to_owned()),
        )
        .expect("submit spec");
    let spec_started = run
        .broker
        .launch_spec_council(&run.coord, "pdd_integrity_spec", None, Some(&TWO_FAMILIES))
        .expect("launch spec council");
    assert_eq!(
        spec_started["status"], "started",
        "fixture: spec council started"
    );
    run.launch().expect("launch council");
    let blind = [J1, J2, "spec-council-1", "spec-council-2"];
    let park = |names: &[&str]| {
        for name in names {
            run.broker
                .set_member_state(&member(name), MemberState::Waiting, None)
                .expect("park member");
        }
    };
    let stuck = || -> Vec<String> {
        run.broker
            .stall_report_with_window(std::time::Duration::ZERO)
            .expect("stall report")
            .stuck
            .into_iter()
            .map(|s| s.target.as_str().to_owned())
            .collect()
    };
    park(&blind);
    let before = stuck();
    assert!(
        blind.iter().all(|name| before.iter().any(|s| s == name)),
        "fixture: a blind member parked before it submits owes an answer to its brief: {before:?}"
    );

    run.submit(J1, judge(J1, Vec::new())).expect("stage 1");
    run.broker
        .submit_spec_council_review(
            &member("spec-council-1"),
            SpecReviewSubmission {
                spec_id: "pdd_integrity_spec".to_owned(),
                delegate_id: "spec-council-1".to_owned(),
                score_out_of_10: 9,
                findings: Vec::new(),
            },
        )
        .expect("spec review");
    park(&[J1, "spec-council-1"]);
    let after = stuck();
    for name in [J1, "spec-council-1"] {
        c.check(
            run.record(name)
                .is_some_and(|m| m.state == MemberState::Waiting),
            format!("fixture: `{name}` is parked (waiting)"),
        );
        c.check(
            !after.iter().any(|s| s == name),
            format!(
                "`{name}` submitted and parked: the stall report must not list it as stuck, got {after:?}"
            ),
        );
    }
    for name in [J2, "spec-council-2"] {
        c.check(
            after.iter().any(|s| s == name),
            format!("`{name}` has not submitted: it must still be reported stuck, got {after:?}"),
        );
    }
    // A later post that addresses the judge is unanswered until its next submission.
    run.broker
        .post_message(
            &run.coord,
            Some("main"),
            &format!("@{J1} one of your findings is appealed"),
        )
        .expect("post to judge");
    assert!(
        run.posts()
            .last()
            .is_some_and(|post| { run.record(J1).is_some_and(|rec| rec.is_addressed_by(post)) }),
        "fixture: the coordinator's post addresses the judge"
    );
    let later = stuck();
    c.check(
        later.iter().any(|s| s == J1),
        format!(
            "`{J1}` addressed after its submission must be reported stuck again, got {later:?}"
        ),
    );
    c.finish();
}

// ---------------------------------------------------------------------------------------------
// A2. Restart on a new HEAD, premature-launch guard, no override of council gates
// ---------------------------------------------------------------------------------------------

#[test]
fn a2_judge_names_use_the_first_unused_attempt_prefix() {
    let names = |existing: &[&str], count: usize| {
        let existing: Vec<String> = existing.iter().map(|s| (*s).to_owned()).collect();
        allocate_council_judge_ids(&existing, count)
    };
    let mut c = Checks::default();
    c.check(
        names(&["coordinator", "rita-reviewer", "spec-council-1"], 2) == [J1, J2],
        "attempt 1 must be council-judge-1..N when no judge was ever added",
    );
    c.check(
        names(&["coordinator", J1, J2], 2) == ["council-judge-r2-1", "council-judge-r2-2"],
        format!(
            "attempt 2 must be council-judge-r2-1..N, got {:?}",
            names(&["coordinator", J1, J2], 2)
        ),
    );
    c.check(
        names(&[J1], 1) == ["council-judge-r2-1"],
        "one earlier judge is enough to take the attempt 1 prefix",
    );
    c.check(
        names(&[J1, J2, "council-judge-r2-1", "council-judge-r2-2"], 2)
            == ["council-judge-r3-1", "council-judge-r3-2"],
        format!(
            "attempt 3 must be council-judge-r3-1..N, got {:?}",
            names(&[J1, J2, "council-judge-r2-1", "council-judge-r2-2"], 2)
        ),
    );
    for existing in [
        vec![],
        vec![J1, J2],
        vec![J1, J2, "council-judge-r2-1"],
        vec![
            J1,
            "council-judge-r2-1",
            "council-judge-r3-1",
            "council-judge-r4-2",
        ],
    ] {
        let got = names(&existing, 2);
        c.check(
            got.len() == 2 && got[0] != got[1],
            format!("2 distinct names expected after {existing:?}, got {got:?}"),
        );
        for name in &got {
            c.check(
                !existing.contains(&name.as_str()),
                format!("`{name}` collides with a member in {existing:?}"),
            );
            c.check(
                is_council_judge_identity(name) && is_blind_council_member(name),
                format!("`{name}` must be recognized as a blind council judge"),
            );
        }
    }
    c.finish();
}

#[tokio::test]
async fn a2_restart_on_new_head_spawns_fresh_judges_and_retires_the_old() {
    let run = Run::open("a2-restart");
    run.broker.set_goal(GOAL_MARKER).expect("set goal");
    let head1 = run.land(&[("src/lib.rs", "pub fn v() -> u32 { 2 }\n")], "v2");
    let first = run.launch().expect("first launch at HEAD_1");
    let snap1 = PathBuf::from(first["snapshot_path"].as_str().expect("snapshot_path"));
    assert!(snap1.is_dir(), "fixture: first snapshot exists");
    assert_eq!(
        run.broker.member_workspace_path(&member(J1)).ok(),
        Some(snap1.clone()),
        "fixture: a judge works in the snapshot"
    );
    let mut c = Checks::default();

    let mut prev_snap = snap1;
    let mut prev_judges = vec![J1.to_owned(), J2.to_owned()];
    let mut prev_head = head1;
    for (attempt, body) in [
        (2_u32, "pub fn v() -> u32 { 3 }\n"),
        (3, "pub fn v() -> u32 { 4 }\n"),
    ] {
        let head = run.land(&[("src/lib.rs", body)], &format!("v{}", attempt + 1));
        let before = run.state();
        let restarted = match run.launch() {
            Ok(v) => v,
            Err(err) => {
                c.check(
                    false,
                    format!("restart {attempt} on a new HEAD must succeed, got error: {err}"),
                );
                c.check(
                    run.state() == before,
                    format!(
                        "a failed restart must leave the earlier council state untouched; it was \
                         replaced by {:?}",
                        run.state()
                    ),
                );
                break;
            }
        };
        let judges = vec![
            format!("council-judge-r{attempt}-1"),
            format!("council-judge-r{attempt}-2"),
        ];
        let spawned: Vec<String> = restarted["judges"]
            .as_array()
            .map(|js| {
                js.iter()
                    .filter_map(|j| j["judge_id"].as_str().map(ToOwned::to_owned))
                    .collect()
            })
            .unwrap_or_default();
        c.check(
            spawned == judges,
            format!("restart {attempt} must spawn {judges:?}, got {spawned:?}"),
        );
        let state = run.state();
        c.check(
            state.as_ref().is_some_and(|s| {
                s.head_sha == head && s.expected_judges == judges && s.judge_submissions.is_empty()
            }),
            format!("restart {attempt}: council state must be fresh on {head} with {judges:?}: {state:?}"),
        );
        for name in state.iter().flat_map(|s| s.expected_judges.iter()) {
            c.check(
                run.record(name)
                    .is_some_and(|m| m.state != MemberState::Killed),
                format!("expected judge `{name}` must be a live member of the run"),
            );
        }
        for old in &prev_judges {
            c.check(
                run.record(old)
                    .is_some_and(|m| m.state == MemberState::Killed),
                format!("restart {attempt} must retire `{old}` (state killed)"),
            );
        }

        let snap = PathBuf::from(restarted["snapshot_path"].as_str().unwrap_or_default());
        c.check(
            snap.is_dir()
                && !snap.join(".swarm").exists()
                && fs::read_to_string(snap.join("src/lib.rs")).ok().as_deref() == Some(body),
            format!("restart {attempt}: new snapshot must hold HEAD's files without .swarm"),
        );
        c.check(
            snap != prev_snap && !prev_snap.exists(),
            format!(
                "restart {attempt}: the earlier snapshot {} must be removed",
                prev_snap.display()
            ),
        );
        for name in &judges {
            c.check(
                run.broker.member_workspace_path(&member(name)).ok() == Some(snap.clone()),
                format!("`{name}` must work in the new snapshot"),
            );
        }

        // A retired judge can no longer submit.
        let retired = &prev_judges[0];
        let late = run.submit(retired, judge(retired, Vec::new()));
        c.check(
            late.is_err() && run.state().is_some_and(|s| s.judge_submissions.is_empty()),
            format!("a submission from retired `{retired}` must be refused, got {late:?}"),
        );

        // The new judges are as blind, read-only and tool-limited as the first ones.
        let router = build_mcp_router(Arc::clone(&run.broker));
        for name in &judges {
            c.check(
                is_member_read_only(RoleId::Reviewer, &member(name)),
                format!("`{name}` must run read-only"),
            );
            let msg = worker_first_message(&run.broker, &run.added(name));
            c.lacks(&msg, GOAL_MARKER, &format!("first message of `{name}`"));
            c.lacks(&msg, "advisor.md", &format!("first message of `{name}`"));
            let tools = tool_names(&router, &run.token(name)).await;
            c.check(
                tools == ["council_submit", "impact_scan"],
                format!("`{name}` tools/list must be council_submit + impact_scan, got {tools:?}"),
            );
            let read = call(&router, &run.token(name), "read_board", json!({})).await;
            c.check(
                is_error(&read),
                format!("`{name}` must be refused read_board: {read}"),
            );
        }

        // The new panel can complete on this HEAD.
        for name in &judges {
            let res = run.submit(name, judge(name, Vec::new()));
            c.check(
                res.is_ok(),
                format!("`{name}` Stage 1 must be accepted: {res:?}"),
            );
        }
        let audited = run.submit("rita-reviewer", audit(Vec::new()));
        c.check(
            audited.is_ok(),
            format!("trace audit on attempt {attempt} must be accepted: {audited:?}"),
        );
        let gate = run.broker.evaluate_completion_gate(None).expect("gate");
        c.check(
            gate.passed,
            format!(
                "completion gate must pass on HEAD of attempt {attempt}: {:?}",
                gate.blockers
            ),
        );

        prev_snap = snap;
        prev_judges = judges;
        prev_head = head;
    }
    let on_attempt_3 =
        run.state().is_some_and(|s| s.head_sha == prev_head) && prev_judges[0].contains("-r3-");
    c.check(
        on_attempt_3,
        "the run must end on the third attempt's council",
    );

    // A restart that fails part-way changes nothing. Adding the second judge of attempt 4 fails
    // in the store, after the first one was added.
    if on_attempt_3 {
        let head4 = run.land(&[("src/lib.rs", "pub fn v() -> u32 { 5 }\n")], "v5");
        let before3 = run.state();
        let db =
            rusqlite::Connection::open(run.broker.run_dir().join("run.db")).expect("open run.db");
        db.execute_batch(
            "CREATE TRIGGER fail_r4_2 BEFORE INSERT ON members \
             WHEN NEW.name = 'council-judge-r4-2' \
             BEGIN SELECT RAISE(ABORT, 'mid-loop failure'); END;",
        )
        .expect("install failing trigger");
        let failed = run.launch();
        db.execute_batch("DROP TRIGGER IF EXISTS fail_r4_2;")
            .expect("drop failing trigger");
        drop(db);

        c.check(
            failed.is_err(),
            format!("a restart whose second judge cannot be added must fail, got {failed:?}"),
        );
        c.check(
            run.state() == before3,
            format!(
                "a failed restart must leave the attempt 3 council state untouched; it is now {:?}",
                run.state()
            ),
        );
        for old in &prev_judges {
            c.check(
                run.record(old)
                    .is_some_and(|m| m.state != MemberState::Killed),
                format!("a failed restart must leave `{old}` live"),
            );
            c.check(
                run.broker.member_workspace_path(&member(old)).ok() == Some(prev_snap.clone()),
                format!("a failed restart must leave `{old}` in the attempt 3 snapshot"),
            );
        }
        c.check(
            prev_snap.is_dir(),
            format!(
                "a failed restart must keep the attempt 3 snapshot {}",
                prev_snap.display()
            ),
        );
        c.check(
            run.record("council-judge-r4-1")
                .is_none_or(|m| m.state == MemberState::Killed),
            "a failed restart must not leave `council-judge-r4-1` live",
        );

        // With the fault gone the restart works, on fresh names.
        let retried = run.launch();
        let state = run.state();
        c.check(
            retried.is_ok()
                && state.as_ref().is_some_and(|s| {
                    s.head_sha == head4
                        && s.expected_judges.len() == 2
                        && s.expected_judges.iter().all(|j| {
                            is_council_judge_identity(j)
                                && !prev_judges.contains(j)
                                && run
                                    .record(j)
                                    .is_some_and(|m| m.state != MemberState::Killed)
                        })
                }),
            format!(
                "the restart must succeed on {head4} once the fault is gone: {retried:?}, state {state:?}"
            ),
        );
        for old in &prev_judges {
            c.check(
                run.record(old)
                    .is_some_and(|m| m.state == MemberState::Killed),
                format!("the restart that succeeded must retire `{old}`"),
            );
        }
    }
    drop(run);

    // A judge killed while the council still expects it can no longer submit.
    let run = Run::open("a2-killed-judge");
    run.land(&[("src/lib.rs", "pub fn v() -> u32 { 2 }\n")], "v2");
    run.launch().expect("launch council");
    run.broker
        .kill_worker(&run.coord, J1)
        .expect("kill an expected judge");
    assert!(
        run.state()
            .is_some_and(|s| s.expected_judges == [J1, J2] && s.judge_submissions.is_empty()),
        "fixture: the killed judge is still an expected judge"
    );
    let late = run.submit(J1, judge(J1, Vec::new()));
    c.check(
        late.is_err() && run.state().is_some_and(|s| s.judge_submissions.is_empty()),
        format!("a submission from killed `{J1}` must be refused and not recorded, got {late:?}"),
    );
    let live = run.submit(J2, judge(J2, Vec::new()));
    c.check(
        live.is_ok(),
        format!("the live judge `{J2}` must still be accepted: {live:?}"),
    );
    c.finish();
}

#[test]
fn a2_council_start_is_refused_until_root_is_clean_and_builders_are_merged() {
    // What a refused start must leave behind: no council state and no judge members.
    fn refused(c: &mut Checks, run: &Run, case: &str, needles: &[&str]) {
        let res = run.launch();
        let text = res.as_ref().err().cloned().unwrap_or_default();
        let lower = text.to_ascii_lowercase();
        c.check(
            res.is_err()
                && needles
                    .iter()
                    .all(|n| lower.contains(&n.to_ascii_lowercase())),
            format!("{case}: start must be refused with an error naming {needles:?}, got {res:?}"),
        );
        c.check(
            run.state().is_none()
                && !run
                    .members()
                    .iter()
                    .any(|m| is_council_judge_identity(m.name.as_str())),
            format!("{case}: a refused start must not create council state or judges"),
        );
    }
    let mut c = Checks::default();

    let run = Run::open("a2-guard-untracked");
    run.land(&[("src/lib.rs", "pub fn v() -> u32 { 2 }\n")], "v2");
    write_f(&run.repo.join("scratch-notes.txt"), "left behind\n");
    refused(
        &mut c,
        &run,
        "untracked file in the repository root",
        &["scratch-notes.txt", "commit"],
    );

    let run = Run::open("a2-guard-tracked");
    run.land(&[("src/lib.rs", "pub fn v() -> u32 { 2 }\n")], "v2");
    write_f(&run.repo.join("src/old.rs"), "pub fn old() -> u32 { 8 }\n");
    refused(
        &mut c,
        &run,
        "modified tracked file in the repository root",
        &["src/old.rs", "commit"],
    );

    let run = Run::open("a2-guard-unmerged");
    run.land(&[("src/lib.rs", "pub fn v() -> u32 { 2 }\n")], "v2");
    run.builder_commit(
        &[("src/lib.rs", "pub fn v() -> u32 { 3 }\n")],
        "v3 not merged",
    );
    refused(
        &mut c,
        &run,
        "builder commit not merged into HEAD",
        &["bob-builder", "merge"],
    );

    let run = Run::open("a2-guard-builder-dirty");
    run.land(&[("src/lib.rs", "pub fn v() -> u32 { 2 }\n")], "v2");
    write_f(
        &run.builder_worktree().join("src/lib.rs"),
        "pub fn v() -> u32 { 9 }\n",
    );
    refused(
        &mut c,
        &run,
        "uncommitted tracked change in a builder worktree",
        &["bob-builder", "commit"],
    );

    // Clean and merged: `.swarm` content, a builder with nothing to merge and a killed builder's
    // leftovers do not block the start.
    let run = Run::open("a2-guard-clean");
    run.land(&[("src/lib.rs", "pub fn v() -> u32 { 2 }\n")], "v2");
    let extra = run
        .broker
        .add_worker(
            &run.coord,
            worker("gone-builder", RoleId::Builder, WorkspaceMode::Share, None),
        )
        .expect("add second builder");
    let extra_wt = run
        .broker
        .member_workspace_path(&extra.name)
        .expect("worktree");
    write_f(
        &extra_wt.join("src/abandoned.rs"),
        "pub fn abandoned() {}\n",
    );
    git(&extra_wt, &["add", "-A"]);
    git(&extra_wt, &["commit", "-q", "-m", "abandoned"]);
    run.broker
        .kill_worker(&run.coord, "gone-builder")
        .expect("kill second builder");
    write_f(&run.repo.join(".swarm/scratch.md"), "run-local\n");
    let dirty = run.root_dirt();
    assert!(
        dirty.is_empty(),
        "fixture: root must be clean outside .swarm: {dirty:?}"
    );
    let started = run.launch();
    c.check(
        started.as_ref().is_ok_and(|v| v["status"] == "started"),
        format!("a clean, merged run must start its council, got {started:?}"),
    );
    c.finish();
}

fn gate_ctx<'a>(
    ledger: &'a VerificationLedger,
    council_gate: Option<&'a CouncilGateDecision>,
    override_reason: Option<&'a str>,
) -> CompletionGateContext<'a> {
    CompletionGateContext {
        workflow_mode: WorkflowMode::Standard,
        proof_tier: ProofTier::Fast,
        current_head_sha: Some("1111111111111111111111111111111111111111"),
        changed_files_count: 2,
        has_builders: true,
        builders: &[],
        tickets: &[],
        specs: &[],
        ledger,
        frontend_ui_active: false,
        ui_files_changed: false,
        visual_waiver: None,
        formal_files_changed: false,
        override_reason,
        min_mutation_kill_rate: None,
        unreviewed_commits: &[],
        discovered_verification_packs: &[],
        bench_files_changed: false,
        benchmark_opt_in: false,
        discovered_benchmarks: &[],
        council_gate,
    }
}

/// One real gate decision of each blocking kind, taken from the state machine.
fn blocking_council_decisions() -> Vec<(&'static str, CouncilGateDecision)> {
    let fresh = |max_fix_rounds: usize| {
        CouncilState::new(
            "1111111111111111111111111111111111111111".to_owned(),
            max_fix_rounds,
            vec![J1.to_owned(), J2.to_owned()],
        )
        .expect("council state")
    };
    let conceded = |max_fix_rounds: usize| {
        let mut st = fresh(max_fix_rounds);
        st.submit_judge(judge_sub(
            J1,
            vec![finding("f1", FindingSeverity::P1, "src/lib.rs")],
        ))
        .expect("j1");
        st.submit_judge(judge_sub(J2, Vec::new())).expect("j2");
        st.submit_trace_audit(TraceAuditSubmission {
            entries: vec![triage("f1", J1, TriageDisposition::Concede, Vec::new())],
        })
        .expect("audit");
        st
    };
    let mut clean = fresh(1);
    clean.submit_judge(judge_sub(J1, Vec::new())).expect("j1");
    clean.submit_judge(judge_sub(J2, Vec::new())).expect("j2");
    clean
        .submit_trace_audit(TraceAuditSubmission {
            entries: Vec::new(),
        })
        .expect("audit");

    let decisions = vec![
        ("pending", fresh(1).evaluate_gate(true)),
        ("trigger_remediation", conceded(1).evaluate_gate(true)),
        ("escalate_to_owner", conceded(0).evaluate_gate(true)),
        ("blocked_hard_gates", clean.evaluate_gate(false)),
    ];
    for (tag, decision) in &decisions {
        assert_eq!(
            serde_json::to_value(decision).expect("json")["decision"],
            json!(tag),
            "fixture: expected a {tag} decision"
        );
    }
    decisions
}

#[test]
fn a2_override_reason_never_passes_a_blocking_council_gate() {
    let ledger = VerificationLedger::default();
    let plain = evaluate_completion_gate(&gate_ctx(&ledger, None, None));
    assert!(
        !plain.passed && !plain.blockers.is_empty(),
        "fixture: the run has non-council blockers: {plain:?}"
    );
    let mut c = Checks::default();

    for (tag, decision) in blocking_council_decisions() {
        for reason in ["long enough override reason", "exactly10!", "x", "   "] {
            let gate = evaluate_completion_gate(&gate_ctx(&ledger, Some(&decision), Some(reason)));
            c.check(
                !gate.passed && !gate.overridden && gate.override_reason.is_none(),
                format!(
                    "council `{tag}` with override_gate_reason {reason:?} must stay blocked and \
                     not overridden: passed={} overridden={} reason={:?}",
                    gate.passed, gate.overridden, gate.override_reason
                ),
            );
        }
        let gate = evaluate_completion_gate(&gate_ctx(
            &ledger,
            Some(&decision),
            Some("long enough override reason"),
        ));
        let detail = gate
            .blockers
            .iter()
            .find(|b| b.code.starts_with("council_"))
            .map(|b| b.detail.clone())
            .unwrap_or_default();
        let what = format!("council `{tag}` blocker detail");
        c.has(&detail, "stage:\"start\"", &what);
        c.has(&detail, "stage:\"start_fix_round\"", &what);
        c.has(&detail, "stage:\"downgrade\"", &what);
        c.check(
            detail.to_ascii_lowercase().contains("escalat"),
            format!("{what} must say to escalate surviving P0/P1 findings:\n{detail}"),
        );
    }

    // Gates other than the council keep their override.
    let overridden = evaluate_completion_gate(&gate_ctx(
        &ledger,
        None,
        Some("long enough override reason"),
    ));
    c.check(
        overridden.passed && overridden.overridden,
        format!("with no council gate, the override must still pass other gates: {overridden:?}"),
    );
    let allow = CouncilGateDecision::AllowDone {
        panel_mean: 97.0,
        hard_gates_passed: true,
    };
    let overridden = evaluate_completion_gate(&gate_ctx(
        &ledger,
        Some(&allow),
        Some("long enough override reason"),
    ));
    c.check(
        overridden.passed && overridden.overridden,
        format!("with the council at allow_done, the override must still pass other gates: {overridden:?}"),
    );
    c.finish();
}

#[test]
fn a2_done_with_override_reason_is_refused_while_the_council_is_pending() {
    let run = Run::open("a2-override");
    run.land(&[("src/lib.rs", "pub fn v() -> u32 { 2 }\n")], "v2");
    assert!(
        run.broker
            .evaluate_completion_gate(None)
            .expect("gate")
            .passed,
        "fixture: every non-council gate passes before the council starts"
    );
    run.launch().expect("launch council");
    let mut c = Checks::default();

    let gate = run
        .broker
        .evaluate_completion_gate(Some("long enough override reason"))
        .expect("gate");
    c.check(
        !gate.passed && !gate.overridden,
        format!("a pending council must not be overridden: {gate:?}"),
    );
    let done = run.broker.post_message_with_gate(
        &run.coord,
        Some("main"),
        "[done]",
        Some("long enough override reason"),
    );
    let text = done
        .as_ref()
        .err()
        .map(ToString::to_string)
        .unwrap_or_default();
    c.check(
        done.is_err(),
        "`[done]` with override_gate_reason must be refused while the council is pending",
    );
    c.has(&text, "council_pending", "refusal of `[done]`");
    c.has(&text, "stage:\"start\"", "refusal of `[done]`");
    c.check(
        !run.broker.has_coordinator_done().expect("done scan"),
        "no terminal `[done]` may reach the board",
    );
    c.check(
        run.broker
            .get_verification_ledger()
            .expect("ledger")
            .gate_override_reason
            .is_none(),
        "a refused override must not be recorded in the ledger",
    );
    c.finish();
}

// ---------------------------------------------------------------------------------------------
// A3. Status read path, auto-wakeups, typed schemas
// ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn a3_status_stage_reports_the_council_and_the_next_action() {
    let run = Run::open("a3-status");
    run.broker
        .set_proof_tier(ProofTier::Standard)
        .expect("standard tier");
    let router = build_mcp_router(Arc::clone(&run.broker));
    let status = |token: String| {
        let router = router.clone();
        async move {
            call(
                &router,
                &token,
                "council_submit",
                json!({ "stage": "status" }),
            )
            .await
        }
    };
    let mut c = Checks::default();

    // No council yet.
    let resp = status(run.coord_token.clone()).await;
    let st = tool_json(&resp);
    c.check(
        st["stage"] == "status" && st["active"] == json!(false),
        format!("status before any council must report active=false: {resp}"),
    );
    c.check(
        st["next_action"]
            .as_str()
            .is_some_and(|s| !s.trim().is_empty()),
        format!("status must always carry a next_action: {resp}"),
    );

    // A spec council and a whole-run council, both pending.
    let author = run
        .broker
        .add_worker(
            &run.coord,
            worker(
                "sam-author",
                RoleId::SpecAuthor,
                WorkspaceMode::Inherit,
                None,
            ),
        )
        .expect("add spec author");
    run.broker
        .submit_pdd_spec(
            &author.name,
            "pdd_integrity_spec".to_owned(),
            vec!["INV-1".to_owned()],
            vec!["tests/t1.rs".to_owned()],
            Some(ProofTier::Standard),
            Some("cargo test --test t1".to_owned()),
            Some("cargo test --test t1 --no-run".to_owned()),
        )
        .expect("submit spec");
    let spec_started = run
        .broker
        .launch_spec_council(&run.coord, "pdd_integrity_spec", None, Some(&TWO_FAMILIES))
        .expect("launch spec council");
    assert_eq!(
        spec_started["status"], "started",
        "fixture: spec council started"
    );
    assert!(
        run.root_dirt().is_empty(),
        "fixture: the repository root is clean: {:?}",
        run.root_dirt()
    );
    run.launch().expect("launch council");
    let head = run.head();

    let resp = status(run.coord_token.clone()).await;
    let st = tool_json(&resp);
    c.check(
        st["active"] == json!(true)
            && st["head_sha"] == json!(head)
            && st["fix_round"] == json!(0)
            && strings(&st["expected_judges"]) == [J1, J2]
            && strings(&st["submitted_judges"]).is_empty(),
        format!("status after start must report head, round 0, both judges expected, none submitted: {resp}"),
    );
    c.check(
        st["gate"]["decision"] == "pending",
        format!("status gate.decision must be `pending`: {resp}"),
    );
    let next = st["next_action"].as_str().unwrap_or_default().to_owned();
    c.check(
        next.contains(J1) && next.contains(J2),
        format!("next_action must name the judges still owed, got {next:?}"),
    );
    let spec = st["spec_council"]
        .as_array()
        .and_then(|a| a.iter().find(|s| s["spec_id"] == "pdd_integrity_spec"))
        .cloned()
        .unwrap_or(Value::Null);
    c.check(
        spec["status"] == "pending"
            && strings(&spec["expected_delegates"]) == ["spec-council-1", "spec-council-2"]
            && strings(&spec["submitted_delegates"]).is_empty(),
        format!("status must list the pending spec council with its delegates: {resp}"),
    );

    // One judge in, then both.
    run.submit(J1, judge(J1, Vec::new())).expect("j1");
    let st = tool_json(&status(run.coord_token.clone()).await);
    let next = st["next_action"].as_str().unwrap_or_default().to_owned();
    c.check(
        strings(&st["submitted_judges"]) == [J1] && next.contains(J2) && !next.contains(J1),
        format!("after judge 1, status must show it submitted and name only judge 2 as owed: {st}"),
    );
    run.submit(J2, judge(J2, Vec::new())).expect("j2");
    let st = tool_json(&status(run.coord_token.clone()).await);
    c.check(
        strings(&st["submitted_judges"]) == [J1, J2]
            && st["next_action"]
                .as_str()
                .is_some_and(|s| s.contains("trace_audit")),
        format!("after Stage 1, next_action must call for trace_audit: {st}"),
    );

    // The independent reviewer may read it; blind members may not.
    let resp = status(run.token("rita-reviewer")).await;
    c.check(
        tool_json(&resp)["active"] == json!(true),
        format!("a reviewer must be able to read council status: {resp}"),
    );
    for blind in [J1, "spec-council-1"] {
        let resp = status(run.token(blind)).await;
        let text = tool_text(&resp);
        c.check(
            is_error(&resp) && text.contains(blind) && text.contains("status"),
            format!("`{blind}` must be refused stage=status by its blind guard, which names the member and the stage: {resp}"),
        );
    }
    c.check(
        check_council_judge_mcp_access(J1, "council_submit", &json!({ "stage": "status" }))
            .is_err(),
        "check_council_judge_mcp_access must refuse stage=status for a judge",
    );
    c.finish();
}

#[tokio::test]
async fn a3_verify_status_carries_a_council_field_when_one_is_active_or_required() {
    let run = Run::open("a3-verify");
    let router = build_mcp_router(Arc::clone(&run.broker));
    let verify = || {
        let router = router.clone();
        let token = run.coord_token.clone();
        async move { call(&router, &token, "verify", json!({ "action": "status" })).await }
    };
    let mut c = Checks::default();

    run.land(&[("src/lib.rs", "pub fn v() -> u32 { 2 }\n")], "v2");
    let resp = verify().await;
    assert!(!is_error(&resp), "fixture: verify status works: {resp}");
    c.check(
        tool_json(&resp).get("council").is_none(),
        format!("no council field while none is active or required: {resp}"),
    );

    // Required by the gate (explicit `--council`) but not started.
    run.broker
        .set_council_override(Some(true))
        .expect("require council");
    let gate = run.broker.evaluate_completion_gate(None).expect("gate");
    assert!(
        gate.blockers.iter().any(|b| b.code == "council_pending"),
        "fixture: the gate requires a council: {gate:?}"
    );
    let resp = verify().await;
    let council = tool_json(&resp)["council"].clone();
    c.check(
        council["active"] == json!(false)
            && council["next_action"]
                .as_str()
                .is_some_and(|s| s.contains("start")),
        format!("a required, unstarted council must show active=false and a next_action to start it: {resp}"),
    );

    run.launch().expect("launch council");
    run.submit(J1, judge(J1, Vec::new())).expect("j1");
    let resp = verify().await;
    let council = tool_json(&resp)["council"].clone();
    c.check(
        council["active"] == json!(true)
            && council["head_sha"] == json!(run.head())
            && council["fix_round"] == json!(0)
            && strings(&council["expected_judges"]) == [J1, J2]
            && strings(&council["submitted_judges"]) == [J1]
            && council["gate"]["decision"] == "pending"
            && council["next_action"]
                .as_str()
                .is_some_and(|s| s.contains(J2)),
        format!("an active council must be summarized in verify status: {resp}"),
    );
    c.finish();
}

#[test]
fn a3_completed_stage_1_wakes_coordinator_and_reviewer_for_the_trace_audit() {
    let run = Run::open("a3-wake-stage1");
    run.land(&[("src/lib.rs", "pub fn v() -> u32 { 2 }\n")], "v2");
    run.launch().expect("launch council");
    let mut c = Checks::default();

    let since = run.last_seq();
    run.submit(
        J1,
        judge(
            J1,
            vec![
                finding("f-p0", FindingSeverity::P0, "src/lib.rs"),
                finding("f-p1a", FindingSeverity::P1, "src/lib.rs"),
                finding("f-p1b", FindingSeverity::P1, "src/old.rs"),
            ],
        ),
    )
    .expect("j1");
    c.check(
        run.wakeups_for("coordinator", since).is_empty()
            && run.wakeups_for("rita-reviewer", since).is_empty(),
        "nobody is woken for the trace audit while a judge is still owed",
    );

    run.submit(
        J2,
        judge(
            J2,
            vec![
                finding("g-p2a", FindingSeverity::P2, "src/lib.rs"),
                finding("g-p2b", FindingSeverity::P2, "src/lib.rs"),
                finding("g-p2c", FindingSeverity::P2, "src/old.rs"),
            ],
        ),
    )
    .expect("j2");
    let for_coord = run.wakeups_for("coordinator", since);
    c.check(
        for_coord.len() == 1,
        format!(
            "exactly one post must wake @coordinator once Stage 1 is complete, got {:?}",
            for_coord.iter().map(|p| &p.text).collect::<Vec<_>>()
        ),
    );
    if let Some(post) = for_coord.first() {
        let woken = run.woken_by(post);
        c.check(
            woken.iter().any(|n| n == "rita-reviewer"),
            format!("the same post must wake the independent reviewer, woke {woken:?}"),
        );
        c.check(
            !woken
                .iter()
                .any(|n| is_blind_council_member(n) || n == "bob-builder"),
            format!("the post must not wake judges or builders, woke {woken:?}"),
        );
        c.check(
            post.channel.as_str() == "main" && !post.sender.is_coordinator(),
            format!(
                "the post goes to #main from a system sender, got #{} from @{}",
                post.channel, post.sender
            ),
        );
        let what = "Stage 1 completion post";
        c.has(&post.text, "trace_audit", what);
        c.has(&post.text, "1 P0", what);
        c.has(&post.text, "2 P1", what);
        c.has(&post.text, "3 P2", what);
    }
    c.finish();
}

/// Lands a change, starts the council and records Stage 1 with one P1 per listed judge.
fn council_with_p1s(label: &str, raising: &[&str]) -> Run {
    let run = Run::open(label);
    run.land(&[("src/lib.rs", "pub fn v() -> u32 { 2 }\n")], "v2");
    run.launch().expect("launch council");
    for j in [J1, J2] {
        let findings = if raising.contains(&j) {
            vec![finding(
                &format!("f-{j}"),
                FindingSeverity::P1,
                "src/lib.rs",
            )]
        } else {
            Vec::new()
        };
        run.submit(j, judge(j, findings)).expect("stage 1");
    }
    run
}

#[test]
fn a3_trace_audit_appeals_wake_only_the_raising_judges_with_anonymized_bullets() {
    let mut c = Checks::default();

    // Both judges raised a P1; only judge 1's is appealed.
    let run = council_with_p1s("a3-appeal-one", &[J1, J2]);
    let since = run.last_seq();
    let outcome = run
        .submit(
            "rita-reviewer",
            audit(vec![
                triage(
                    &format!("f-{J1}"),
                    J1,
                    TriageDisposition::AppealDefensible,
                    vec![bullet("ALPHA", 42), bullet("BETA", 57)],
                ),
                triage(
                    &format!("f-{J2}"),
                    J2,
                    TriageDisposition::Concede,
                    Vec::new(),
                ),
            ]),
        )
        .expect("trace audit");
    assert_eq!(
        outcome["outcome"]["needs_stage3_appeal"],
        json!(true),
        "fixture: the audit needs Stage 3"
    );
    let for_j1 = run.wakeups_for(J1, since);
    c.check(
        for_j1.len() == 1,
        format!(
            "exactly one appeal post must wake `{J1}`, got {:?}",
            for_j1.iter().map(|p| &p.text).collect::<Vec<_>>()
        ),
    );
    if let Some(post) = for_j1.first() {
        let woken = run.woken_by(post);
        c.check(
            woken == [J1],
            format!("the appeal post must wake only `{J1}`, woke {woken:?}"),
        );
        let what = "appeal post for judge 1";
        c.has(&post.text, &format!("f-{J1}"), what);
        c.has(&post.text, "council_submit{stage:\"appeal\"", what);
        for tag in ["ALPHA", "BETA"] {
            c.has(&post.text, &format!("src/{tag}_evidence.rs"), what);
            c.has(&post.text, &format!("CITATION-{tag}-7731"), what);
            c.has(&post.text, &format!("RATIONALE-{tag}-4406"), what);
        }
        c.has(&post.text, "42", what);
        c.has(&post.text, "57", what);
        c.lacks(&post.text, "AUDITOR-ONLY-NOTE-9912", what);
        c.lacks(&post.text, "rita-reviewer", what);
        c.lacks(&post.text, &format!("f-{J2}"), what);
    }
    c.check(
        run.wakeups_for(J2, since).is_empty(),
        format!("`{J2}` has no appealed finding and must not be woken"),
    );
    drop(run);

    // Both judges' findings are appealed: each is woken with its own bullets only.
    let run = council_with_p1s("a3-appeal-both", &[J1, J2]);
    let since = run.last_seq();
    run.submit(
        "rita-reviewer",
        audit(vec![
            triage(
                &format!("f-{J1}"),
                J1,
                TriageDisposition::AppealDefensible,
                vec![bullet("ALPHA", 42)],
            ),
            triage(
                &format!("f-{J2}"),
                J2,
                TriageDisposition::AppealDefensible,
                vec![bullet("GAMMA", 73)],
            ),
        ]),
    )
    .expect("trace audit");
    for (j, own, other) in [(J1, "ALPHA", "GAMMA"), (J2, "GAMMA", "ALPHA")] {
        let posts = run.wakeups_for(j, since);
        c.check(
            posts.len() == 1,
            format!(
                "exactly one appeal post must wake `{j}`, got {}",
                posts.len()
            ),
        );
        if let Some(post) = posts.first() {
            let woken = run.woken_by(post);
            c.check(woken == [j], format!("`{j}`'s appeal post woke {woken:?}"));
            let what = format!("appeal post for `{j}`");
            c.has(&post.text, &format!("RATIONALE-{own}-4406"), &what);
            c.lacks(&post.text, &format!("RATIONALE-{other}-4406"), &what);
            c.lacks(&post.text, &format!("CITATION-{other}-7731"), &what);
            c.lacks(&post.text, "AUDITOR-ONLY-NOTE-9912", &what);
        }
    }
    c.finish();
}

/// Trace audit that sends judge 1's P1 to appeal, then judge 1's ruling on it.
fn appeal_ruling(run: &Run, ruling: AppealRuling) {
    run.submit(
        "rita-reviewer",
        audit(vec![triage(
            &format!("f-{J1}"),
            J1,
            TriageDisposition::AppealDefensible,
            vec![bullet("ALPHA", 42)],
        )]),
    )
    .expect("trace audit");
    run.submit(J1, appeal(J1, &format!("f-{J1}"), ruling))
        .expect("appeal");
}

/// The single post after `since` that wakes the coordinator and names gate decision `tag`.
fn outcome_post(c: &mut Checks, run: &Run, since: Seq, tag: &str, when: &str) {
    let posts = run.wakeups_for("coordinator", since);
    let hits: Vec<&BoardPost> = posts.iter().filter(|p| p.text.contains(tag)).collect();
    c.check(
        hits.len() == 1,
        format!(
            "{when}: exactly one post must wake @coordinator with outcome `{tag}`, got {:?}",
            posts.iter().map(|p| &p.text).collect::<Vec<_>>()
        ),
    );
    for post in hits {
        let woken = run.woken_by(post);
        c.check(
            !woken.iter().any(|n| is_blind_council_member(n)),
            format!("{when}: the outcome post must not wake judges, woke {woken:?}"),
        );
        for other in [
            "allow_done",
            "trigger_remediation",
            "escalate_to_owner",
            "blocked_hard_gates",
        ] {
            if other != tag {
                c.lacks(&post.text, other, &format!("{when}: outcome post"));
            }
        }
    }
}

#[test]
fn a3_finished_appeals_and_fix_verification_report_the_gate_outcome_to_coordinator() {
    let mut c = Checks::default();

    // Appeal dismissed with a fix round left, then the fix is verified.
    let run = council_with_p1s("a3-outcome-remediate", &[J1]);
    let since = run.last_seq();
    appeal_ruling(&run, AppealRuling::Dismiss);
    outcome_post(
        &mut c,
        &run,
        since,
        "trigger_remediation",
        "appeal dismissed",
    );
    run.land(
        &[
            ("src/lib.rs", "pub fn v() -> u32 { 3 }\n"),
            ("tests/v_regression.rs", "#[test]\nfn v_is_three() {}\n"),
        ],
        "fix v3",
    );
    run.broker
        .start_council_fix_round(&run.coord, None)
        .expect("start fix round");
    let since = run.last_seq();
    run.submit(
        J1,
        fix_verify(J1, &format!("f-{J1}"), FixVerifyStatus::Resolved),
    )
    .expect("fix_verify");
    outcome_post(&mut c, &run, since, "allow_done", "fix verified");
    drop(run);

    // Appeal dismissed with no fix round left.
    let mut models = two_family_models();
    models.council = CouncilConfig {
        max_fix_rounds: 0,
        ..CouncilConfig::default()
    };
    let run = Run::open_with("a3-outcome-escalate", models);
    run.land(&[("src/lib.rs", "pub fn v() -> u32 { 2 }\n")], "v2");
    run.launch().expect("launch council");
    run.submit(
        J1,
        judge(
            J1,
            vec![finding(
                &format!("f-{J1}"),
                FindingSeverity::P1,
                "src/lib.rs",
            )],
        ),
    )
    .expect("j1");
    run.submit(J2, judge(J2, Vec::new())).expect("j2");
    let since = run.last_seq();
    appeal_ruling(&run, AppealRuling::Dismiss);
    outcome_post(
        &mut c,
        &run,
        since,
        "escalate_to_owner",
        "appeal dismissed, no rounds left",
    );
    drop(run);

    // Appeal upheld on a HEAD no full check has passed on.
    let run = Run::open("a3-outcome-hard-gates");
    write_f(&run.repo.join("src/lib.rs"), "pub fn v() -> u32 { 2 }\n");
    git(&run.repo, &["commit", "-q", "-am", "unchecked change"]);
    run.launch().expect("launch council");
    run.submit(
        J1,
        judge(
            J1,
            vec![finding(
                &format!("f-{J1}"),
                FindingSeverity::P1,
                "src/lib.rs",
            )],
        ),
    )
    .expect("j1");
    run.submit(J2, judge(J2, Vec::new())).expect("j2");
    let since = run.last_seq();
    appeal_ruling(&run, AppealRuling::Uphold);
    outcome_post(
        &mut c,
        &run,
        since,
        "blocked_hard_gates",
        "appeal upheld, checks not passed",
    );
    c.finish();
}

#[tokio::test]
async fn a3_council_submit_schema_types_every_item_and_lists_the_status_stage() {
    let run = Run::open("a3-schema");
    let router = build_mcp_router(Arc::clone(&run.broker));
    let listed = mcp(&router, &run.coord_token, "tools/list", json!({})).await;
    let schema = listed
        .pointer("/result/tools")
        .and_then(Value::as_array)
        .and_then(|tools| tools.iter().find(|t| t["name"] == "council_submit"))
        .map(|t| t["inputSchema"].clone())
        .expect("council_submit descriptor");
    let mut c = Checks::default();

    let stages = strings(&schema["properties"]["stage"]["enum"]);
    for stage in [
        "start",
        "status",
        "downgrade",
        "judge",
        "trace_audit",
        "appeal",
        "start_fix_round",
        "fix_verify",
        "spec_start",
        "spec_review",
    ] {
        c.check(
            stages.iter().any(|s| s == stage),
            format!("stage enum must list `{stage}`, got {stages:?}"),
        );
    }

    // Every array of objects names its fields; `required` never rejects a valid item.
    let judge_finding = serde_json::to_value(finding("f1", FindingSeverity::P1, "src/lib.rs"))
        .expect("finding json");
    // Valid items that leave every optional field out.
    let mut bare_finding = finding("f2", FindingSeverity::P2, "src/lib.rs");
    bare_finding.line = None;
    bare_finding.trigger_scenario = None;
    bare_finding.root_cause = None;
    let bare_finding = serde_json::to_value(bare_finding).expect("finding json");
    let spec_finding = json!({
        "category": "hollow_test", "file": "tests/t1.rs", "summary": "asserts nothing"
    });
    let conceded_entry =
        serde_json::to_value(triage("f2", J1, TriageDisposition::Concede, Vec::new()))
            .expect("entry json");
    assert!(
        bare_finding.get("line").is_none()
            && spec_finding.get("line").is_none()
            && conceded_entry.get("appeal_bullets").is_none(),
        "fixture: the optional `line` and `appeal_bullets` are left out"
    );
    let triage_entry = serde_json::to_value(triage(
        "f1",
        J1,
        TriageDisposition::AppealDefensible,
        vec![bullet("ALPHA", 42)],
    ))
    .expect("entry json");
    let decision = json!({ "finding_id": "f1", "ruling": "uphold", "rationale": "r" });
    let verify_item = json!({ "finding_id": "f1", "status": "resolved", "note": "n" });
    let cases: [(&str, &[&str], Vec<&Value>); 4] = [
        (
            "findings",
            &[
                "id",
                "severity",
                "category",
                "file",
                "line",
                "mechanism",
                "summary",
                "trigger_scenario",
                "root_cause",
                "suggested_fix",
                "rule5_tag",
            ],
            vec![&judge_finding, &bare_finding, &spec_finding],
        ),
        (
            "entries",
            &[
                "finding_id",
                "judge_id",
                "severity",
                "disposition",
                "rationale",
                "appeal_bullets",
            ],
            vec![&triage_entry, &conceded_entry],
        ),
        (
            "decisions",
            &["finding_id", "ruling", "rationale", "score_delta"],
            vec![&decision],
        ),
        (
            "items",
            &["finding_id", "status", "note"],
            vec![&verify_item],
        ),
    ];
    for (field, properties, valid_items) in cases {
        let items = &schema["properties"][field]["items"];
        let props = items["properties"].as_object().cloned().unwrap_or_default();
        let required = strings(&items["required"]);
        c.check(
            items["type"] == "object" && !props.is_empty() && !required.is_empty(),
            format!(
                "`{field}` items must be an object schema with properties and required: {items}"
            ),
        );
        for prop in properties {
            c.check(
                props
                    .get(*prop)
                    .is_some_and(|p| p.get("type").is_some() || p.get("enum").is_some()),
                format!("`{field}` items must type the `{prop}` property: {items}"),
            );
        }
        for key in &required {
            c.check(
                props.contains_key(key),
                format!("`{field}` requires `{key}` but does not describe it"),
            );
            for item in &valid_items {
                c.check(
                    item.get(key).is_some(),
                    format!("`{field}` must not require `{key}`: the valid item {item} lacks it"),
                );
            }
        }
    }
    c.check(
        strings(&schema["properties"]["entries"]["items"]["required"]).len() >= 5,
        "`entries` must require finding_id, judge_id, severity, disposition and rationale",
    );
    let bullets =
        &schema["properties"]["entries"]["items"]["properties"]["appeal_bullets"]["items"];
    for prop in ["file", "line", "citation", "rationale"] {
        c.check(
            bullets["properties"].get(prop).is_some(),
            format!("appeal_bullets items must describe `{prop}`: {bullets}"),
        );
    }
    c.check(
        !strings(&bullets["required"]).iter().any(|k| k == "line"),
        format!("appeal_bullets items must not require the optional `line`: {bullets}"),
    );
    let severities =
        strings(&schema["properties"]["findings"]["items"]["properties"]["severity"]["enum"]);
    c.check(
        severities == ["p0", "p1", "p2"],
        format!("finding severity must be the enum p0/p1/p2, got {severities:?}"),
    );
    c.finish();
}

// ---------------------------------------------------------------------------------------------
// A4. Model routing and healthy-provider wiring
// ---------------------------------------------------------------------------------------------

/// Reviewer on Claude; two explicit council judges on tools no role is configured for, each with
/// its own effort and billing. The defaults carry an effort and billing no reviewer may inherit.
fn judge_routing_models() -> ModelsConfig {
    let mut models = two_family_models();
    models.defaults.reasoning_effort = Some(ReasoningEffort::Low);
    models.defaults.billing = Some(Billing::ApiKey);
    models.council = CouncilConfig {
        judges: vec![
            CouncilJudgeSpec {
                driver: "pi".to_owned(),
                provider: "pi".to_owned(),
                model: "vendorx/judge-model".to_owned(),
                command: vec!["pi".to_owned(), "--rpc".to_owned()],
                reasoning_effort: Some(ReasoningEffort::Xhigh),
                billing: Some(Billing::ApiKey),
            },
            CouncilJudgeSpec {
                driver: "codex".to_owned(),
                provider: "codex".to_owned(),
                model: "gpt-judge".to_owned(),
                command: Vec::new(),
                reasoning_effort: Some(ReasoningEffort::High),
                billing: Some(Billing::Subscription),
            },
        ],
        ..CouncilConfig::default()
    };
    models
}

#[test]
fn a4_member_target_resolves_a_council_judge_model_to_its_own_driver() {
    let models = judge_routing_models();
    let reviewer = models.resolve(RoleId::Reviewer);
    assert_eq!(
        reviewer.driver, "claude",
        "fixture: reviewers run on claude"
    );
    assert!(
        models
            .configured_target(&reviewer, "vendorx/judge-model")
            .is_none(),
        "configured_target keeps ignoring [council].judges"
    );
    let mut c = Checks::default();

    let pi = models.configured_target_for_member(&reviewer, "vendorx/judge-model");
    c.check(
        pi.as_ref().is_some_and(|t| {
            t.driver == "pi"
                && t.provider == "pi"
                && t.model == "vendorx/judge-model"
                && t.command == ["pi", "--rpc"]
                && t.fallbacks.is_empty()
        }),
        format!("a [council].judges model must resolve to that judge's own target, got {pi:?}"),
    );
    c.check(
        pi.as_ref().is_some_and(|t| {
            t.reasoning_effort == Some(ReasoningEffort::Xhigh) && t.billing == Some(Billing::ApiKey)
        }),
        format!("the judge's own effort (xhigh) and billing (api key) must be kept, got {pi:?}"),
    );
    let codex = models.configured_target_for_member(&reviewer, "gpt-judge");
    c.check(
        codex.as_ref().is_some_and(|t| {
            t.driver == "codex"
                && t.provider == "codex"
                && t.reasoning_effort == Some(ReasoningEffort::High)
                && t.billing == Some(Billing::Subscription)
        }),
        format!(
            "the second judge must resolve to codex with its effort (high) and billing \
             (subscription), got {codex:?}"
        ),
    );

    // The target a turn runs on: a judge entry keeps its own effort and billing, while another
    // role's target still runs on the member's own role effort and billing.
    for (model, effort, billing) in [
        (
            "vendorx/judge-model",
            ReasoningEffort::Xhigh,
            Billing::ApiKey,
        ),
        ("gpt-judge", ReasoningEffort::High, Billing::Subscription),
    ] {
        let turn = resolve_member_turn_target(&models, &reviewer, model);
        c.check(
            turn.as_ref()
                .is_some_and(|t| t.reasoning_effort == Some(effort) && t.billing == Some(billing)),
            format!(
                "a turn on judge model `{model}` must keep the judge's effort {effort:?} and \
                 billing {billing:?}, got {turn:?}"
            ),
        );
    }
    let borrowed = resolve_member_turn_target(&models, &reviewer, "carbon");
    c.check(
        borrowed.as_ref().is_some_and(|t| {
            t.driver == "acp" && t.reasoning_effort.is_none() && t.billing == reviewer.billing
        }),
        format!(
            "a turn on another role's model must drop that target's effort and keep the \
             reviewer's billing ({:?}), got {borrowed:?}",
            reviewer.billing
        ),
    );
    c.check(
        resolve_member_turn_target(&models, &reviewer, "no-such-model").is_none(),
        "a turn on an unconfigured model resolves to no target",
    );

    // Role and default targets still win, and an unknown model resolves to nothing.
    c.check(
        models
            .configured_target_for_member(&reviewer, "carbon")
            .as_ref()
            == models.configured_target(&reviewer, "carbon"),
        "a model the defaults name must resolve as configured_target does",
    );
    let mut shadowed = models.clone();
    shadowed.council.judges[1].model = "opus".to_owned();
    c.check(
        shadowed
            .configured_target_for_member(&reviewer, "opus")
            .is_some_and(|t| t.driver == "claude"),
        "a role's own target must win over a judge entry naming the same model",
    );
    c.check(
        models
            .configured_target_for_member(&reviewer, "no-such-model")
            .is_none(),
        "an unconfigured model must resolve to None",
    );

    // The broker uses it: a judge can be switched to a model only its own tool runs.
    let run = Run::open_with("a4-routing", models);
    run.broker
        .add_worker(
            &run.coord,
            worker(J1, RoleId::Reviewer, WorkspaceMode::Inherit, Some("opus")),
        )
        .expect("add judge");
    let switched = run
        .broker
        .switch_model(&member(J1), None, "vendorx/judge-model");
    c.check(
        switched.as_ref().is_ok_and(|m| m.model == "vendorx/judge-model"),
        format!(
            "switching a judge to its [council].judges model must use that judge's driver, got {:?}",
            switched.as_ref().map(|m| m.model.clone()).map_err(ToString::to_string)
        ),
    );
    c.finish();
}

/// Antigravity by default, reviewers and spec authors on Claude, builders on Codex; a ticket
/// reviewer on `t1` and a spec author on `t2`, both on Claude.
fn reviewer_selection_broker() -> (TempDir, SwarmBroker) {
    let mut models = two_family_models();
    models.roles.insert(
        "builder".to_owned(),
        target("codex", "codex", "gpt-5.3-codex"),
    );
    models
        .roles
        .insert("spec-author".to_owned(), target("claude", "claude", "opus"));
    let tmp = TempDir::new().expect("tempdir");
    let repo = tmp.path().join("repo");
    init_repo(&repo);
    let (broker, _) = SwarmBroker::open_with_models_config(repo, tmp.path().join("run"), models)
        .expect("open broker");
    let coord = MemberName::coordinator();
    broker
        .set_tickets(&[
            Ticket::new("t1", "first", WorkflowMode::Standard, Vec::new()),
            Ticket::new("t2", "second", WorkflowMode::Standard, Vec::new()),
        ])
        .expect("tickets");
    broker
        .add_worker_on_ticket(
            &coord,
            worker(
                "rev-t1",
                RoleId::Reviewer,
                WorkspaceMode::Inherit,
                Some("opus"),
            ),
            Some("t1"),
        )
        .expect("ticket reviewer on claude");
    broker
        .add_worker_on_ticket(
            &coord,
            worker(
                "author-t2",
                RoleId::SpecAuthor,
                WorkspaceMode::Inherit,
                None,
            ),
            Some("t2"),
        )
        .expect("spec author on claude");
    (tmp, broker)
}

/// One provider of a probe result.
fn probed(id: ProviderId, ready: bool) -> DiscoveredProvider {
    DiscoveredProvider {
        id,
        label: id.as_str().to_owned(),
        driver: id.default_driver().to_owned(),
        installed: true,
        ready,
        detail: String::new(),
        models: Vec::new(),
        accounts: Vec::new(),
    }
}

struct HubNoopExecutor;

impl TurnExecutor for HubNoopExecutor {
    fn execute_turn(&self, _req: TurnRequest) -> BoxTurnFuture<'_> {
        Box::pin(async move {
            Ok(TurnOutcome {
                session_id: Some("idle".to_owned()),
                final_text: "end_turn".to_owned(),
                quota_exhausted: false,
            })
        })
    }
}

#[tokio::test]
async fn a4_reviewer_model_selection_skips_unhealthy_providers() {
    let (_tmp, broker) = reviewer_selection_broker();
    let coord = MemberName::coordinator();
    let pick = |ticket: Option<&str>, healthy: Option<&[ProviderId]>| {
        broker
            .resolve_worker_model_with_healthy(RoleId::Reviewer, ticket, healthy)
            .expect("resolve reviewer model")
    };
    assert_eq!(
        pick(None, None),
        "carbon",
        "fixture: whole-run reviewer prefers antigravity"
    );
    assert_eq!(
        pick(Some("t2"), None),
        "carbon",
        "fixture: ticket reviewer prefers antigravity"
    );
    let mut c = Checks::default();

    let no_antigravity = [ProviderId::Claude, ProviderId::Codex];
    for (what, ticket) in [
        ("whole-run reviewer", None),
        ("ticket reviewer", Some("t2")),
    ] {
        let got = pick(ticket, Some(&no_antigravity));
        c.check(
            got == "gpt-5.3-codex",
            format!("{what}: with antigravity unhealthy the next family (codex) must be picked, got `{got}`"),
        );
        let got = pick(ticket, Some(&[ProviderId::Claude]));
        c.check(
            got == "opus",
            format!(
                "{what}: with only claude healthy the claude model must be reused, got `{got}`"
            ),
        );
        let got = pick(ticket, Some(&[ProviderId::Antigravity, ProviderId::Claude]));
        c.check(
            got == "carbon",
            format!("{what}: a healthy antigravity stays the first choice, got `{got}`"),
        );
    }

    // What the last probe found is used when a worker is added.
    c.check(
        broker.known_healthy_providers().is_none(),
        "no providers are known before a probe result is recorded",
    );
    broker.set_known_healthy_providers(Some(no_antigravity.to_vec()));
    let added = broker
        .add_worker(
            &coord,
            worker("whole-rev", RoleId::Reviewer, WorkspaceMode::Inherit, None),
        )
        .expect("add whole-run reviewer");
    c.check(
        added.model == "gpt-5.3-codex",
        format!(
            "a reviewer added with antigravity known unhealthy must not get its model, got `{}`",
            added.model
        ),
    );

    // A probe result is recorded the same way: its ready providers, and nothing when none is.
    let (_tmp2, broker) = reviewer_selection_broker();
    broker.record_provider_catalog(&ProviderCatalog::from_providers(vec![
        probed(ProviderId::Claude, true),
        probed(ProviderId::Antigravity, false),
        probed(ProviderId::Codex, true),
    ]));
    let known = broker.known_healthy_providers();
    c.check(
        known.as_ref().is_some_and(|k| {
            k.len() == 2 && k.contains(&ProviderId::Claude) && k.contains(&ProviderId::Codex)
        }),
        format!(
            "a recorded catalog must make its ready providers (claude, codex) known, got {known:?}"
        ),
    );
    let added = broker
        .add_worker(
            &coord,
            worker(
                "catalog-rev",
                RoleId::Reviewer,
                WorkspaceMode::Inherit,
                None,
            ),
        )
        .expect("add whole-run reviewer");
    c.check(
        added.model == "gpt-5.3-codex",
        format!(
            "a reviewer added after a catalog with antigravity not ready must not get its model, got `{}`",
            added.model
        ),
    );
    broker.record_provider_catalog(&ProviderCatalog::from_providers(vec![
        probed(ProviderId::Claude, false),
        probed(ProviderId::Antigravity, false),
    ]));
    c.check(
        broker.known_healthy_providers().is_none(),
        format!(
            "a catalog with no ready provider must record nothing known (no provider skipped), got {:?}",
            broker.known_healthy_providers()
        ),
    );

    // Hub pre-launch propagation: a catalog discovered before any run launches must be
    // applied automatically to the newly launched run's broker without spawning CLIs.
    let hub_tmp = TempDir::new().expect("hub tempdir");
    let hub_repo = hub_tmp.path().join("hub-repo");
    init_repo(&hub_repo);
    let hub = Arc::new(
        SwarmHub::open(
            crate::with_saved_models(hub_tmp.path().join("hub-home")),
            Arc::new(HubNoopExecutor),
        )
        .expect("open hub"),
    );
    hub.record_provider_catalog(&ProviderCatalog::from_providers(vec![
        probed(ProviderId::Claude, true),
        probed(ProviderId::Antigravity, false),
        probed(ProviderId::Codex, true),
    ]));
    let reg = hub.register_repo(&hub_repo).expect("register hub repo");
    let brief = hub
        .create_brief_proposal(
            &reg.id,
            "Hub pre-launch catalog propagation",
            "Verify pre-launch healthy provider catalog reaches run broker",
            &[],
            ProofTier::Standard,
        )
        .expect("create brief");
    let rec = hub
        .launch_brief_group(&reg.id, &[brief.id], None, None)
        .expect("launch hub run");
    let hub_broker = hub
        .resolve_run_broker(&reg.id, &rec.run_id)
        .expect("resolve launched broker");
    let hub_known = hub_broker.known_healthy_providers();
    c.check(
        hub_known.as_ref().is_some_and(|k| {
            k.len() == 2
                && k.contains(&ProviderId::Claude)
                && k.contains(&ProviderId::Codex)
                && !k.contains(&ProviderId::Antigravity)
        }),
        format!(
            "SwarmHub must propagate a pre-launch provider catalog to a newly launched run's broker, got {hub_known:?}"
        ),
    );
    hub.stop_active_swarm(&reg.id).expect("stop hub run");
    c.finish();
}

// ---------------------------------------------------------------------------------------------
// A5. Integrity gates and a richer `.council-diff/`
// ---------------------------------------------------------------------------------------------

#[test]
fn a5_p0_and_p1_findings_need_a_trigger_scenario_and_root_cause() {
    let fresh = || {
        CouncilState::new("abc123".to_owned(), 1, vec![J1.to_owned(), J2.to_owned()])
            .expect("council state")
    };
    let mut c = Checks::default();

    for severity in [FindingSeverity::P0, FindingSeverity::P1] {
        let complete = finding("f1", severity, "src/lib.rs");
        let cases: [(&str, CouncilFinding); 4] = [
            (
                "no trigger_scenario",
                CouncilFinding {
                    trigger_scenario: None,
                    ..complete.clone()
                },
            ),
            (
                "blank trigger_scenario",
                CouncilFinding {
                    trigger_scenario: Some("  \n".to_owned()),
                    ..complete.clone()
                },
            ),
            (
                "no root_cause",
                CouncilFinding {
                    root_cause: None,
                    ..complete.clone()
                },
            ),
            (
                "blank root_cause",
                CouncilFinding {
                    root_cause: Some(String::new()),
                    ..complete.clone()
                },
            ),
        ];
        for (what, bad) in cases {
            let mut st = fresh();
            let res = st.submit_judge(judge_sub(J1, vec![bad]));
            let text = res
                .as_ref()
                .err()
                .map(ToString::to_string)
                .unwrap_or_default();
            let field = if what.contains("trigger") {
                "trigger_scenario"
            } else {
                "root_cause"
            };
            c.check(
                res.is_err() && text.contains(field) && st.judge_submissions.is_empty(),
                format!("{severity:?} finding with {what} must be refused naming `{field}` and not recorded, got {res:?}"),
            );
        }
        let mut st = fresh();
        let res = st.submit_judge(judge_sub(J1, vec![complete]));
        assert!(
            res.is_ok(),
            "a complete {severity:?} finding is accepted: {res:?}"
        );
    }

    // P2 may omit both; suggested_fix is optional everywhere and round-trips.
    let mut st = fresh();
    let bare_p2 = CouncilFinding {
        trigger_scenario: None,
        root_cause: None,
        ..finding("nit", FindingSeverity::P2, "src/lib.rs")
    };
    assert!(
        st.submit_judge(judge_sub(J1, vec![bare_p2.clone()]))
            .is_ok(),
        "a P2 finding may omit trigger_scenario and root_cause"
    );
    let json = serde_json::to_value(&bare_p2).expect("json");
    assert!(
        json.get("trigger_scenario").is_none() && json.get("suggested_fix").is_none(),
        "unset optional fields are not serialized: {json}"
    );
    let with_fix = CouncilFinding {
        suggested_fix: Some("return 3".to_owned()),
        ..finding("f2", FindingSeverity::P1, "src/lib.rs")
    };
    let back: CouncilFinding =
        serde_json::from_value(serde_json::to_value(&with_fix).expect("json")).expect("parse");
    assert_eq!(back, with_fix, "the new fields round-trip");
    c.finish();
}

#[test]
fn a5_baseline_proven_is_refused_on_a_file_the_run_changed() {
    let stage1 = |file_new: &str| {
        let mut st = CouncilState::new("abc123".to_owned(), 1, vec![J1.to_owned(), J2.to_owned()])
            .expect("council state");
        st.submit_judge(judge_sub(
            J1,
            vec![
                finding("f-new", FindingSeverity::P1, file_new),
                finding("f-nit", FindingSeverity::P2, "src/lib.rs"),
            ],
        ))
        .expect("j1");
        st.submit_judge(judge_sub(
            J2,
            vec![finding("f-old", FindingSeverity::P0, "src/old.rs")],
        ))
        .expect("j2");
        st
    };
    let baseline = |id: &str, j: &str| triage(id, j, TriageDisposition::BaselineProven, Vec::new());
    let changed = vec!["src/lib.rs".to_owned(), "tests/new.rs".to_owned()];
    let mut c = Checks::default();

    for file in ["src/lib.rs", "./src/lib.rs", "src\\lib.rs"] {
        let mut st = stage1(file);
        let res = st.submit_trace_audit_with_changed_files(
            TraceAuditSubmission {
                entries: vec![baseline("f-new", J1), baseline("f-old", J2)],
            },
            &changed,
        );
        let text = res
            .as_ref()
            .err()
            .map(ToString::to_string)
            .unwrap_or_default()
            .to_ascii_lowercase();
        c.check(
            res.is_err() && st.trace_audit.is_none(),
            format!("BaselineProven on changed file `{file}` must be refused and not recorded, got {res:?}"),
        );
        c.check(
            text.contains("f-new") && text.contains("appeal") && text.contains("concede"),
            format!("the refusal for `{file}` must name the finding and point to AppealDefensible or Concede: {text}"),
        );
    }

    // Unchanged files and P2 findings may still be baseline; so may anything with no diff known.
    let mut st = stage1("src/lib.rs");
    let res = st.submit_trace_audit_with_changed_files(
        TraceAuditSubmission {
            entries: vec![
                triage("f-new", J1, TriageDisposition::Concede, Vec::new()),
                baseline("f-nit", J1),
                baseline("f-old", J2),
            ],
        },
        &changed,
    );
    assert!(
        res.as_ref()
            .is_ok_and(|o| o.baseline_withdrawn.contains(&"f-old".to_owned())),
        "BaselineProven on an unchanged file and on a P2 is accepted: {res:?}"
    );
    let mut st = stage1("src/lib.rs");
    assert!(
        st.submit_trace_audit(TraceAuditSubmission {
            entries: vec![baseline("f-new", J1), baseline("f-old", J2)],
        })
        .is_ok(),
        "submit_trace_audit (no changed files) keeps accepting BaselineProven"
    );

    // The broker feeds the run's own base..HEAD diff into the guard.
    let run = Run::open("a5-baseline");
    run.land(&[("src/lib.rs", "pub fn v() -> u32 { 2 }\n")], "v2");
    run.launch().expect("launch council");
    run.submit(
        J1,
        judge(
            J1,
            vec![finding("f-new", FindingSeverity::P1, "src/lib.rs")],
        ),
    )
    .expect("j1");
    run.submit(
        J2,
        judge(
            J2,
            vec![finding("f-old", FindingSeverity::P1, "src/old.rs")],
        ),
    )
    .expect("j2");
    let res = run.submit(
        "rita-reviewer",
        audit(vec![baseline("f-new", J1), baseline("f-old", J2)]),
    );
    c.check(
        res.is_err() && run.state().is_some_and(|s| s.trace_audit.is_none()),
        format!("the broker must refuse BaselineProven on `src/lib.rs`, which the run changed, got {res:?}"),
    );
    let res = run.submit(
        "rita-reviewer",
        audit(vec![
            triage("f-new", J1, TriageDisposition::Concede, Vec::new()),
            baseline("f-old", J2),
        ]),
    );
    assert!(
        res.is_ok(),
        "BaselineProven on untouched `src/old.rs` is accepted: {res:?}"
    );
    c.finish();
}

#[test]
fn a5_coordinator_may_not_trace_audit_while_an_independent_verifier_lives() {
    let run = Run::open("a5-auditor");
    let head = run.head();
    for name in [J1, J2, "spec-council-1"] {
        run.broker
            .add_worker(
                &run.coord,
                worker(name, RoleId::Reviewer, WorkspaceMode::Inherit, Some("opus")),
            )
            .expect("add blind member");
    }
    run.broker
        .start_council(head, 1, vec![J1.to_owned(), J2.to_owned()])
        .expect("start council");
    run.submit(J1, judge(J1, Vec::new())).expect("j1");
    run.submit(J2, judge(J2, Vec::new())).expect("j2");
    let mut c = Checks::default();

    let res = run.submit("coordinator", audit(Vec::new()));
    let text = res.as_ref().err().cloned().unwrap_or_default();
    c.check(
        res.is_err() && run.state().is_some_and(|s| s.trace_audit.is_none()),
        format!(
            "@coordinator must be refused trace_audit while @rita-reviewer is live, got {res:?}"
        ),
    );
    c.has(
        &text,
        "rita-reviewer",
        "refusal of the coordinator's trace_audit",
    );

    // With no verifier left (judges and spec delegates do not count), the coordinator may.
    run.broker
        .kill_worker(&run.coord, "rita-reviewer")
        .expect("kill reviewer");
    let res = run.submit("coordinator", audit(Vec::new()));
    assert!(
        res.is_ok(),
        "with only blind members and a builder left, @coordinator may trace-audit: {res:?}"
    );

    for (name, role) in [
        ("quinn-qa", RoleId::Qa),
        ("vera-critic", RoleId::VisualCritic),
        ("fred-formal", RoleId::FormalVerifier),
    ] {
        run.broker
            .add_worker(
                &run.coord,
                worker(name, role, WorkspaceMode::Inherit, Some("opus")),
            )
            .expect("add verifier");
        let res = run.submit("coordinator", audit(Vec::new()));
        c.check(
            res.is_err(),
            format!("@coordinator must be refused trace_audit while {role:?} `{name}` is live"),
        );
        let own = run.submit(name, audit(Vec::new()));
        assert!(own.is_ok(), "the {role:?} itself may trace-audit: {own:?}");
        run.broker
            .kill_worker(&run.coord, name)
            .expect("kill verifier");
    }
    c.finish();
}

#[test]
fn a5_council_diff_has_stat_base_files_check_results_and_lockfiles_last() {
    let mut c = Checks::default();
    for (path, lockfile) in [
        ("Cargo.lock", true),
        ("web/package-lock.json", true),
        ("pnpm-lock.yaml", true),
        ("apps/site/yarn.lock", true),
        ("bun.lock", true),
        (
            "ios/App.xcworkspace/xcshareddata/swiftpm/Package.resolved",
            true,
        ),
        ("src/lock.rs", false),
        ("Cargo.toml", false),
        ("package.json", false),
        ("docs/Cargo.lock.md", false),
        ("yarn.lock.bak", false),
    ] {
        c.check(
            is_council_lockfile_path(path) == lockfile,
            format!("is_council_lockfile_path({path:?}) must be {lockfile}"),
        );
    }
    for (path, safe) in [
        ("src/lib.rs", true),
        ("a/b/c.txt", true),
        ("a/..b/c.txt", true),
        ("Cargo.lock", true),
        ("", false),
        ("/etc/passwd", false),
        ("../outside.txt", false),
        ("a/../../outside.txt", false),
        ("a/..", false),
        ("a\\..\\b", false),
        ("\\\\server\\share\\x", false),
        ("C:\\Windows\\x", false),
        ("a\0b", false),
        (".swarm/notes/x.md", false),
        ("pkg/.swarm/run.db", false),
    ] {
        c.check(
            is_safe_council_base_rel_path(path) == safe,
            format!("is_safe_council_base_rel_path({path:?}) must be {safe}"),
        );
    }

    let tmp = TempDir::new().expect("tempdir");
    let repo = tmp.path().join("repo");
    init_repo(&repo);
    let big_line = "0123456789abcdef0123456789abcdef0123456789abcdef\n";
    write_f(&repo.join("src/gone.rs"), "pub fn gone() -> u32 { 5 }\n");
    write_f(&repo.join("zz/last.rs"), "pub fn last() -> u32 { 1 }\n");
    write_f(&repo.join("Cargo.lock"), "# lock v1\n");
    write_f(&repo.join("web/package-lock.json"), "{ \"lock\": 1 }\n");
    write_f(&repo.join("big.txt"), &big_line.repeat(6_000));
    fs::write(repo.join("bin.dat"), [0_u8, 159, 146, 150, 0, 1, 2]).expect("write binary");
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "base with lockfiles"]);
    let base = git(&repo, &["rev-parse", "HEAD"]);

    write_f(
        &repo.join("src/lib.rs"),
        "pub fn v() -> u32 { 2 }\npub fn head_marker() {}\n",
    );
    fs::remove_file(repo.join("src/gone.rs")).expect("delete");
    write_f(&repo.join("src/new.rs"), "pub fn brand_new() {}\n");
    write_f(&repo.join("zz/last.rs"), "pub fn last() -> u32 { 2 }\n");
    let lock = (0..16_000)
        .map(|i| format!("name = \"crate-{i}\" checksum = \"{i:040x}\"\n"))
        .collect::<Vec<_>>()
        .concat();
    assert!(
        lock.len() > 700 * 1024,
        "fixture: the lockfile diff exceeds the patch cap"
    );
    write_f(&repo.join("Cargo.lock"), &lock);
    write_f(&repo.join("web/package-lock.json"), "{ \"lock\": 2 }\n");
    write_f(
        &repo.join("big.txt"),
        &format!("changed\n{}", big_line.repeat(6_000)),
    );
    fs::write(repo.join("bin.dat"), [0_u8, 1, 2, 3, 0, 9]).expect("write binary");
    write_f(&repo.join(".swarm/advisor.md"), "SWARM-SECRET-HEAD\n");
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "head"]);
    let head = git(&repo, &["rev-parse", "HEAD"]);

    let dest = tmp.path().join("snap-artifacts");
    let snap = materialize_blind_snapshot_with_artifacts(
        &repo,
        Some(&base),
        &head,
        &dest,
        Some("CHECK-RESULTS-MARKER-6620 full check: pass\n"),
    )
    .expect("materialize with artifacts");
    assert_eq!(snap.commit_sha, head);
    assert!(
        !dest.join(".swarm").exists(),
        "the snapshot stays .swarm-free"
    );
    let diff_dir = dest.join(".council-diff");
    let read = |rel: &str| fs::read_to_string(diff_dir.join(rel)).ok();

    let stat = read("DIFF_STAT.txt").unwrap_or_default();
    c.check(
        stat.contains("src/lib.rs") && stat.contains("Cargo.lock") && stat.contains("changed"),
        format!("DIFF_STAT.txt must hold `git diff --stat` for base..head, got:\n{stat}"),
    );
    c.lacks(&stat, ".swarm", "DIFF_STAT.txt");

    c.check(
        read("base/src/lib.rs").as_deref() == Some("pub fn v() -> u32 { 1 }\n"),
        "base/src/lib.rs must hold the file as it was at the base commit",
    );
    c.check(
        read("base/src/gone.rs").as_deref() == Some("pub fn gone() -> u32 { 5 }\n"),
        "base/src/gone.rs must hold the deleted file's base content",
    );
    c.check(
        read("base/zz/last.rs").as_deref() == Some("pub fn last() -> u32 { 1 }\n"),
        "base/zz/last.rs must hold the base content",
    );
    for (rel, why) in [
        ("base/src/new.rs", "it did not exist at the base commit"),
        ("base/bin.dat", "it is binary"),
        ("base/big.txt", "it is larger than 256 KB"),
        ("base/.swarm/advisor.md", "it is under .swarm"),
    ] {
        c.check(
            !diff_dir.join(rel).exists(),
            format!("{rel} must not be written: {why}"),
        );
    }
    c.check(
        diff_dir.join("base").is_dir() && !diff_dir.join("base/.swarm").exists(),
        "base/ must exist and hold nothing under .swarm",
    );

    let patch = read("DIFF.patch").unwrap_or_default();
    let at = |rel: &str| patch.find(&format!("diff --git a/{rel} "));
    c.check(
        patch.contains("+pub fn head_marker() {}"),
        "DIFF.patch must hold the src/lib.rs hunk even though Cargo.lock alone exceeds the cap",
    );
    for source in [
        "src/lib.rs",
        "src/new.rs",
        "src/gone.rs",
        "zz/last.rs",
        "big.txt",
    ] {
        c.check(
            at(source).is_some(),
            format!("DIFF.patch must hold the `{source}` diff before the cap cuts it"),
        );
        for lockfile in ["Cargo.lock", "web/package-lock.json"] {
            c.check(
                match (at(source), at(lockfile)) {
                    (Some(s), Some(l)) => s < l,
                    (Some(_), None) => true,
                    (None, _) => false,
                },
                format!("`{source}` must come before lockfile `{lockfile}` in DIFF.patch"),
            );
        }
    }
    c.check(
        patch.len() <= 513 * 1024 + 512 && patch.contains("truncated"),
        format!(
            "DIFF.patch must still be capped at 512 KB with its footer, got {} bytes",
            patch.len()
        ),
    );
    c.lacks(&patch, "SWARM-SECRET-HEAD", "DIFF.patch");

    c.check(
        read("CHECK_RESULTS.txt").is_some_and(|t| t.contains("CHECK-RESULTS-MARKER-6620")),
        "CHECK_RESULTS.txt must hold the check results the broker supplied",
    );

    // The older entry point writes the same files, minus the check results.
    let dest2 = tmp.path().join("snap-base-only");
    materialize_blind_snapshot_with_base(&repo, Some(&base), &head, &dest2)
        .expect("materialize with base");
    let diff2 = dest2.join(".council-diff");
    assert!(
        diff2.join("CHANGED_FILES.txt").is_file() && diff2.join("DIFF.patch").is_file(),
        "materialize_blind_snapshot_with_base keeps writing CHANGED_FILES.txt and DIFF.patch"
    );
    c.check(
        diff2.join("DIFF_STAT.txt").is_file() && diff2.join("base/src/lib.rs").is_file(),
        "materialize_blind_snapshot_with_base must also write DIFF_STAT.txt and base/",
    );
    c.check(
        !diff2.join("CHECK_RESULTS.txt").exists(),
        "without check results no CHECK_RESULTS.txt is written",
    );
    c.finish();
}

#[test]
fn a5_launched_snapshot_carries_check_results_from_the_ledger() {
    let run = Run::open("a5-check-results");
    run.land(&[("src/lib.rs", "pub fn v() -> u32 { 2 }\n")], "v2");
    let started = run.launch().expect("launch council");
    let diff_dir = PathBuf::from(started["snapshot_path"].as_str().expect("snapshot_path"))
        .join(".council-diff");
    assert!(
        diff_dir.join("DIFF.patch").is_file(),
        "fixture: the launch wrote .council-diff for {}..HEAD",
        run.base_sha
    );
    let mut c = Checks::default();

    let results = fs::read_to_string(diff_dir.join("CHECK_RESULTS.txt")).unwrap_or_default();
    let lower = results.to_ascii_lowercase();
    c.check(
        lower.contains("full check") && lower.contains("pass"),
        format!(
            "CHECK_RESULTS.txt must report the full check that passed on HEAD, got:\n{results}"
        ),
    );
    for leak in [".swarm", "rita-reviewer", "bob-builder", "coordinator"] {
        c.lacks(&lower, leak, "CHECK_RESULTS.txt");
    }
    c.check(
        diff_dir.join("DIFF_STAT.txt").is_file()
            && fs::read_to_string(diff_dir.join("base/src/lib.rs"))
                .ok()
                .as_deref()
                == Some("pub fn v() -> u32 { 1 }\n"),
        "the launched snapshot must carry DIFF_STAT.txt and base/src/lib.rs",
    );

    // A fix round refreshes the snapshot in place and must write the same files for the fix.
    run.submit(
        J1,
        judge(J1, vec![finding("f1", FindingSeverity::P1, "src/lib.rs")]),
    )
    .expect("stage 1 with a P1");
    run.submit(J2, judge(J2, Vec::new())).expect("stage 1");
    run.submit(
        "rita-reviewer",
        audit(vec![triage(
            "f1",
            J1,
            TriageDisposition::Concede,
            Vec::new(),
        )]),
    )
    .expect("trace audit");
    let fix_head = run.land(
        &[
            ("src/lib.rs", "pub fn v() -> u32 { 3 }\n"),
            ("tests/v_regression.rs", "#[test]\nfn v_is_three() {}\n"),
        ],
        "fix with regression test",
    );
    let dispatch = run
        .broker
        .start_council_fix_round(&run.coord, None)
        .expect("fix round on a fix that carries a regression test");
    assert_eq!(
        (dispatch.fix_round, dispatch.head_sha.as_str()),
        (1, fix_head.as_str()),
        "fixture: fix round 1 on the fix HEAD"
    );
    assert_eq!(
        run.broker.member_workspace_path(&member(J1)).ok(),
        diff_dir.parent().map(Path::to_path_buf),
        "fixture: the judges' snapshot was refreshed in place"
    );
    let read = |rel: &str| fs::read_to_string(diff_dir.join(rel)).unwrap_or_default();
    let what = "after the fix round";
    c.has(&read("DIFF.patch"), "+pub fn v() -> u32 { 3 }", what);
    let results = read("CHECK_RESULTS.txt").to_ascii_lowercase();
    c.check(
        results.contains("full check") && results.contains("pass"),
        format!(
            "{what}: CHECK_RESULTS.txt must report the full check that passed on the fix HEAD, got:\n{results}"
        ),
    );
    for leak in [".swarm", "rita-reviewer", "bob-builder", "coordinator"] {
        c.lacks(&results, leak, "CHECK_RESULTS.txt after the fix round");
    }
    let stat = read("DIFF_STAT.txt");
    c.check(
        stat.contains("src/lib.rs") && stat.contains("tests/v_regression.rs"),
        format!("{what}: DIFF_STAT.txt must cover base..fix HEAD, got:\n{stat}"),
    );
    c.check(
        read("base/src/lib.rs") == "pub fn v() -> u32 { 1 }\n",
        format!("{what}: base/src/lib.rs must still hold the base content"),
    );
    c.check(
        !diff_dir.join("base/tests/v_regression.rs").exists(),
        format!("{what}: base/ must not hold a file the fix added"),
    );
    c.finish();
}

/// A council with one conceded P1 from judge 1, waiting for its fix round.
fn council_awaiting_fix(label: &str) -> Run {
    let run = council_with_p1s(label, &[J1]);
    run.submit(
        "rita-reviewer",
        audit(vec![triage(
            &format!("f-{J1}"),
            J1,
            TriageDisposition::Concede,
            Vec::new(),
        )]),
    )
    .expect("trace audit");
    run
}

#[test]
fn a5_fix_round_needs_a_regression_test() {
    let has = |files: &[&str], patch: &str| {
        let files: Vec<String> = files.iter().map(|s| (*s).to_owned()).collect();
        fix_round_has_regression_test(&files, patch)
    };
    let mut c = Checks::default();

    for path in [
        "tests/v_regression.rs",
        "crates/core/tests/it/main.rs",
        "pkg/test/widget.js",
        "web/src/__tests__/widget.tsx",
        "pkg/widget_test.go",
        "web/src/widget.test.ts",
        "web/src/widget.spec.tsx",
        "App/WidgetTests.swift",
        "App/WidgetTest.swift",
        "App/WidgetSpec.swift",
        "Tests/AppTests/SessionSuite.swift",
        "ios/Tests/Auth/Login.swift",
        "py/test_widget.py",
        "tests\\win_regression.rs",
    ] {
        c.check(
            has(&["src/lib.rs", path], ""),
            format!("`{path}` must count as a regression test file"),
        );
    }
    for path in [
        "src/lib.rs",
        "src/contest/entry.rs",
        "src/latest.rs",
        "docs/testing.md",
        "py/attest_widget.py",
        "App/Widget.swift",
        "App/Test.swift",
        "App/Spec.swift",
        "App/Tests.swift",
        "web/src/spec.ts",
    ] {
        assert!(!has(&[path], ""), "`{path}` is not a test file");
    }
    for (patch, adds) in [
        (
            "--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -1 +1,3 @@\n+#[cfg(test)]\n+mod tests {}\n",
            true,
        ),
        (
            "@@ -1 +1,4 @@\n pub fn v() {}\n+    #[test]\n+    fn v_is_three() {}\n",
            true,
        ),
        (
            "@@ -1 +1,2 @@\n+    @Test func reopenPreservesFlag() {}\n",
            true,
        ),
        ("@@ -1 +1,2 @@\n+    @Test(\"reopen\")\n", true),
        ("@@ -1 +1,2 @@\n+    @MainActor @Test\n", true),
        (
            "@@ -1 +1,2 @@\n+    func testSignOutClearsCache() {\n",
            true,
        ),
        (
            "@@ -1 +1,2 @@\n+    override func test_reopen() async throws {\n",
            true,
        ),
        ("@@ -1 +1,2 @@\n+    // @Test\n", false),
        ("@@ -1 +1,2 @@\n+    // func testCommentedOut() {}\n", false),
        ("@@ -1 +1,2 @@\n+    @Testable import App\n", false),
        ("@@ -1 +1,2 @@\n+    let s = \"func testFake()\"\n", false),
        ("@@ -1,2 +1 @@\n-    @Test\n", false),
        ("@@ -1,3 +1 @@\n-    #[test]\n-    fn removed() {}\n", false),
        (
            "@@ -1,2 +1,3 @@\n #[test]\n fn kept() {}\n+// comment\n",
            false,
        ),
    ] {
        c.check(
            has(&["src/lib.rs"], patch) == adds,
            format!("a patch must count as adding a Rust or Swift test = {adds}:\n{patch}"),
        );
    }

    // The broker: a fix with no test is refused and changes nothing; adding a test unblocks it.
    let run = council_awaiting_fix("a5-fix-test-file");
    let head1 = run.head();
    let fix_head = run.land(
        &[("src/lib.rs", "pub fn v() -> u32 { 3 }\n")],
        "fix without test",
    );
    let since = run.last_seq();
    let res = run.broker.start_council_fix_round(&run.coord, None);
    let text = res
        .as_ref()
        .err()
        .map(ToString::to_string)
        .unwrap_or_default();
    c.check(
        res.is_err() && text.to_ascii_lowercase().contains("regression test"),
        format!("a fix round whose change has no test must be refused asking for a regression test, got {res:?}"),
    );
    c.check(
        run.state().is_some_and(|s| s.fix_round == 0 && s.head_sha == head1)
            && run.wakeups_for(J1, since).is_empty(),
        format!("a refused fix round must leave the council on {head1} at round 0 and wake no judge (fix is {fix_head})"),
    );
    run.land(
        &[("tests/v_regression.rs", "#[test]\nfn v_is_three() {}\n")],
        "add regression test",
    );
    let res = run.broker.start_council_fix_round(&run.coord, None);
    c.check(
        res.as_ref()
            .is_ok_and(|d| d.fix_round == 1 && d.head_sha == run.head()),
        format!(
            "with a regression test in prev_head..HEAD the fix round must start as round 1, got {:?}",
            res.map_err(|e| e.to_string())
        ),
    );
    drop(run);

    // A `#[test]` added inside a source file counts too.
    let run = council_awaiting_fix("a5-fix-inline-test");
    run.land(
        &[(
            "src/lib.rs",
            "pub fn v() -> u32 { 3 }\n\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn v_is_three() {\n        assert_eq!(super::v(), 3);\n    }\n}\n",
        )],
        "fix with inline test",
    );
    let res = run.broker.start_council_fix_round(&run.coord, None);
    assert!(
        res.is_ok(),
        "a fix that adds an inline #[test] starts the fix round: {:?}",
        res.map_err(|e| e.to_string())
    );
    c.finish();
}
