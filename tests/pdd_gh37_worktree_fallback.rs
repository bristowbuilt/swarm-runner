//! PDD Layer 1 stateful proof suite for T2 (`campaign-t2-gh-37-worktree-failure-builde`, GH #37):
//! - INV-1: Pure policy enforces worktree isolation for Builder/Tester in git repos unless consented.
//! - INV-2: `SwarmBroker` refuses `WorkspaceMode::Inherit` for Builder/Tester without explicit user
//!   approval via Decision Card (never Advisor-bypassable, never granted by deny/dismiss).
//! - INV-3: `git::create_worktree` failure deletes newly created orphan branches (while preserving
//!   pre-existing branches), and failed `SwarmBroker::add_worker` leaves zero orphan `swarm/*` refs.
//! - INV-4: Failed Mechanic attempts (worktree failure or setup failure) persist a `Failed`
//!   `MechanicRun` in `mechanic_runs` with a chat card and zero orphan `mechanic/*` branches.
//! - INV-5: Pure fallback PR safety state machine, merge-commit advisory note, and consent parser.
//! - INV-6: Consented fallback completion creates `swarm/<run>-<slug>` with exact run commits,
//!   pushes it, opens PR with `Closes #N` for each linked issue, and advises a merge commit.
//! - INV-7: Unsafe fallback HEAD (non-run commits, dirty tree, or no consent) refuses push and
//!   fails loudly in both `RunRecord.summary` and an `AwaitingUser` Decision Card with manual action.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::too_many_lines,
    reason = "PDD proof suite uses explicit assertions and counterexample diagnostics"
)]

use std::fs;
use std::net::SocketAddr;
use std::path::Path;
use std::process::Command;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering},
};
use std::time::Duration;

use axum::{
    Json, Router, extract::State, http::Method, http::StatusCode, http::Uri,
    routing::any as any_route,
};
use proptest::{prelude::*, test_runner::RngSeed};
use serde_json::{Value, json};
use tempfile::TempDir;

use swarm_runner::adapters::broker::{AddWorkerParams, SwarmBroker};
use swarm_runner::adapters::config::{ModelsConfig, save_global_models_config};
use swarm_runner::adapters::drivers::{BoxTurnFuture, TurnExecutor, TurnOutcome, TurnRequest};
use swarm_runner::adapters::git;
use swarm_runner::adapters::hub::lifecycle::github_pr::run_post_completion_pr_hook;
use swarm_runner::adapters::hub::{AdvisorStore, RunRecord, SwarmHub};
use swarm_runner::adapters::integrations::IntegrationEndpoints;
use swarm_runner::adapters::secrets::set_secret;
use swarm_runner::core::error::CoreError;
use swarm_runner::core::escalation::{
    EscalationStatus, PR_FALLBACK_BLOCKED_MARKER, PR_FALLBACK_PUSH_OPTION,
    WORKTREE_FALLBACK_APPROVE_OPTION, WORKTREE_FALLBACK_DENY_OPTION, WORKTREE_FALLBACK_MARKER,
    is_pr_fallback_blocked_escalation, is_worktree_fallback_escalation,
    worktree_fallback_resolution_grants_consent,
};
use swarm_runner::core::github::build_swarm_pr_branch;
use swarm_runner::core::integrations::{
    ExternalIssueLink, GitHubRepoBinding, IntegrationProvider, RepoIntegrationsConfig,
};
use swarm_runner::core::mechanic::MechanicStatus;
use swarm_runner::core::policy::{
    FallbackPrContext, FallbackPrDecision, FallbackPrUnsafeReason, authorize_workspace_mode,
    evaluate_fallback_pr_safety, format_local_base_merge_advice, role_requires_worktree,
};
use swarm_runner::core::types::{MemberName, ProofTier, RoleId, WorkflowMode, WorkspaceMode};

const SEED_POLICY: RngSeed = RngSeed::Fixed(0x0037_0001_2026_0001);
const SEED_FALLBACK_PR: RngSeed = RngSeed::Fixed(0x0037_0002_2026_0002);
const SEED_ORPHAN_BRANCH: RngSeed = RngSeed::Fixed(0x0037_0003_2026_0003);

#[derive(Debug, Default)]
struct NoopExec;

impl TurnExecutor for NoopExec {
    fn execute_turn(&self, _: TurnRequest) -> BoxTurnFuture<'_> {
        let out = TurnOutcome {
            session_id: None,
            final_text: "ok".to_owned(),
            quota_exhausted: false,
        };
        Box::pin(async move { Ok(out) })
    }
}

fn run_git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .expect("spawn git");
    assert!(
        out.status.success(),
        "git {:?} failed in {}:\nstdout: {}\nstderr: {}",
        args,
        dir.display(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

fn init_git_repo(dir: &Path, bare_origin: Option<&Path>) -> String {
    fs::create_dir_all(dir).expect("create repo dir");
    run_git(dir, &["init", "-q", "-b", "main"]);
    run_git(dir, &["config", "user.email", "pdd-gh37@local"]);
    run_git(dir, &["config", "user.name", "PDD GH37"]);
    fs::write(dir.join("README.md"), "# GH-37 Test Repo\n").expect("write readme");
    run_git(dir, &["add", "."]);
    run_git(dir, &["commit", "-q", "-m", "initial commit"]);
    if let Some(bare) = bare_origin {
        fs::create_dir_all(bare).expect("create bare dir");
        run_git(bare, &["init", "--bare", "-q"]);
        let bare_str = bare.display().to_string();
        run_git(dir, &["remote", "add", "origin", &bare_str]);
        run_git(dir, &["push", "-q", "-u", "origin", "main"]);
    }
    git::head_sha(dir).expect("initial head sha")
}

fn commit_file(dir: &Path, rel: &str, contents: &str, msg: &str) -> String {
    let target = dir.join(rel);
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent).expect("create parent dirs");
    }
    fs::write(&target, contents).expect("write commit file");
    run_git(dir, &["add", rel]);
    run_git(dir, &["commit", "-q", "-m", msg]);
    git::head_sha(dir).expect("commit head sha")
}

fn worker_params(name: &str, role: RoleId, workspace: WorkspaceMode) -> AddWorkerParams {
    AddWorkerParams {
        name: name.to_owned(),
        role,
        brief: format!("work for {name}"),
        model: None,
        workspace,
        channels: vec!["main".to_owned()],
        fork: None,
        owned_paths: Vec::new(),
    }
}

fn make_run_record(run_id: &str, title: &str, run_dir: &Path) -> RunRecord {
    RunRecord {
        run_id: run_id.to_owned(),
        title: title.to_owned(),
        goal: format!("Goal for {title}"),
        run_dir: run_dir.to_string_lossy().into_owned(),
        proof_tier: ProofTier::Stateful,
        workflow_mode: WorkflowMode::Standard,
        status: "completed".to_owned(),
        started_at_utc: "2026-12-09T00:00:00Z".to_owned(),
        finished_at_utc: Some("2026-12-09T00:10:00Z".to_owned()),
        summary: "Swarm completed.".to_owned(),
    }
}

fn link_github_issue(store: &AdvisorStore, run_id: &str, number: u64) {
    let link = ExternalIssueLink {
        id: format!("lnk-gh-{run_id}-{number}"),
        provider: IntegrationProvider::GitHub,
        external_id: number.to_string(),
        key: format!("#{number}"),
        title: format!("Issue #{number}"),
        url: format!("https://github.com/acme/demo/issues/{number}"),
        brief_id: Some(format!("brief-{number}")),
        run_id: Some(run_id.to_owned()),
        pr_number: None,
        pr_url: None,
        created_at_utc: "2026-12-09T00:00:00Z".to_owned(),
        updated_at_utc: "2026-12-09T00:00:00Z".to_owned(),
    };
    store
        .upsert_external_issue_link(&link)
        .expect("upsert external issue link");
}

#[derive(Debug, Default)]
struct MockPrServerState {
    post_pulls_hits: AtomicUsize,
    last_head: Mutex<String>,
    last_base: Mutex<String>,
    last_body: Mutex<String>,
}

async fn mock_github_pr_handler(
    State(st): State<Arc<MockPrServerState>>,
    method: Method,
    uri: Uri,
    raw_body: String,
) -> (StatusCode, Json<Value>) {
    if method == Method::POST && uri.path() == "/repos/acme/demo/pulls" {
        st.post_pulls_hits.fetch_add(1, Ordering::SeqCst);
        let parsed: Value = serde_json::from_str(&raw_body).unwrap_or(Value::Null);
        let head = parsed["head"].as_str().unwrap_or("").to_owned();
        let base = parsed["base"].as_str().unwrap_or("main").to_owned();
        let title = parsed["title"].as_str().unwrap_or("PR").to_owned();
        let body = parsed["body"].as_str().unwrap_or("").to_owned();
        let draft = parsed["draft"].as_bool().unwrap_or(true);
        *st.last_head.lock().expect("lock head") = head.clone();
        *st.last_base.lock().expect("lock base") = base.clone();
        *st.last_body.lock().expect("lock body") = body.clone();
        return (
            StatusCode::CREATED,
            Json(json!({
                "number": 101,
                "title": title,
                "body": body,
                "state": "open",
                "draft": draft,
                "merged": false,
                "mergeable_state": "clean",
                "head": { "ref": head, "sha": "deadbeef1234" },
                "base": { "ref": base },
                "html_url": "https://github.com/acme/demo/pull/101",
                "user": { "login": "swarm-bot" },
                "additions": 4,
                "deletions": 0,
                "changed_files": 2,
                "created_at": "2026-12-09T00:00:00Z",
                "updated_at": "2026-12-09T00:00:00Z"
            })),
        );
    }
    (
        StatusCode::NOT_FOUND,
        Json(json!({ "message": format!("unmocked {} {}", method, uri.path()) })),
    )
}

async fn spawn_mock_github_server() -> (
    Arc<MockPrServerState>,
    IntegrationEndpoints,
    tokio::task::JoinHandle<()>,
) {
    let state = Arc::new(MockPrServerState::default());
    let listener = tokio::net::TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0)))
        .await
        .expect("bind mock github listener");
    let addr = listener.local_addr().expect("mock local addr");
    let app = Router::new()
        .fallback(any_route(mock_github_pr_handler))
        .with_state(Arc::clone(&state));
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    let endpoints =
        IntegrationEndpoints::new(format!("http://{addr}"), format!("http://{addr}/graphql"));
    (state, endpoints, handle)
}

fn arb_role() -> impl Strategy<Value = RoleId> {
    prop_oneof![
        Just(RoleId::Coordinator),
        Just(RoleId::SpecAuthor),
        Just(RoleId::SpecChallenger),
        Just(RoleId::Builder),
        Just(RoleId::Tester),
        Just(RoleId::Reviewer),
        Just(RoleId::SeamReviewer),
        Just(RoleId::Challenger),
        Just(RoleId::VisualCritic),
        Just(RoleId::Qa),
        Just(RoleId::FormalVerifier),
        Just(RoleId::Mechanic),
        Just(RoleId::Helper),
        Just(RoleId::Scout),
    ]
}

fn arb_workspace() -> impl Strategy<Value = WorkspaceMode> {
    prop_oneof![
        Just(WorkspaceMode::Inherit),
        Just(WorkspaceMode::Share),
        Just(WorkspaceMode::Branch),
    ]
}

#[test]
fn inv1_workspace_isolation_policy_property() {
    let coord = MemberName::coordinator();
    let cfg = ProptestConfig {
        cases: 256,
        rng_seed: SEED_POLICY,
        failure_persistence: None,
        ..ProptestConfig::default()
    };
    let mut runner = proptest::test_runner::TestRunner::new(cfg);
    runner
        .run(
            &(arb_role(), arb_workspace(), any::<bool>(), any::<bool>()),
            |(role, workspace, is_git_repo, inherit_consented)| {
                let requires = matches!(role, RoleId::Builder | RoleId::Tester);
                prop_assert_eq!(role_requires_worktree(role), requires);

                let res = authorize_workspace_mode(
                    &coord,
                    role,
                    workspace,
                    is_git_repo,
                    inherit_consented,
                );
                let must_refuse = is_git_repo
                    && workspace == WorkspaceMode::Inherit
                    && requires
                    && !inherit_consented;
                if must_refuse {
                    prop_assert!(
                        matches!(res, Err(CoreError::PermissionDenied { .. })),
                        "expected PermissionDenied for role={role:?} workspace={workspace:?} git={is_git_repo} consented={inherit_consented}, got {res:?}"
                    );
                } else {
                    prop_assert!(
                        res.is_ok(),
                        "expected Ok for role={role:?} workspace={workspace:?} git={is_git_repo} consented={inherit_consented}, got {res:?}"
                    );
                }
                Ok(())
            },
        )
        .expect("INV-1 workspace isolation policy property");
}

#[test]
fn inv2_broker_refuses_inherit_builder_and_tester_until_owner_approves_card() {
    let tmp = TempDir::new().expect("tempdir");
    let home = tmp.path().join("hub");
    let repo_dir = tmp.path().join("repo");
    init_git_repo(&repo_dir, None);

    let hub = Arc::new(SwarmHub::open(home, Arc::new(NoopExec)).expect("open hub"));
    let reg = hub.register_repo(&repo_dir).expect("register repo");
    let store = AdvisorStore::open(&repo_dir).expect("open store");
    let coord = MemberName::coordinator();

    // Run 1: deny and advisor bypass must NEVER unlock inherit mode.
    let run_deny = "run-gh37-deny";
    let run_deny_dir = repo_dir.join(".swarm/runs").join(run_deny);
    let (broker_deny, _) = SwarmBroker::open_with_models_config(
        repo_dir.clone(),
        run_deny_dir.clone(),
        ModelsConfig::default(),
    )
    .expect("open broker deny");
    store
        .upsert_run_record(&make_run_record(run_deny, "Deny Test", &run_deny_dir))
        .expect("upsert deny run");

    assert!(
        !broker_deny
            .has_inherit_workspace_consent()
            .expect("consent read")
    );
    assert!(
        broker_deny
            .add_worker(
                &coord,
                worker_params("builder-1", RoleId::Builder, WorkspaceMode::Inherit)
            )
            .is_err(),
        "Builder with Inherit must be refused without user consent"
    );
    assert!(
        broker_deny
            .add_worker(
                &coord,
                worker_params("tester-1", RoleId::Tester, WorkspaceMode::Inherit)
            )
            .is_err(),
        "Tester with Inherit must be refused without user consent"
    );
    let members = broker_deny.list_members().expect("list members");
    assert!(
        !members
            .iter()
            .any(|m| m.name.as_str() == "builder-1" || m.name.as_str() == "tester-1"),
        "refused workers must not be inserted into run.db"
    );

    // Read-only / verifier roles still work in Inherit mode without consent.
    broker_deny
        .add_worker(
            &coord,
            worker_params("rev-1", RoleId::Reviewer, WorkspaceMode::Inherit),
        )
        .expect("Reviewer with Inherit must remain allowed");
    broker_deny
        .add_worker(
            &coord,
            worker_params("scout-1", RoleId::Scout, WorkspaceMode::Inherit),
        )
        .expect("Scout with Inherit must remain allowed");

    // Raise Decision Card for worktree failure; deduplicates on repeated calls.
    let esc1 = hub
        .ensure_worktree_fallback_escalation(
            &reg.id,
            run_deny,
            "fatal: could not create leading directories",
        )
        .expect("ensure worktree fallback escalation");
    let esc1_dup = hub
        .ensure_worktree_fallback_escalation(
            &reg.id,
            run_deny,
            "fatal: could not create leading directories",
        )
        .expect("deduplicate worktree fallback escalation");
    assert_eq!(esc1.id, esc1_dup.id, "must deduplicate open fallback card");
    assert_eq!(esc1.status, EscalationStatus::AwaitingUser);
    assert!(is_worktree_fallback_escalation(&esc1));
    assert!(esc1.coordinator_summary.contains(WORKTREE_FALLBACK_MARKER));
    assert!(
        esc1.options
            .iter()
            .any(|o| o.label == WORKTREE_FALLBACK_APPROVE_OPTION),
        "card must offer explicit approve option"
    );
    assert!(
        esc1.options
            .iter()
            .any(|o| o.label == WORKTREE_FALLBACK_DENY_OPTION),
        "card must offer explicit deny option"
    );

    // Advisor MUST NOT be allowed to resolve the owner's consent card.
    assert!(
        hub.resolve_escalation_by_advisor(
            &reg.id,
            &esc1.id,
            WORKTREE_FALLBACK_APPROVE_OPTION,
            None,
        )
        .is_err(),
        "Advisor must never bypass owner consent on worktree fallback card"
    );
    assert!(
        !broker_deny
            .has_inherit_workspace_consent()
            .expect("still unconsented")
    );

    // Owner denies fallback -> consent stays false and Builder stays refused.
    hub.resolve_escalation_by_user(
        &reg.id,
        &esc1.id,
        None,
        Some(WORKTREE_FALLBACK_DENY_OPTION),
        None,
        false,
    )
    .expect("user denies fallback");
    assert!(
        !broker_deny
            .has_inherit_workspace_consent()
            .expect("denied consent")
    );
    assert!(
        broker_deny
            .add_worker(
                &coord,
                worker_params("builder-1", RoleId::Builder, WorkspaceMode::Inherit)
            )
            .is_err(),
        "Builder must stay refused after owner denies fallback"
    );

    // Run 2: dismissing ("Let Swarm Decide") must NOT grant consent either.
    let run_dismiss = "run-gh37-dismiss";
    let run_dismiss_dir = repo_dir.join(".swarm/runs").join(run_dismiss);
    let (broker_dismiss, _) = SwarmBroker::open_with_models_config(
        repo_dir.clone(),
        run_dismiss_dir.clone(),
        ModelsConfig::default(),
    )
    .expect("open broker dismiss");
    store
        .upsert_run_record(&make_run_record(
            run_dismiss,
            "Dismiss Test",
            &run_dismiss_dir,
        ))
        .expect("upsert dismiss run");
    let esc_dismiss = hub
        .ensure_worktree_fallback_escalation(&reg.id, run_dismiss, "worktree locked")
        .expect("ensure dismiss card");
    hub.dismiss_escalation(&reg.id, &esc_dismiss.id, None)
        .expect("dismiss card");
    assert!(
        !broker_dismiss
            .has_inherit_workspace_consent()
            .expect("dismiss must not consent")
    );
    assert!(
        broker_dismiss
            .add_worker(
                &coord,
                worker_params("builder-1", RoleId::Builder, WorkspaceMode::Inherit)
            )
            .is_err(),
        "Dismissing must not allow silent inherit fallback"
    );

    // Run 3: explicit owner approval grants persistent consent and unlocks Builder & Tester.
    let run_ok = "run-gh37-approve";
    let run_ok_dir = repo_dir.join(".swarm/runs").join(run_ok);
    let (broker_ok, _) = SwarmBroker::open_with_models_config(
        repo_dir.clone(),
        run_ok_dir.clone(),
        ModelsConfig::default(),
    )
    .expect("open broker approve");
    store
        .upsert_run_record(&make_run_record(run_ok, "Approve Test", &run_ok_dir))
        .expect("upsert approve run");
    let esc_ok = hub
        .ensure_worktree_fallback_escalation(&reg.id, run_ok, "path too long")
        .expect("ensure approve card");
    hub.resolve_escalation_by_user(
        &reg.id,
        &esc_ok.id,
        None,
        Some(WORKTREE_FALLBACK_APPROVE_OPTION),
        None,
        false,
    )
    .expect("user approves fallback");

    assert!(
        broker_ok
            .has_inherit_workspace_consent()
            .expect("consented"),
        "owner approval must persist inherit consent on run broker"
    );
    // Re-opening the broker from disk preserves consent across restarts/resumes.
    let (reopened, _) =
        SwarmBroker::open_with_models_config(repo_dir.clone(), run_ok_dir, ModelsConfig::default())
            .expect("reopen broker");
    assert!(
        reopened
            .has_inherit_workspace_consent()
            .expect("persisted consent")
    );
    reopened
        .add_worker(
            &coord,
            worker_params("builder-1", RoleId::Builder, WorkspaceMode::Inherit),
        )
        .expect("Builder with Inherit allowed after explicit owner consent");
    reopened
        .add_worker(
            &coord,
            worker_params("tester-1", RoleId::Tester, WorkspaceMode::Inherit),
        )
        .expect("Tester with Inherit allowed after explicit owner consent");
}

#[tokio::test]
async fn inv2b_live_run_worktree_failure_automatically_raises_owner_decision_card() {
    let tmp = TempDir::new().expect("tempdir");
    let home = tmp.path().join("hub");
    save_global_models_config(&home, &ModelsConfig::default()).expect("save default models");
    let repo_dir = tmp.path().join("repo");
    init_git_repo(&repo_dir, None);

    let hub = Arc::new(SwarmHub::open(home, Arc::new(NoopExec)).expect("open hub"));
    let reg = hub.register_repo(&repo_dir).expect("register repo");
    let brief = hub
        .create_brief_proposal(
            &reg.id,
            "Live worktree failure test",
            "Verify worktree failure raises an owner Decision Card automatically.",
            &[],
            ProofTier::Stateful,
        )
        .expect("create brief");
    let run = hub
        .launch_brief(&reg.id, &brief.id, None, None, None)
        .expect("launch live run");
    let broker = hub
        .active_swarm(&reg.id)
        .expect("active swarm after launch")
        .broker;

    // Block git worktree creation identically to GH #37.
    fs::write(repo_dir.join(".git").join("worktrees"), "blocked\n").expect("block .git/worktrees");

    let coord = MemberName::coordinator();
    // 1. Real Share spawn fails and leaves zero orphan swarm/* branches.
    let share_err = broker
        .add_worker(
            &coord,
            worker_params("builder-1", RoleId::Builder, WorkspaceMode::Share),
        )
        .expect_err("Share worktree add must fail when .git/worktrees is blocked");
    assert!(
        !share_err.to_string().trim().is_empty(),
        "Share failure must return a non-empty error"
    );
    let orphan_branches =
        git::list_local_branches(&repo_dir, "refs/heads/swarm/").expect("list swarm branches");
    assert!(
        orphan_branches.is_empty(),
        "failed Share spawn must leave zero orphan swarm/* branches, found: {orphan_branches:?}"
    );

    // 2. Coordinator retries with Inherit -> refused with a clear message telling it a decision
    //    card / owner approval was raised so it waits instead of retrying.
    let inherit_err = broker
        .add_worker(
            &coord,
            worker_params("builder-1", RoleId::Builder, WorkspaceMode::Inherit),
        )
        .expect_err("Inherit Builder add must be refused without owner consent")
        .to_string();
    let lower_err = inherit_err.to_ascii_lowercase();
    assert!(
        (lower_err.contains("card")
            || lower_err.contains("decision")
            || lower_err.contains("escalation"))
            && (lower_err.contains("owner")
                || lower_err.contains("user")
                || lower_err.contains("consent")
                || lower_err.contains("approv")),
        "Inherit refusal must tell the coordinator an owner decision card was raised so it waits instead of retrying; got: {inherit_err}"
    );

    // 3. Without calling `ensure_worktree_fallback_escalation` manually, the live Hub escalation
    //    listener must automatically persist exactly one AwaitingUser [worktree-fallback] card.
    let store = AdvisorStore::open(&repo_dir).expect("open advisor store");
    let mut cards = Vec::new();
    for _ in 0..80 {
        cards = store
            .list_escalations()
            .expect("list escalations")
            .into_iter()
            .filter(|e| e.run_id == run.run_id && is_worktree_fallback_escalation(e))
            .collect();
        if !cards.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(
        cards.len(),
        1,
        "live worktree failure + inherit refusal must automatically produce exactly one [worktree-fallback] card without manual Hub calls"
    );
    let card = &cards[0];
    assert_eq!(card.status, EscalationStatus::AwaitingUser);
    assert!(card.coordinator_summary.contains(WORKTREE_FALLBACK_MARKER));
    assert!(
        card.user_title
            .as_deref()
            .is_some_and(|t| !t.trim().is_empty()),
        "auto-raised card must have a user-facing title"
    );
    assert!(
        card.user_summary
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty()),
        "auto-raised card must have a user-facing summary"
    );
    assert!(
        card.options
            .iter()
            .any(|o| o.label == WORKTREE_FALLBACK_APPROVE_OPTION),
        "auto-raised card must offer explicit approve option"
    );
    assert!(
        card.options
            .iter()
            .any(|o| o.label == WORKTREE_FALLBACK_DENY_OPTION),
        "auto-raised card must offer explicit deny option"
    );

    // 4. Advisor cannot bypass; owner approval unlocks Builder Inherit on the live run.
    assert!(
        hub.resolve_escalation_by_advisor(
            &reg.id,
            &card.id,
            WORKTREE_FALLBACK_APPROVE_OPTION,
            None,
        )
        .is_err(),
        "Advisor must not bypass auto-raised worktree-fallback card"
    );
    hub.resolve_escalation_by_user(
        &reg.id,
        &card.id,
        None,
        Some(WORKTREE_FALLBACK_APPROVE_OPTION),
        None,
        false,
    )
    .expect("owner approves auto-raised worktree-fallback card");
    assert!(
        broker
            .has_inherit_workspace_consent()
            .expect("live consent")
    );
    broker
        .add_worker(
            &coord,
            worker_params("builder-1", RoleId::Builder, WorkspaceMode::Inherit),
        )
        .expect("Builder Inherit succeeds once owner approves auto-raised card");

    let _ = hub.stop_active_swarm(&reg.id);
}

#[test]
fn inv3_worktree_add_failure_deletes_orphan_branch_and_preserves_existing_branches() {
    let tmp = TempDir::new().expect("tempdir");
    let repo_dir = tmp.path().join("repo");
    init_git_repo(&repo_dir, None);

    // Create a pre-existing branch that must NEVER be deleted when create_worktree fails on collision.
    run_git(&repo_dir, &["branch", "swarm/preexisting-keep"]);
    assert!(git::branch_exists(&repo_dir, "swarm/preexisting-keep"));

    // Regular file blocks leading directory creation -> git creates branch first, then fails.
    fs::write(repo_dir.join("blocker"), "not a directory\n").expect("write blocker file");

    let cfg = ProptestConfig {
        cases: 8,
        rng_seed: SEED_ORPHAN_BRANCH,
        failure_persistence: None,
        ..ProptestConfig::default()
    };
    let mut runner = proptest::test_runner::TestRunner::new(cfg);
    runner
        .run(&"[a-z0-9]{4,10}", |slug| {
            let branch = format!("swarm/orphan-{slug}");
            let bad_wt = repo_dir.join("blocker").join(&slug);
            let res = git::create_worktree(&repo_dir, &bad_wt, &branch);
            prop_assert!(
                res.is_err(),
                "expected create_worktree failure for {branch}"
            );
            prop_assert!(
                !git::branch_exists(&repo_dir, &branch),
                "orphan branch '{branch}' must be deleted when git worktree add fails"
            );
            Ok(())
        })
        .expect("INV-3 orphan branch cleanup property");

    // Pre-existing branch collision must fail AND preserve the pre-existing branch.
    let dup_res = git::create_worktree(
        &repo_dir,
        &repo_dir.join("wt-dup"),
        "swarm/preexisting-keep",
    );
    assert!(dup_res.is_err(), "duplicate branch must fail");
    assert!(
        git::branch_exists(&repo_dir, "swarm/preexisting-keep"),
        "create_worktree failure must never delete a branch that existed before the call"
    );

    // End-to-end broker check: block `.git/worktrees` with a regular file (exact GH #37 failure).
    let repo2 = tmp.path().join("repo-broker");
    init_git_repo(&repo2, None);
    fs::write(repo2.join(".git").join("worktrees"), "blocked\n").expect("block .git/worktrees");
    let (broker, _) = SwarmBroker::open_with_models_config(
        repo2.clone(),
        repo2.join(".swarm/runs/run-wt-fail"),
        ModelsConfig::default(),
    )
    .expect("open broker");
    let add_res = broker.add_worker(
        &MemberName::coordinator(),
        worker_params("builder-1", RoleId::Builder, WorkspaceMode::Share),
    );
    assert!(
        add_res.is_err(),
        "Share add must fail when worktrees are blocked"
    );
    let swarm_branches =
        git::list_local_branches(&repo2, "refs/heads/swarm/").expect("list swarm branches");
    assert!(
        swarm_branches.is_empty(),
        "failed broker worktree spawn must leave zero orphan swarm/* branches, found: {swarm_branches:?}"
    );
    assert!(
        !broker
            .list_members()
            .expect("members")
            .iter()
            .any(|m| m.name.as_str() == "builder-1"),
        "failed broker spawn must not insert a member"
    );
}

#[tokio::test]
async fn inv4_failed_mechanic_worktree_records_failed_run_and_deletes_orphan_branch() {
    let tmp = TempDir::new().expect("tempdir");
    let home = tmp.path().join("hub");
    let repo_dir = tmp.path().join("repo");
    init_git_repo(&repo_dir, None);

    let hub = Arc::new(SwarmHub::open(home, Arc::new(NoopExec)).expect("open hub"));
    let reg = hub.register_repo(&repo_dir).expect("register repo");

    // Case 1: `.git/worktrees` blocked -> `git worktree add` creates `mechanic/*` then fails.
    fs::write(repo_dir.join(".git").join("worktrees"), "not a dir\n")
        .expect("block .git/worktrees");
    let res1 = hub
        .dispatch_mechanic(
            &reg.id,
            "Fix README typo",
            "Fix typo in README.md",
            &["README.md".to_owned()],
            false,
        )
        .await;
    if let Ok(ref run) = res1 {
        assert_eq!(run.status, MechanicStatus::Failed);
        assert!(run.error.as_deref().is_some_and(|e| !e.trim().is_empty()));
        assert!(run.finished_at_utc.is_some());
    }

    let store = AdvisorStore::open(&repo_dir).expect("open store");
    let runs = store.list_mechanic_runs(10).expect("list mechanic runs");
    assert_eq!(
        runs.len(),
        1,
        "failed Mechanic worktree attempt must be recorded in mechanic_runs"
    );
    assert_eq!(runs[0].title, "Fix README typo");
    assert_eq!(runs[0].status, MechanicStatus::Failed);
    assert!(
        runs[0]
            .error
            .as_deref()
            .is_some_and(|e| !e.trim().is_empty()),
        "failed Mechanic run must capture non-empty error"
    );
    assert!(runs[0].finished_at_utc.is_some());

    let snap = hub.repo_snapshot(&reg.id).expect("repo snapshot");
    assert_eq!(snap.mechanic_runs.len(), 1);
    assert_eq!(snap.mechanic_runs[0].status, MechanicStatus::Failed);
    assert!(
        snap.messages.iter().any(|m| {
            m.card_type.as_deref() == Some("mechanic")
                && m.card_id.as_deref() == Some(runs[0].id.as_str())
        }),
        "failed Mechanic attempt must surface a mechanic card in Advisor chat"
    );

    let orphan_mech_branches = git::list_local_branches(&repo_dir, "refs/heads/mechanic/")
        .expect("list mechanic branches");
    assert!(
        orphan_mech_branches.is_empty(),
        "failed Mechanic must leave zero orphan mechanic/* branches, found: {orphan_mech_branches:?}"
    );

    // Case 2: `.swarm/mechanics` itself blocked -> failure before `create_worktree` is also recorded.
    let _ = fs::remove_file(repo_dir.join(".git").join("worktrees"));
    let mech_parent = repo_dir.join(".swarm").join("mechanics");
    let _ = fs::remove_dir_all(&mech_parent);
    fs::write(&mech_parent, "blocked file\n").expect("block .swarm/mechanics");

    let res2 = hub
        .dispatch_mechanic(
            &reg.id,
            "Second failed mechanic",
            "Update README.md",
            &["README.md".to_owned()],
            false,
        )
        .await;
    if let Ok(ref run) = res2 {
        assert_eq!(run.status, MechanicStatus::Failed);
        assert!(run.error.as_deref().is_some_and(|e| !e.trim().is_empty()));
    }
    let runs2 = store
        .list_mechanic_runs(10)
        .expect("list mechanic runs after case 2");
    assert_eq!(
        runs2.len(),
        2,
        "pre-worktree directory setup failure must also record a Failed MechanicRun"
    );
    assert!(
        runs2
            .iter()
            .any(|r| r.title == "Second failed mechanic" && r.status == MechanicStatus::Failed),
        "second failed attempt must be recorded with MechanicStatus::Failed"
    );
}

#[test]
fn inv5_fallback_pr_safety_and_consent_parsing_properties() {
    let cfg = ProptestConfig {
        cases: 256,
        rng_seed: SEED_FALLBACK_PR,
        failure_persistence: None,
        ..ProptestConfig::default()
    };
    let mut runner = proptest::test_runner::TestRunner::new(cfg);

    let opt_sha = prop_oneof![
        Just(None),
        Just(Some(String::new())),
        Just(Some("aaa1111".to_owned())),
        Just(Some("bbb2222".to_owned())),
    ];
    let opt_branch = prop_oneof![
        Just(None),
        Just(Some("main".to_owned())),
        Just(Some("other".to_owned())),
    ];
    let commits_strat = prop::collection::vec("[0-9a-f]{7}", 0..4);

    runner
        .run(
            &(
                any::<bool>(),
                opt_sha.clone(),
                opt_sha,
                any::<bool>(),
                any::<bool>(),
                opt_branch.clone(),
                opt_branch,
                commits_strat.clone(),
                commits_strat,
            ),
            |(
                inherit_consented,
                run_start_sha,
                current_head_sha,
                start_is_ancestor_of_head,
                working_tree_dirty,
                current_branch,
                run_base_branch,
                commits_since_start,
                non_run_commits,
            )| {
                let ctx = FallbackPrContext {
                    inherit_consented,
                    run_start_sha: run_start_sha.clone(),
                    current_head_sha: current_head_sha.clone(),
                    start_is_ancestor_of_head,
                    working_tree_dirty,
                    current_branch: current_branch.clone(),
                    run_base_branch: run_base_branch.clone(),
                    commits_since_start: commits_since_start.clone(),
                    non_run_commits: non_run_commits.clone(),
                };
                let decision = evaluate_fallback_pr_safety(&ctx);
                if !inherit_consented {
                    prop_assert_eq!(decision, FallbackPrDecision::NotConsented);
                    return Ok(());
                }
                let start_ok = run_start_sha
                    .as_deref()
                    .is_some_and(|s| !s.trim().is_empty());
                let head_ok = current_head_sha
                    .as_deref()
                    .is_some_and(|s| !s.trim().is_empty());
                let unsafe_reason = match &decision {
                    FallbackPrDecision::Unsafe { reason, .. } => Some(*reason),
                    _ => None,
                };
                if !start_ok {
                    prop_assert_eq!(
                        unsafe_reason,
                        Some(FallbackPrUnsafeReason::MissingRunStartSha),
                        "expected MissingRunStartSha, got {:?}",
                        decision
                    );
                } else if !head_ok {
                    prop_assert_eq!(
                        unsafe_reason,
                        Some(FallbackPrUnsafeReason::MissingHeadSha),
                        "expected MissingHeadSha, got {:?}",
                        decision
                    );
                } else if working_tree_dirty {
                    prop_assert_eq!(
                        unsafe_reason,
                        Some(FallbackPrUnsafeReason::DirtyWorkingTree),
                        "expected DirtyWorkingTree, got {:?}",
                        decision
                    );
                } else if current_branch.is_none()
                    || (run_base_branch.is_some() && current_branch != run_base_branch)
                {
                    prop_assert_eq!(
                        unsafe_reason,
                        Some(FallbackPrUnsafeReason::BranchChangedOrDetached),
                        "expected BranchChangedOrDetached, got {:?}",
                        decision
                    );
                } else if !start_is_ancestor_of_head {
                    prop_assert_eq!(
                        unsafe_reason,
                        Some(FallbackPrUnsafeReason::HeadDivergedFromStart),
                        "expected HeadDivergedFromStart, got {:?}",
                        decision
                    );
                } else if current_head_sha == run_start_sha || commits_since_start.is_empty() {
                    prop_assert_eq!(
                        unsafe_reason,
                        Some(FallbackPrUnsafeReason::NoCommitsSinceStart),
                        "expected NoCommitsSinceStart, got {:?}",
                        decision
                    );
                } else if !non_run_commits.is_empty() {
                    prop_assert_eq!(
                        unsafe_reason,
                        Some(FallbackPrUnsafeReason::NonRunCommitsPresent),
                        "expected NonRunCommitsPresent, got {:?}",
                        decision
                    );
                } else {
                    prop_assert_eq!(
                        decision,
                        FallbackPrDecision::SafeToBranchAndPush {
                            head_sha: current_head_sha.unwrap(),
                            commit_count: commits_since_start.len(),
                        }
                    );
                }
                Ok(())
            },
        )
        .expect("INV-5 fallback PR safety property");

    // Merge-commit-not-squash advisory note property.
    for base in ["main", "master", "develop"] {
        let advice = format_local_base_merge_advice(base);
        let lower = advice.to_ascii_lowercase();
        assert!(
            advice.contains(base),
            "advice must name local base '{base}': {advice}"
        );
        assert!(
            lower.contains("merge commit") && lower.contains("squash"),
            "advice must recommend a merge commit and warn against squash: {advice}"
        );
    }

    // Worktree-fallback consent resolution parser.
    assert!(worktree_fallback_resolution_grants_consent(
        WORKTREE_FALLBACK_APPROVE_OPTION
    ));
    assert!(worktree_fallback_resolution_grants_consent(&format!(
        "  {WORKTREE_FALLBACK_APPROVE_OPTION}  "
    )));
    assert!(!worktree_fallback_resolution_grants_consent(
        WORKTREE_FALLBACK_DENY_OPTION
    ));
    assert!(!worktree_fallback_resolution_grants_consent(""));
    assert!(!worktree_fallback_resolution_grants_consent(
        "User dismissed this escalation"
    ));
}

#[tokio::test]
async fn inv6_consented_fallback_completion_pushes_exact_run_commits_and_opens_pr() {
    let (mock_state, endpoints, server_handle) = spawn_mock_github_server().await;

    let tmp = TempDir::new().expect("tempdir");
    let home = tmp.path().join("hub");
    let repo_dir = tmp.path().join("repo");
    let bare_dir = tmp.path().join("origin.git");
    let start_sha = init_git_repo(&repo_dir, Some(&bare_dir));

    set_secret(&home, "GITHUB_TOKEN", "ghp_test_gh37_consented_token").expect("set secret");
    let hub = Arc::new(SwarmHub::open(home, Arc::new(NoopExec)).expect("open hub"));
    hub.set_integration_endpoints(endpoints);
    let reg = hub.register_repo(&repo_dir).expect("register repo");
    let store = AdvisorStore::open(&repo_dir).expect("open store");
    store
        .save_repo_integrations(&RepoIntegrationsConfig {
            github: Some(GitHubRepoBinding {
                owner: "acme".to_owned(),
                repo: "demo".to_owned(),
                pr_per_swarm: true,
                draft_pr_default: true,
                base_branch: Some("main".to_owned()),
                auto_detected: false,
            }),
            linear: None,
        })
        .expect("save integrations");

    let run_id = "run-gh37-consented";
    let title = "Fix worktree fallback";
    let run_dir = repo_dir.join(".swarm/runs").join(run_id);
    let (broker, _) = SwarmBroker::open_with_models_config(
        repo_dir.clone(),
        run_dir.clone(),
        ModelsConfig::default(),
    )
    .expect("open broker");
    assert_eq!(
        broker.base_sha().expect("base_sha").as_deref(),
        Some(start_sha.as_str())
    );
    store
        .upsert_run_record(&make_run_record(run_id, title, &run_dir))
        .expect("upsert run record");

    // Grant owner consent for inherit fallback and link two issues (#37 and #30).
    broker
        .set_inherit_workspace_consent(true)
        .expect("grant consent");
    let coord = MemberName::coordinator();
    broker
        .add_worker(
            &coord,
            worker_params("builder-1", RoleId::Builder, WorkspaceMode::Inherit),
        )
        .expect("add consented inherit builder");
    broker
        .add_worker(
            &coord,
            worker_params("rev-1", RoleId::Reviewer, WorkspaceMode::Inherit),
        )
        .expect("add reviewer");
    link_github_issue(&store, run_id, 37);
    link_github_issue(&store, run_id, 30);

    // Builder commits two commits directly onto `main` (no swarm branch created locally).
    let c1 = commit_file(&repo_dir, "feat1.txt", "step 1\n", "run commit 1");
    let c2 = commit_file(&repo_dir, "feat2.txt", "step 2\n", "run commit 2");
    let rev = MemberName::parse_any("rev-1").expect("rev name");
    let builder = MemberName::parse_any("builder-1").expect("builder name");
    broker
        .record_qa_signoff(
            &rev,
            Some(&builder),
            true,
            "Verified both run commits",
            "cargo test passed",
            vec!["cargo test".to_owned()],
        )
        .expect("record reviewer signoff");

    let expected_branch = build_swarm_pr_branch(run_id, title);
    assert!(
        !git::branch_exists(&repo_dir, &expected_branch),
        "precondition: swarm branch does not exist before completion hook"
    );

    let outcome =
        run_post_completion_pr_hook(&hub, &reg.id, run_id, title, "All checks passed").await;
    assert!(
        outcome.attempted,
        "hook must attempt PR in consented fallback"
    );
    assert_eq!(
        outcome.pr_number,
        Some(101),
        "expected PR #101 to be opened; notice={:?}",
        outcome.notice
    );
    assert_eq!(
        outcome.pr_url.as_deref(),
        Some("https://github.com/acme/demo/pull/101")
    );
    assert_eq!(mock_state.post_pulls_hits.load(Ordering::SeqCst), 1);

    // Checkout must remain on `main` (never hijacked), while the pushed branch holds exact run commits.
    assert_eq!(git::current_branch(&repo_dir).as_deref(), Some("main"));
    let remote_ref = format!("refs/heads/{expected_branch}");
    let pushed_tip = run_git(&bare_dir, &["rev-parse", "--verify", &remote_ref]);
    assert_eq!(
        pushed_tip, c2,
        "pushed branch tip must equal run completion HEAD"
    );
    let range_output = run_git(
        &bare_dir,
        &["rev-list", &format!("{start_sha}..{remote_ref}")],
    );
    let pushed_commits: Vec<&str> = range_output.lines().collect();
    assert_eq!(
        pushed_commits,
        vec![c2.as_str(), c1.as_str()],
        "pushed branch must contain exactly the run's commits"
    );

    // PR payload checks: head, base, Closes #N for every linked issue, and merge-commit advice.
    assert_eq!(*mock_state.last_head.lock().expect("head"), expected_branch);
    assert_eq!(*mock_state.last_base.lock().expect("base"), "main");
    let pr_body = mock_state.last_body.lock().expect("body").clone();
    assert!(
        pr_body.contains("Closes #37"),
        "PR body missing Closes #37: {pr_body}"
    );
    assert!(
        pr_body.contains("Closes #30"),
        "PR body missing Closes #30: {pr_body}"
    );
    let lower_body = pr_body.to_ascii_lowercase();
    assert!(
        lower_body.contains("merge commit") && lower_body.contains("squash"),
        "PR body must advise a merge commit (not squash) when local main already holds commits: {pr_body}"
    );

    // Both linked issues updated with PR metadata, and zero blocked-PR failure cards raised.
    let links = store.list_external_issue_links().expect("list links");
    for num in ["37", "30"] {
        let link = links
            .iter()
            .find(|l| l.run_id.as_deref() == Some(run_id) && l.external_id == num)
            .expect("linked issue");
        assert_eq!(link.pr_number, Some(101));
    }
    assert!(
        !store
            .list_escalations()
            .expect("list escalations")
            .iter()
            .any(|e| e.run_id == run_id && is_pr_fallback_blocked_escalation(e)),
        "happy path must not create a blocked-PR failure card"
    );

    server_handle.abort();
}

#[tokio::test]
async fn inv7_unsafe_fallback_head_refuses_push_and_fails_loudly_with_decision_card() {
    let (mock_state, endpoints, server_handle) = spawn_mock_github_server().await;

    let tmp = TempDir::new().expect("tempdir");
    let home = tmp.path().join("hub");
    let repo_dir = tmp.path().join("repo");
    let bare_dir = tmp.path().join("origin.git");
    init_git_repo(&repo_dir, Some(&bare_dir));

    set_secret(&home, "GITHUB_TOKEN", "ghp_test_gh37_unsafe_token").expect("set secret");
    let hub = Arc::new(SwarmHub::open(home, Arc::new(NoopExec)).expect("open hub"));
    hub.set_integration_endpoints(endpoints);
    let reg = hub.register_repo(&repo_dir).expect("register repo");
    let store = AdvisorStore::open(&repo_dir).expect("open store");
    store
        .save_repo_integrations(&RepoIntegrationsConfig {
            github: Some(GitHubRepoBinding {
                owner: "acme".to_owned(),
                repo: "demo".to_owned(),
                pr_per_swarm: true,
                draft_pr_default: true,
                base_branch: Some("main".to_owned()),
                auto_detected: false,
            }),
            linear: None,
        })
        .expect("save integrations");

    let coord = MemberName::coordinator();

    // --- Subcase A: HEAD contains a non-run commit after the run's approved commit ---
    let run_a = "run-gh37-nonrun";
    let title_a = "Non-run commit test";
    let run_a_dir = repo_dir.join(".swarm/runs").join(run_a);
    let (broker_a, _) = SwarmBroker::open_with_models_config(
        repo_dir.clone(),
        run_a_dir.clone(),
        ModelsConfig::default(),
    )
    .expect("open broker A");
    store
        .upsert_run_record(&make_run_record(run_a, title_a, &run_a_dir))
        .expect("upsert run A");
    broker_a
        .set_inherit_workspace_consent(true)
        .expect("consent A");
    broker_a
        .add_worker(
            &coord,
            worker_params("builder-1", RoleId::Builder, WorkspaceMode::Inherit),
        )
        .expect("builder A");
    broker_a
        .add_worker(
            &coord,
            worker_params("rev-1", RoleId::Reviewer, WorkspaceMode::Inherit),
        )
        .expect("reviewer A");

    let _run_commit = commit_file(&repo_dir, "run_a.txt", "run work\n", "swarm work");
    let rev = MemberName::parse_any("rev-1").expect("rev");
    let builder = MemberName::parse_any("builder-1").expect("builder");
    broker_a
        .record_qa_signoff(
            &rev,
            Some(&builder),
            true,
            "Approved run work",
            "tests ok",
            vec!["cargo test".to_owned()],
        )
        .expect("signoff A");

    // Unrelated user commit lands on `main` after the run's approved commit!
    let _user_commit = commit_file(
        &repo_dir,
        "user_wip.txt",
        "unrelated\n",
        "user commit outside run",
    );

    let out_a = run_post_completion_pr_hook(&hub, &reg.id, run_a, title_a, "Run A done").await;
    assert!(out_a.attempted);
    assert!(
        out_a.pr_number.is_none(),
        "must NOT open PR when HEAD has non-run commits"
    );
    assert_eq!(
        mock_state.post_pulls_hits.load(Ordering::SeqCst),
        0,
        "must NOT hit POST /pulls when HEAD has non-run commits"
    );
    let branch_a = build_swarm_pr_branch(run_a, title_a);
    let check_remote_a = Command::new("git")
        .args(["rev-parse", "--verify", &format!("refs/heads/{branch_a}")])
        .current_dir(&bare_dir)
        .status()
        .expect("check bare remote A");
    assert!(
        !check_remote_a.success(),
        "origin must NOT receive branch when HEAD contains non-run commits"
    );

    // Must fail loudly in BOTH RunRecord.summary AND an AwaitingUser Decision Card with manual action.
    let rec_a = store
        .list_run_records()
        .expect("list runs")
        .into_iter()
        .find(|r| r.run_id == run_a)
        .expect("run A record");
    assert!(
        rec_a.summary.contains(PR_FALLBACK_BLOCKED_MARKER)
            || rec_a.summary.contains(PR_FALLBACK_PUSH_OPTION),
        "run summary must loudly report the blocked PR failure with marker or manual action: {}",
        rec_a.summary
    );
    let cards_a: Vec<_> = store
        .list_escalations()
        .expect("list escalations A")
        .into_iter()
        .filter(|e| e.run_id == run_a && is_pr_fallback_blocked_escalation(e))
        .collect();
    assert_eq!(
        cards_a.len(),
        1,
        "must create a visible blocked-PR Decision Card"
    );
    assert_eq!(cards_a[0].status, EscalationStatus::AwaitingUser);
    assert!(
        cards_a[0]
            .options
            .iter()
            .any(|o| o.label == PR_FALLBACK_PUSH_OPTION),
        "Decision Card must expose manual '{}' action, got: {:?}",
        PR_FALLBACK_PUSH_OPTION,
        cards_a[0].options
    );

    // --- Subcase B: Without inherit consent, clean commits on `main` are NEVER auto-pushed ---
    let run_noconsent = "run-gh37-noconsent";
    let title_noconsent = "No consent test";
    let run_nc_dir = repo_dir.join(".swarm/runs").join(run_noconsent);
    let (_broker_nc, _) = SwarmBroker::open_with_models_config(
        repo_dir.clone(),
        run_nc_dir.clone(),
        ModelsConfig::default(),
    )
    .expect("open broker NC");
    store
        .upsert_run_record(&make_run_record(
            run_noconsent,
            title_noconsent,
            &run_nc_dir,
        ))
        .expect("upsert run NC");
    let _c_nc = commit_file(
        &repo_dir,
        "run_nc.txt",
        "no consent\n",
        "commit without consent",
    );
    let out_nc =
        run_post_completion_pr_hook(&hub, &reg.id, run_noconsent, title_noconsent, "Done").await;
    assert!(out_nc.attempted);
    assert!(
        out_nc.pr_number.is_none(),
        "must NOT open PR from HEAD without inherit consent"
    );
    assert_eq!(mock_state.post_pulls_hits.load(Ordering::SeqCst), 0);
    let branch_nc = build_swarm_pr_branch(run_noconsent, title_noconsent);
    let check_remote_nc = Command::new("git")
        .args(["rev-parse", "--verify", &format!("refs/heads/{branch_nc}")])
        .current_dir(&bare_dir)
        .status()
        .expect("check bare remote NC");
    assert!(
        !check_remote_nc.success(),
        "origin must NOT receive branch when inherit consent was not granted"
    );

    // --- Subcase C: Dirty working tree also refuses push and raises loud failure + card ---
    let run_b = "run-gh37-dirty";
    let title_b = "Dirty tree test";
    let second_run_dir = repo_dir.join(".swarm/runs").join(run_b);
    let (broker_b, _) = SwarmBroker::open_with_models_config(
        repo_dir.clone(),
        second_run_dir.clone(),
        ModelsConfig::default(),
    )
    .expect("open broker B");
    store
        .upsert_run_record(&make_run_record(run_b, title_b, &second_run_dir))
        .expect("upsert run B");
    broker_b
        .set_inherit_workspace_consent(true)
        .expect("consent B");
    broker_b
        .add_worker(
            &coord,
            worker_params("builder-1", RoleId::Builder, WorkspaceMode::Inherit),
        )
        .expect("builder B");
    broker_b
        .add_worker(
            &coord,
            worker_params("rev-1", RoleId::Reviewer, WorkspaceMode::Inherit),
        )
        .expect("reviewer B");
    let _c_b = commit_file(&repo_dir, "run_b.txt", "clean\n", "run B work");
    broker_b
        .record_qa_signoff(
            &rev,
            Some(&builder),
            true,
            "Approved run B",
            "ok",
            vec!["cargo test".to_owned()],
        )
        .expect("signoff B");

    // Dirty the tracked working tree.
    fs::write(repo_dir.join("run_b.txt"), "uncommitted dirty edit\n").expect("dirty file");

    let out_b = run_post_completion_pr_hook(&hub, &reg.id, run_b, title_b, "Run B done").await;
    assert!(out_b.attempted);
    assert!(
        out_b.pr_number.is_none(),
        "must NOT open PR on dirty working tree"
    );
    assert_eq!(mock_state.post_pulls_hits.load(Ordering::SeqCst), 0);
    let branch_b = build_swarm_pr_branch(run_b, title_b);
    let check_remote_b = Command::new("git")
        .args(["rev-parse", "--verify", &format!("refs/heads/{branch_b}")])
        .current_dir(&bare_dir)
        .status()
        .expect("check bare remote B");
    assert!(
        !check_remote_b.success(),
        "origin must NOT receive branch on dirty tree"
    );
    let rec_b = store
        .list_run_records()
        .expect("list runs B")
        .into_iter()
        .find(|r| r.run_id == run_b)
        .expect("run B record");
    assert!(
        rec_b.summary.contains(PR_FALLBACK_BLOCKED_MARKER)
            || rec_b.summary.contains(PR_FALLBACK_PUSH_OPTION),
        "dirty-tree run summary must loudly report the blocked PR failure with marker or manual action: {}",
        rec_b.summary
    );
    let cards_b: Vec<_> = store
        .list_escalations()
        .expect("list escalations B")
        .into_iter()
        .filter(|e| e.run_id == run_b && is_pr_fallback_blocked_escalation(e))
        .collect();
    assert_eq!(
        cards_b.len(),
        1,
        "dirty tree must raise blocked-PR Decision Card"
    );
    assert_eq!(cards_b[0].status, EscalationStatus::AwaitingUser);
    assert!(
        cards_b[0]
            .options
            .iter()
            .any(|o| o.label == PR_FALLBACK_PUSH_OPTION)
    );

    server_handle.abort();
}
