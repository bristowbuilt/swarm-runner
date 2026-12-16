//! Regression tests for Stage 5 blind 3-judge council P1 and P2 audit findings.
//!
//! Each test locks one concrete finding closed in the post-council audit pass without mutating the
//! locked Slice A (`tests/it/pdd_council_integrity.rs`) or Slice B
//! (`tests/it/pdd_spec_impl_quality.rs`) acceptance suites.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::too_many_lines,
    reason = "regression tests fail loudly with the exact contract reason"
)]

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, header};
use serde_json::{Value, json};
use tempfile::TempDir;
use tower::ServiceExt;

use swarm_runner::adapters::broker::{AddWorkerParams, SwarmBroker};
use swarm_runner::adapters::mcp::build_mcp_router;
use swarm_runner::adapters::packs_loader::PacksLoader;
use swarm_runner::core::board::{BoardPost, MemberRecord};
use swarm_runner::core::check_mode::CheckMode;
use swarm_runner::core::completion::{
    ProofDetail, ProofKind, ProofRecord, SpecCommandOutcome, classify_command_outcome,
    parse_spec_test_summary,
};
use swarm_runner::core::council::{
    CouncilFinalVerdict, CouncilFinding, CouncilSubmitPayload, CouncilVerdict,
    DEFAULT_COUNCIL_RUBRIC_CATEGORIES, FindingSeverity, JudgeSubmission, Rule5Tag,
    TraceAuditSubmission, TriageDisposition, TriageEntry,
};
use swarm_runner::core::packs::{PromptInputs, compose_worker_prompt};
use swarm_runner::core::providers::{
    CouncilConfig, ModelFamily, ModelsConfig, ProviderId, RoleModelTarget,
};
use swarm_runner::core::types::{MemberName, ProofTier, RoleId, Seq, WorkflowMode, WorkspaceMode};

const TWO_FAMILIES: [ProviderId; 2] = [ProviderId::Antigravity, ProviderId::Claude];
const J1: &str = "council-judge-1";
const J2: &str = "council-judge-2";

fn write_f(path: &Path, body: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("mkdir parent");
    }
    fs::write(path, body).expect("write file");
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

fn init_lf_repo(dir: &Path, files: &[(&str, &str)]) -> String {
    fs::create_dir_all(dir).expect("mkdir repo");
    git(dir, &["init", "-q", "-b", "main"]);
    git(dir, &["config", "core.autocrlf", "false"]);
    git(dir, &["config", "core.eol", "lf"]);
    git(dir, &["config", "user.email", "audit@test.local"]);
    git(dir, &["config", "user.name", "Audit Regression"]);
    for (rel, body) in files {
        write_f(&dir.join(rel), body);
    }
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-q", "-m", "base"]);
    git(dir, &["rev-parse", "HEAD"])
}

fn commit(dir: &Path, files: &[(&str, &str)], msg: &str) -> String {
    for (rel, body) in files {
        write_f(&dir.join(rel), body);
    }
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-q", "-m", msg]);
    git(dir, &["rev-parse", "HEAD"])
}

fn member(name: &str) -> MemberName {
    MemberName::parse_any(name).expect("valid member name")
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

fn two_family_models(max_fix_rounds: usize) -> ModelsConfig {
    let mut roles = BTreeMap::new();
    roles.insert("reviewer".to_owned(), target("claude", "claude", "opus"));
    ModelsConfig {
        defaults: target("acp", "antigravity", "carbon"),
        roles,
        council: CouncilConfig {
            max_fix_rounds,
            ..CouncilConfig::default()
        },
        ..ModelsConfig::default()
    }
}

fn worker_params(name: &str, role: RoleId, workspace: WorkspaceMode) -> AddWorkerParams {
    AddWorkerParams {
        name: name.to_owned(),
        role,
        brief: format!("Assignment for {name}"),
        model: None,
        workspace,
        channels: vec!["main".to_owned()],
        fork: None,
        owned_paths: Vec::new(),
    }
}

struct AuditRun {
    _tmp: TempDir,
    repo: PathBuf,
    broker: Arc<SwarmBroker>,
    coord: MemberName,
    coord_token: String,
    builder: MemberName,
    reviewer: MemberName,
}

impl AuditRun {
    fn open(label: &str, max_fix_rounds: usize) -> Self {
        let tmp = TempDir::new().expect("tempdir");
        let repo = tmp.path().join("repo");
        init_lf_repo(
            &repo,
            &[
                ("src/lib.rs", "pub fn v() -> u32 { 1 }\n"),
                ("tests/existing.rs", "#[test]\nfn existing() {}\n"),
            ],
        );
        let run_dir = tmp.path().join(format!("audit-{label}"));
        let (broker, coord_token) = SwarmBroker::open_with_models_config(
            repo.clone(),
            run_dir,
            two_family_models(max_fix_rounds),
        )
        .expect("open broker");
        broker.set_proof_tier(ProofTier::Fast).expect("fast tier");
        let coord = MemberName::coordinator();
        let builder = broker
            .add_worker(
                &coord,
                worker_params("bob-builder", RoleId::Builder, WorkspaceMode::Share),
            )
            .expect("add builder")
            .name;
        let reviewer = broker
            .add_worker(
                &coord,
                worker_params("rita-reviewer", RoleId::Reviewer, WorkspaceMode::Inherit),
            )
            .expect("add reviewer")
            .name;
        Self {
            _tmp: tmp,
            repo,
            broker: Arc::new(broker),
            coord,
            coord_token,
            builder,
            reviewer,
        }
    }

    fn land(&self, files: &[(&str, &str)], msg: &str) -> String {
        let wt = self
            .broker
            .member_workspace_path(&self.builder)
            .expect("builder wt");
        commit(&wt, files, msg);
        self.broker
            .record_qa_signoff(
                &self.reviewer,
                Some(&self.builder),
                true,
                msg,
                "verified",
                Vec::new(),
            )
            .expect("builder sign-off");
        self.broker
            .record_qa_signoff(&self.reviewer, None, true, msg, "verified", Vec::new())
            .expect("whole-run sign-off");
        self.broker
            .run_checks(&self.coord, None, true, None)
            .expect("full check");
        self.head()
    }

    fn head(&self) -> String {
        self.broker.current_head_sha().expect("HEAD")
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

    fn token(&self, name: &str) -> String {
        self.broker
            .list_members_with_tokens()
            .expect("tokens")
            .into_iter()
            .find(|(m, _)| m.name.as_str() == name)
            .map_or_else(|| format!("missing-{name}"), |(_, tok)| tok)
    }

    fn record(&self, name: &str) -> Option<MemberRecord> {
        self.broker
            .list_members()
            .expect("members")
            .into_iter()
            .find(|m| m.name.as_str() == name)
    }

    fn posts_after(&self, since: Seq) -> Vec<BoardPost> {
        self.broker
            .read_board(&member("observer"), Seq::ZERO, Some("main"), 10_000)
            .expect("read board")
            .into_iter()
            .filter(|p| p.seq > since)
            .collect()
    }

    fn last_seq(&self) -> Seq {
        self.posts_after(Seq::ZERO)
            .last()
            .map_or(Seq::ZERO, |p| p.seq)
    }
}

impl Drop for AuditRun {
    fn drop(&mut self) {
        self.broker.cleanup_blind_council_snapshot();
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

fn judge_p1(judge_id: &str, finding_id: &str) -> CouncilSubmitPayload {
    CouncilSubmitPayload::Judge(JudgeSubmission {
        judge_id: judge_id.to_owned(),
        family: if judge_id.ends_with('1') {
            ModelFamily::Google
        } else {
            ModelFamily::Anthropic
        },
        verdict: CouncilVerdict::Rework,
        category_scores: scores(15),
        findings: vec![CouncilFinding {
            id: finding_id.to_owned(),
            severity: FindingSeverity::P1,
            file: "src/lib.rs".to_owned(),
            line: Some(1),
            mechanism: "wrong return constant".to_owned(),
            trigger_scenario: Some("call v()".to_owned()),
            root_cause: Some("returns stale value".to_owned()),
            suggested_fix: Some("return 2".to_owned()),
            rule5_tag: Rule5Tag::None,
        }],
        strengths: vec!["Clear layout".to_owned()],
        weaknesses: Vec::new(),
    })
}

fn judge_clean(judge_id: &str) -> CouncilSubmitPayload {
    CouncilSubmitPayload::Judge(JudgeSubmission {
        judge_id: judge_id.to_owned(),
        family: if judge_id.ends_with('1') {
            ModelFamily::Google
        } else {
            ModelFamily::Anthropic
        },
        verdict: CouncilVerdict::Ship,
        category_scores: scores(3),
        findings: Vec::new(),
        strengths: vec!["Clean".to_owned()],
        weaknesses: Vec::new(),
    })
}

fn concede_p1(finding_id: &str, judge_id: &str) -> CouncilSubmitPayload {
    CouncilSubmitPayload::TraceAudit(TraceAuditSubmission {
        entries: vec![TriageEntry {
            finding_id: finding_id.to_owned(),
            judge_id: judge_id.to_owned(),
            severity: FindingSeverity::P1,
            disposition: TriageDisposition::Concede,
            rationale: "confirmed bug in touched file".to_owned(),
            appeal_bullets: Vec::new(),
        }],
    })
}

async fn mcp_call(router: &axum::Router, token: &str, tool: &str, args: Value) -> Value {
    let body = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": { "name": tool, "arguments": args }
    });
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

fn is_error(resp: &Value) -> bool {
    resp.pointer("/result/isError").and_then(Value::as_bool) != Some(false)
}

fn tool_json(resp: &Value) -> Value {
    let text = resp
        .pointer("/result/content/0/text")
        .and_then(Value::as_str)
        .unwrap_or("{}");
    serde_json::from_str(text).unwrap_or(Value::Null)
}

#[test]
fn audit_p1_1_same_head_restart_refused_after_remediation_or_escalation() {
    // Both TriggerRemediation and EscalateToOwner must refuse same-HEAD `stage:"start"` while
    // allowing restart once HEAD advances.
    for max_fix_rounds in [2usize, 0usize] {
        let run = AuditRun::open(&format!("p1-1-r{max_fix_rounds}"), max_fix_rounds);
        let head1 = run.land(&[("src/lib.rs", "pub fn v() -> u32 { 2 }\n")], "v2");
        run.launch().expect("launch");
        run.submit(J1, judge_p1("council-judge-1", "f-1"))
            .expect("j1");
        run.submit(J2, judge_clean("council-judge-2")).expect("j2");
        run.submit("rita-reviewer", concede_p1("f-1", "council-judge-1"))
            .expect("audit");

        let before = run
            .broker
            .get_council_state()
            .expect("state")
            .expect("active");
        let err = run
            .launch()
            .expect_err("same-HEAD restart with surviving P1 must be refused");
        assert!(
            err.contains(&head1) && err.contains("start_fix_round"),
            "refusal should explain why and point away from same-HEAD re-roll: {err}"
        );
        let after = run
            .broker
            .get_council_state()
            .expect("state")
            .expect("active");
        assert_eq!(before, after, "refused restart must leave state intact");

        let head2 = run.land(&[("src/lib.rs", "pub fn v() -> u32 { 3 }\n")], "v3");
        assert_ne!(head1, head2);
        let restarted = run
            .launch()
            .expect("restart on new HEAD must remain allowed");
        assert_eq!(restarted["status"], "started");
    }
}

#[test]
fn audit_p1_2_downgrade_after_council_start_supersedes_gate_and_retires_judges() {
    // 1. Mid-evaluation (`Pending`) and remediable (`TriggerRemediation`) councils must refuse
    //    `downgrade` so a coordinator cannot self-bypass active P0/P1 review.
    let guarded = AuditRun::open("p1-2-downgrade-guard", 2);
    guarded.land(&[("src/lib.rs", "pub fn v() -> u32 { 2 }\n")], "v2");
    guarded.launch().expect("launch");
    assert!(
        guarded
            .broker
            .downgrade_council_to_single_reviewer(
                &guarded.coord,
                "Trying to downgrade while council is still Pending",
            )
            .is_err(),
        "Pending council must refuse downgrade"
    );
    guarded
        .submit(J1, judge_p1("council-judge-1", "f-1"))
        .expect("j1");
    guarded
        .submit(J2, judge_clean("council-judge-2"))
        .expect("j2");
    guarded
        .submit("rita-reviewer", concede_p1("f-1", "council-judge-1"))
        .expect("audit");
    assert!(
        guarded
            .broker
            .downgrade_council_to_single_reviewer(
                &guarded.coord,
                "Trying to downgrade before bounded fix round is exhausted",
            )
            .is_err(),
        "TriggerRemediation council must refuse downgrade before escalate_to_owner"
    );
    drop(guarded);

    // 2. Once `EscalateToOwner` is reached, `downgrade` supersedes the active council, clears
    //    superseded council tables/state, retires live judges, and unblocks the gate.
    let run = AuditRun::open("p1-2-downgrade", 0);
    run.land(&[("src/lib.rs", "pub fn v() -> u32 { 2 }\n")], "v2");
    run.launch().expect("launch");
    run.submit(J1, judge_p1("council-judge-1", "f-1"))
        .expect("j1");
    run.submit(J2, judge_clean("council-judge-2")).expect("j2");
    run.submit("rita-reviewer", concede_p1("f-1", "council-judge-1"))
        .expect("audit");

    let blocked = run.broker.evaluate_completion_gate(None).expect("gate");
    assert!(
        !blocked.passed
            && blocked
                .blockers
                .iter()
                .any(|b| b.code == "council_escalate_to_owner"),
        "expected escalate_to_owner blocker before downgrade: {blocked:?}"
    );

    let downgraded = run
        .broker
        .downgrade_council_to_single_reviewer(
            &run.coord,
            "Owner reviewed f-1 and approved single cross-family reviewer fallback",
        )
        .expect("downgrade after escalate_to_owner");
    assert_eq!(downgraded["status"], "downgraded");

    let status = run
        .broker
        .council_status(&run.coord)
        .expect("council status");
    assert_eq!(status["active"], json!(false));
    assert!(status["gate"].is_null());
    assert!(
        run.broker
            .get_council_summary()
            .expect("summary query")
            .is_none(),
        "downgrade must clear superseded council_rounds so stale Escalated scorecards are not served"
    );

    for j in [J1, J2] {
        assert_eq!(
            run.record(j).map(|m| m.state),
            Some(swarm_runner::core::types::MemberState::Killed),
            "downgrade must retire live judge `{j}`"
        );
    }

    let passed = run.broker.evaluate_completion_gate(None).expect("gate");
    assert!(
        passed.passed,
        "completion gate must pass once owner-approved downgrade supersedes active council: {:?}",
        passed.blockers
    );
}

#[test]
fn audit_pending_council_provider_outage_unblocks_downgrade_and_relaunch_resets_flag() {
    let run = AuditRun::open("pending-outage-downgrade", 2);
    run.land(&[("src/lib.rs", "pub fn v() -> u32 { 2 }\n")], "v2");
    run.launch().expect("launch");

    assert!(
        run.broker
            .downgrade_council_to_single_reviewer(
                &run.coord,
                "Trying to downgrade Pending council before any provider outage",
            )
            .is_err(),
        "Pending council without outage escalation must still refuse downgrade"
    );

    let esc = run
        .broker
        .launch_blind_council(&run.coord, Some(&[ProviderId::Claude]), Some(false))
        .expect("single-family outage should escalate cleanly");
    assert_eq!(esc["outcome"], "escalate_single_family");

    let downgraded = run
        .broker
        .downgrade_council_to_single_reviewer(
            &run.coord,
            "Owner approved fallback after mid-council provider outage escalation",
        )
        .expect("Pending council with single-family outage escalation must allow downgrade");
    assert_eq!(downgraded["status"], "downgraded");

    let status = run
        .broker
        .council_status(&run.coord)
        .expect("council status");
    assert_eq!(status["active"], json!(false));
    for j in [J1, J2] {
        assert_eq!(
            run.record(j).map(|m| m.state),
            Some(swarm_runner::core::types::MemberState::Killed),
            "downgrade must retire live judge `{j}`"
        );
    }
    let gate = run.broker.evaluate_completion_gate(None).expect("gate");
    assert!(
        gate.passed,
        "completion gate must pass after outage downgrade: {:?}",
        gate.blockers
    );

    // Launching a new 2-judge council clears the single-family outage flag so Pending refuses again,
    // and TriggerRemediation refuses even if a single-family outage escalation occurred earlier.
    run.land(&[("src/lib.rs", "pub fn v() -> u32 { 3 }\n")], "v3");
    let relaunched = run.launch().expect("relaunch 2-judge council");
    assert_eq!(relaunched["status"], "started");
    assert!(
        run.broker
            .downgrade_council_to_single_reviewer(
                &run.coord,
                "Trying to downgrade freshly launched Pending council",
            )
            .is_err(),
        "relaunching a 2-judge council must clear single-family outage flag"
    );

    let esc2 = run
        .broker
        .launch_blind_council(&run.coord, Some(&[ProviderId::Claude]), Some(false))
        .expect("outage while Pending");
    assert_eq!(esc2["outcome"], "escalate_single_family");

    run.submit("council-judge-r2-1", judge_p1("council-judge-r2-1", "f-r2"))
        .expect("r2 j1");
    run.submit("council-judge-r2-2", judge_clean("council-judge-r2-2"))
        .expect("r2 j2");
    run.submit("rita-reviewer", concede_p1("f-r2", "council-judge-r2-1"))
        .expect("r2 audit");
    assert!(
        run.broker
            .downgrade_council_to_single_reviewer(
                &run.coord,
                "Trying to downgrade TriggerRemediation council despite prior outage flag",
            )
            .is_err(),
        "TriggerRemediation council must refuse downgrade even after a prior outage escalation"
    );
}

#[test]
fn audit_p1_3_restart_clears_stale_sql_council_tables_and_rolls_back_atomically() {
    let run = AuditRun::open("p1-3-sql-restart", 2);
    let head1 = run.land(&[("src/lib.rs", "pub fn v() -> u32 { 2 }\n")], "v2");
    run.launch().expect("attempt 1 launch");
    run.submit(J1, judge_p1("council-judge-1", "f-1"))
        .expect("j1");
    run.submit(J2, judge_clean("council-judge-2")).expect("j2");
    run.submit("rita-reviewer", concede_p1("f-1", "council-judge-1"))
        .expect("audit");

    let fix_head = run.land(
        &[
            ("src/lib.rs", "pub fn v() -> u32 { 3 }\n"),
            ("tests/v3.rs", "#[test]\nfn v_is_three() {}\n"),
        ],
        "fix v3",
    );
    run.broker
        .start_council_fix_round(&run.coord, Some(fix_head.clone()))
        .expect("start fix round 1");
    run.submit(
        J1,
        CouncilSubmitPayload::FixVerify(swarm_runner::core::council::FixVerifySubmission {
            judge_id: J1.to_owned(),
            fix_round: 1,
            items: vec![swarm_runner::core::council::FixVerifyItem {
                finding_id: "f-1".to_owned(),
                status: swarm_runner::core::council::FixVerifyStatus::StillOpen,
                note: "still buggy".to_owned(),
            }],
        }),
    )
    .expect("fix verify failed");
    let s1 = run
        .broker
        .get_council_summary()
        .expect("summary1")
        .expect("present");
    assert_eq!(s1.rounds.last().map(|r| r.fix_round), Some(1));

    // Move HEAD and restart as attempt 2: summary immediately reflects attempt 2 pending, NOT
    // attempt 1's retired fix_round = 1 row.
    let head2 = run.land(&[("src/lib.rs", "pub fn v() -> u32 { 4 }\n")], "v4");
    assert_ne!(head1, head2);
    run.launch().expect("attempt 2 launch");

    let s2_pending = run
        .broker
        .get_council_summary()
        .expect("summary2 pending")
        .expect("present");
    assert_eq!(s2_pending.rounds.len(), 1);
    assert_eq!(s2_pending.rounds[0].fix_round, 0);
    assert_eq!(s2_pending.head_sha, head2);
    assert_eq!(s2_pending.final_verdict, CouncilFinalVerdict::Pending);

    run.submit("council-judge-r2-1", judge_clean("council-judge-r2-1"))
        .expect("r2-1");
    run.submit("council-judge-r2-2", judge_clean("council-judge-r2-2"))
        .expect("r2-2");
    run.submit(
        "rita-reviewer",
        CouncilSubmitPayload::TraceAudit(TraceAuditSubmission { entries: vec![] }),
    )
    .expect("r2 audit");

    let s2_done = run
        .broker
        .get_council_summary()
        .expect("summary2 done")
        .expect("present");
    assert_eq!(s2_done.head_sha, head2);
    assert_eq!(s2_done.rounds.last().map(|r| r.fix_round), Some(0));
    assert_eq!(s2_done.final_verdict, CouncilFinalVerdict::Ship);
    assert_eq!(
        s2_done.rounds.len(),
        1,
        "attempt 1's fix_round=1 row must not leak into attempt 2's summary: {s2_done:?}"
    );

    // Atomic rollback check: inject a SQLite trigger that aborts writing `council_state` inside
    // Step 2 of attempt 3 launch, AFTER `clear_council_tables()` and `set_meta(snapshot)` ran.
    let head3 = run.land(&[("src/lib.rs", "pub fn v() -> u32 { 5 }\n")], "v5");
    assert_ne!(head2, head3);
    let snap_before = run.broker.get_council_state().expect("state").expect("s2");
    let db = rusqlite::Connection::open(run.broker.run_dir().join("run.db")).expect("open db");
    db.execute_batch(
        "CREATE TRIGGER fail_state_update BEFORE UPDATE ON meta \
         WHEN NEW.key = 'council_state' \
         BEGIN SELECT RAISE(ABORT, 'mid-tx meta failure'); END;\
         CREATE TRIGGER fail_state_insert BEFORE INSERT ON meta \
         WHEN NEW.key = 'council_state' \
         BEGIN SELECT RAISE(ABORT, 'mid-tx meta failure'); END;",
    )
    .expect("install triggers");
    let err = run
        .launch()
        .expect_err("mid-tx save_council_state failure must fail attempt 3");
    db.execute_batch(
        "DROP TRIGGER IF EXISTS fail_state_update; DROP TRIGGER IF EXISTS fail_state_insert;",
    )
    .expect("drop triggers");
    drop(db);
    assert!(err.contains("mid-tx meta failure"), "{err}");

    let snap_after = run.broker.get_council_state().expect("state").expect("s2");
    assert_eq!(snap_before, snap_after, "council_state must roll back");
    let summary_after = run
        .broker
        .get_council_summary()
        .expect("summary after rollback")
        .expect("still present");
    assert_eq!(
        summary_after.final_verdict,
        CouncilFinalVerdict::Ship,
        "clear_council_tables() must roll back when save_council_state fails"
    );
    assert_eq!(summary_after.head_sha, head2);
}

#[test]
fn audit_p1_4_rust_jig_fast_base_resolves_virtual_workspace_and_inherited_editions() {
    let tmp = TempDir::new().expect("tempdir");
    let no_packs = tmp.path().join("no-packs");
    let empty_target = tmp.path().join("target");
    fs::create_dir_all(&empty_target).expect("mkdir");
    let script = PacksLoader::new(no_packs)
        .resolve_jig_check_script(&empty_target, &[], "rust")
        .expect("embedded rust jig");

    let shims_dir = TempDir::new().expect("shims");
    let bin = shims_dir.path().join("bin");
    let log = shims_dir.path().join("calls.log");
    let real_git = std::env::var_os("PATH")
        .into_iter()
        .flat_map(|p| std::env::split_paths(&p).collect::<Vec<_>>())
        .map(|p| p.join("git"))
        .find(|p| p.is_file())
        .expect("git");
    write_f(
        &bin.join("git"),
        &format!("#!/bin/sh\nexec \"{}\" \"$@\"\n", real_git.display()),
    );
    fs::set_permissions(bin.join("git"), fs::Permissions::from_mode(0o755)).expect("chmod");
    for tool in ["cargo", "rustfmt"] {
        let p = bin.join(tool);
        write_f(
            &p,
            &format!(
                "#!/bin/sh\nline='{tool}'\nfor a in \"$@\"; do line=\"$line$(printf '\\037')$a\"; done\nprintf '%s\\n' \"$line\" >> '{}'\nexit 0\n",
                log.display()
            ),
        );
        fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).expect("chmod");
    }
    let path_env = format!("{}:/usr/bin:/bin", bin.display());

    // (a) Virtual workspace with mixed explicit & inherited workspace.package editions.
    let ws_dir = tmp.path().join("virtual-ws");
    let base = init_lf_repo(
        &ws_dir,
        &[
            (
                "Cargo.toml",
                "[workspace]\nresolver = \"2\"\nmembers = [\"crates/a\", \"crates/b\"]\n\n[workspace.package]\n  edition = \"2024\"\n",
            ),
            (
                "crates/a/Cargo.toml",
                "[package]\nname = \"a\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
            ),
            ("crates/a/src/lib.rs", "pub fn a() {}\n"),
            (
                "crates/b/Cargo.toml",
                "[package]\nname = \"b\"\nversion = \"0.1.0\"\nedition.workspace = true\n",
            ),
            ("crates/b/src/lib.rs", "pub fn b() {}\n"),
        ],
    );
    commit(
        &ws_dir,
        &[
            ("crates/a/src/lib.rs", "pub async fn a() {}\n"),
            ("crates/b/src/lib.rs", "pub async fn b() {}\n"),
        ],
        "touch both crates",
    );
    let _ = fs::remove_file(&log);
    let out = Command::new("/bin/sh")
        .arg(&script)
        .args(["--mode", "fast", "--base", &base])
        .arg(&ws_dir)
        .env("PATH", &path_env)
        .env_remove("SWARM_CHECK_MODE")
        .output()
        .expect("run jig");
    assert!(
        out.status.success(),
        "virtual workspace fast --base failed: {}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let calls: Vec<Vec<String>> = fs::read_to_string(&log)
        .expect("log")
        .lines()
        .map(|l| l.split('\u{1f}').map(ToOwned::to_owned).collect())
        .collect();
    let rustfmt_calls: Vec<&Vec<String>> = calls.iter().filter(|c| c[0] == "rustfmt").collect();
    assert!(
        rustfmt_calls
            .iter()
            .any(|c| c.windows(2).any(|w| w == ["--edition", "2021"])
                && c.iter().any(|a| a == "crates/a/src/lib.rs")),
        "expected rustfmt --edition 2021 on crate a, got {rustfmt_calls:?}"
    );
    assert!(
        rustfmt_calls
            .iter()
            .any(|c| c.windows(2).any(|w| w == ["--edition", "2024"])
                && c.iter().any(|a| a == "crates/b/src/lib.rs")),
        "expected rustfmt --edition 2024 on workspace-inherited crate b, got {rustfmt_calls:?}"
    );

    // (b) Missing edition anywhere falls back to `cargo fmt --check`, never bare rustfmt (2015).
    let no_ed_dir = tmp.path().join("no-edition");
    let no_ed_base = init_lf_repo(
        &no_ed_dir,
        &[
            (
                "Cargo.toml",
                "[package]\nname = \"plain\"\nversion = \"0.1.0\"\n",
            ),
            ("src/lib.rs", "pub fn x() {}\n"),
        ],
    );
    commit(
        &no_ed_dir,
        &[("src/lib.rs", "pub fn x() -> u8 { 1 }\n")],
        "edit",
    );
    let _ = fs::remove_file(&log);
    let out = Command::new("/bin/sh")
        .arg(&script)
        .args(["--mode", "fast", "--base", &no_ed_base])
        .arg(&no_ed_dir)
        .env("PATH", &path_env)
        .env_remove("SWARM_CHECK_MODE")
        .output()
        .expect("run jig");
    assert!(out.status.success());
    let calls: Vec<Vec<String>> = fs::read_to_string(&log)
        .expect("log")
        .lines()
        .map(|l| l.split('\u{1f}').map(ToOwned::to_owned).collect())
        .collect();
    assert!(
        calls
            .iter()
            .any(|c| c[0] == "cargo" && c.get(1).map(String::as_str) == Some("fmt")),
        "expected fallback to `cargo fmt --check` when no edition was found: {calls:?}"
    );
    assert!(
        !calls.iter().any(|c| c[0] == "rustfmt"),
        "must not invoke bare rustfmt (2015) without edition: {calls:?}"
    );
}

#[test]
fn audit_p2_1_fix_round_regression_gate_rejects_deleted_test_file() {
    // Case A: Deleting a test file while editing src/ must be refused.
    let run = AuditRun::open("p2-1-del-test", 2);
    let head1 = run.land(&[("src/lib.rs", "pub fn v() -> u32 { 2 }\n")], "v2");
    run.launch().expect("launch");
    run.submit(J1, judge_p1("council-judge-1", "f-1"))
        .expect("j1");
    run.submit(J2, judge_clean("council-judge-2")).expect("j2");
    run.submit("rita-reviewer", concede_p1("f-1", "council-judge-1"))
        .expect("audit");

    let wt = run
        .broker
        .member_workspace_path(&run.builder)
        .expect("builder wt");
    fs::remove_file(wt.join("tests/existing.rs")).expect("delete test");
    write_f(&wt.join("src/lib.rs"), "pub fn v() -> u32 { 3 }\n");
    git(&wt, &["add", "-A"]);
    git(&wt, &["commit", "-q", "-m", "fix while deleting test"]);
    run.broker
        .record_qa_signoff(
            &run.reviewer,
            Some(&run.builder),
            true,
            "merged",
            "ok",
            Vec::new(),
        )
        .expect("signoff");
    let head2 = run.head();
    assert_ne!(head1, head2);

    let err = run
        .broker
        .start_council_fix_round(&run.coord, Some(head2))
        .expect_err("deleting a test file must not satisfy regression-test gate");
    assert!(
        err.to_string().to_lowercase().contains("regression test"),
        "unexpected error: {err}"
    );
    drop(run);

    // Case B: Whitespace-only or delete-only edit inside an existing test file alongside added
    // lines in `src/lib.rs` must also be refused (checks are scoped per test file).
    let run = AuditRun::open("p2-1-ws-test", 2);
    run.land(&[("src/lib.rs", "pub fn v() -> u32 { 2 }\n")], "v2");
    run.launch().expect("launch");
    run.submit(J1, judge_p1("council-judge-1", "f-1"))
        .expect("j1");
    run.submit(J2, judge_clean("council-judge-2")).expect("j2");
    run.submit("rita-reviewer", concede_p1("f-1", "council-judge-1"))
        .expect("audit");

    let wt = run
        .broker
        .member_workspace_path(&run.builder)
        .expect("builder wt");
    write_f(&wt.join("tests/existing.rs"), "\n");
    write_f(&wt.join("src/lib.rs"), "pub fn v() -> u32 { 3 }\n");
    git(&wt, &["add", "-A"]);
    git(&wt, &["commit", "-q", "-m", "whitespace-only test edit"]);
    run.broker
        .record_qa_signoff(
            &run.reviewer,
            Some(&run.builder),
            true,
            "merged",
            "ok",
            Vec::new(),
        )
        .expect("signoff");
    let err = run
        .broker
        .start_council_fix_round(&run.coord, Some(run.head()))
        .expect_err("whitespace-only/delete-only test edit must not pass regression-test gate");
    assert!(
        err.to_string().to_lowercase().contains("regression test"),
        "unexpected error: {err}"
    );
}

#[test]
fn audit_p2_2_swift_testing_red_spec_classified_as_test_failed() {
    // 1. Swift Testing red output paired with XCTest 0/0 fallback.
    let swift_testing_out = "\
Test Suite 'All tests' passed at 2026-12-15 00:00:00.000.\n\
\t Executed 0 tests, with 0 failures (0 unexpected) in 0.000 (0.000) seconds\n\
✘ Test run with 3 tests in 1 suite failed after 0.002 seconds with 1 issue.";
    let summary = parse_spec_test_summary(swift_testing_out).expect("summary parsed");
    assert_eq!(summary.framework, "swift");
    assert_eq!(summary.passed, 2);
    assert_eq!(summary.failed, 1);
    assert_eq!(
        classify_command_outcome(Some(1), swift_testing_out),
        SpecCommandOutcome::TestFailed,
        "red Swift Testing spec must classify as TestFailed, not CommandNotRunnable"
    );

    // 2. XCTest-only failure paired with Swift 6's `✔ Test run with 0 tests ... passed`.
    let xctest_only_out = "\
Test Case '-[DemoTests.FooTests testBar]' failed (0.001 seconds).\n\
\t Executed 5 tests, with 2 failures (0 unexpected) in 0.003 (0.004) seconds\n\
✔ Test run with 0 tests in 0 suites passed after 0.000 seconds.";
    let xc_summary = parse_spec_test_summary(xctest_only_out).expect("xctest summary parsed");
    assert_eq!(xc_summary.framework, "swift");
    assert_eq!(xc_summary.passed, 3);
    assert_eq!(xc_summary.failed, 2);
    assert_eq!(
        classify_command_outcome(Some(1), xctest_only_out),
        SpecCommandOutcome::TestFailed,
        "red XCTest spec in Swift 6 must classify as TestFailed"
    );

    // 3. Mixed XCTest + Swift Testing failures sum cleanly.
    let mixed_out = "\
Executed 2 tests, with 1 failure (0 unexpected) in 0.001 (0.002) seconds\n\
✘ Test run with 3 tests in 1 suite failed after 0.002 seconds with 1 issue.";
    let mixed_summary = parse_spec_test_summary(mixed_out).expect("mixed summary parsed");
    assert_eq!(mixed_summary.passed, 3);
    assert_eq!(mixed_summary.failed, 2);
    assert_eq!(
        classify_command_outcome(Some(1), mixed_out),
        SpecCommandOutcome::TestFailed
    );

    // 4. Both reporting 0 tests stays CommandNotRunnable.
    let empty_swift_out = "\
Executed 0 tests, with 0 failures (0 unexpected) in 0.000 (0.000) seconds\n\
✔ Test run with 0 tests in 0 suites passed after 0.000 seconds.";
    assert!(matches!(
        classify_command_outcome(Some(1), empty_swift_out),
        SpecCommandOutcome::CommandNotRunnable { .. }
    ));
}

#[test]
fn audit_p2_4_typescript_jig_fast_base_passes_no_error_on_unmatched_pattern_to_eslint() {
    let tmp = TempDir::new().expect("tempdir");
    let no_packs = tmp.path().join("no-packs");
    let empty_target = tmp.path().join("target");
    fs::create_dir_all(&empty_target).expect("mkdir");
    let script = PacksLoader::new(no_packs)
        .resolve_jig_check_script(&empty_target, &[], "typescript")
        .expect("embedded typescript jig");

    let shims_dir = TempDir::new().expect("shims");
    let bin = shims_dir.path().join("bin");
    let log = shims_dir.path().join("calls.log");
    let real_git = std::env::var_os("PATH")
        .into_iter()
        .flat_map(|p| std::env::split_paths(&p).collect::<Vec<_>>())
        .map(|p| p.join("git"))
        .find(|p| p.is_file())
        .expect("git");
    write_f(
        &bin.join("git"),
        &format!("#!/bin/sh\nexec \"{}\" \"$@\"\n", real_git.display()),
    );
    fs::set_permissions(bin.join("git"), fs::Permissions::from_mode(0o755)).expect("chmod");

    let npm_shim = bin.join("npm");
    write_f(
        &npm_shim,
        &format!(
            "#!/bin/sh\nline='npm'\nfor a in \"$@\"; do line=\"$line$(printf '\\037')$a\"; done\nprintf '%s\\n' \"$line\" >> '{}'\nexit 0\n",
            log.display()
        ),
    );
    fs::set_permissions(&npm_shim, fs::Permissions::from_mode(0o755)).expect("chmod");

    let ts_dir = tmp.path().join("ts-proj");
    let eslint_bin = ts_dir.join("node_modules/.bin/eslint");
    let base = init_lf_repo(
        &ts_dir,
        &[
            (
                "package.json",
                "{\"name\":\"ts-proj\",\"scripts\":{\"typecheck\":\"tsc --noEmit\",\"lint\":\"eslint .\"}}\n",
            ),
            ("package-lock.json", "{}\n"),
            ("src/a.ts", "export const a = 1;\n"),
            ("src/untouched.ts", "export const u = 2;\n"),
        ],
    );
    write_f(
        &eslint_bin,
        &format!(
            "#!/bin/sh\nline='eslint'\nfor a in \"$@\"; do line=\"$line$(printf '\\037')$a\"; done\nprintf '%s\\n' \"$line\" >> '{}'\nexit 0\n",
            log.display()
        ),
    );
    fs::set_permissions(&eslint_bin, fs::Permissions::from_mode(0o755)).expect("chmod");
    commit(
        &ts_dir,
        &[("src/a.ts", "export const a = 2;\n")],
        "edit a.ts",
    );

    let path_env = format!("{}:/usr/bin:/bin", bin.display());
    let out = Command::new("/bin/sh")
        .arg(&script)
        .args(["--mode", "fast", "--base", &base])
        .arg(&ts_dir)
        .env("PATH", &path_env)
        .env_remove("SWARM_CHECK_MODE")
        .output()
        .expect("run ts jig");
    assert!(
        out.status.success(),
        "typescript fast --base failed: {}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let calls: Vec<Vec<String>> = fs::read_to_string(&log)
        .expect("log")
        .lines()
        .map(|l| l.split('\u{1f}').map(ToOwned::to_owned).collect())
        .collect();
    let eslint_calls: Vec<&Vec<String>> = calls.iter().filter(|c| c[0] == "eslint").collect();
    assert_eq!(
        eslint_calls.len(),
        1,
        "expected 1 eslint call: {eslint_calls:?}"
    );
    let args = eslint_calls[0];
    assert!(
        args.iter().any(|a| a == "--no-error-on-unmatched-pattern")
            && args.iter().any(|a| a == "./src/a.ts")
            && !args.iter().any(|a| a.contains("untouched.ts")),
        "expected eslint --no-error-on-unmatched-pattern ./src/a.ts, got {args:?}"
    );
}

#[test]
fn audit_p2_5_trace_audit_without_appeals_wakes_coordinator() {
    let run = AuditRun::open("p2-5-trace-wake", 2);
    run.land(&[("src/lib.rs", "pub fn v() -> u32 { 2 }\n")], "v2");
    run.launch().expect("launch");
    run.submit(J1, judge_p1("council-judge-1", "f-1"))
        .expect("j1");
    run.submit(J2, judge_clean("council-judge-2")).expect("j2");

    let since = run.last_seq();
    run.submit("rita-reviewer", concede_p1("f-1", "council-judge-1"))
        .expect("audit");
    let posts = run.posts_after(since);
    assert!(
        posts.iter().any(|p| {
            p.text.contains("@coordinator")
                && p.text.contains("trigger_remediation")
                && !p.text.contains(J1)
        }),
        "expected trace_audit without appeals to wake @coordinator with trigger_remediation: {posts:?}"
    );
}

#[tokio::test]
async fn audit_p2_6_verify_status_surfaces_signoff_findings_and_case_insensitive_severity() {
    let run = AuditRun::open("p2-6-signoff-findings", 2);
    run.land(&[("src/lib.rs", "pub fn v() -> u32 { 2 }\n")], "v2");
    let router = build_mcp_router(Arc::clone(&run.broker));
    let rev_tok = run.token("rita-reviewer");

    // Case-insensitive FindingSeverity deserialization.
    assert_eq!(
        serde_json::from_str::<FindingSeverity>("\"P1\"").expect("upper P1"),
        FindingSeverity::P1
    );
    assert_eq!(
        serde_json::from_str::<FindingSeverity>("\"p1\"").expect("lower p1"),
        FindingSeverity::P1
    );

    // Invalid severity in record_signoff is refused naming `findings`.
    let bad = mcp_call(
        &router,
        &rev_tok,
        "verify",
        json!({
            "action": "record_signoff",
            "whole_run": true,
            "approved": false,
            "summary": "changes requested",
            "findings": [{ "severity": "critical", "file": "src/lib.rs", "issue": "bad" }]
        }),
    )
    .await;
    assert!(is_error(&bad), "invalid severity must error: {bad}");

    // Lowercase "p1" normalizes to "P1" and appears in `verify{action:"status"}` (both compact
    // and `include_history: true`).
    let rej = mcp_call(
        &router,
        &rev_tok,
        "verify",
        json!({
            "action": "record_signoff",
            "whole_run": true,
            "approved": false,
            "summary": "changes requested",
            "findings": [{
                "severity": "p1",
                "file": "src/lib.rs",
                "line": 1,
                "issue": "ISSUE-AUDIT-P26",
                "suggested_fix": "return 2",
                "regression_test": "test_v2"
            }]
        }),
    )
    .await;
    assert!(!is_error(&rej), "record_signoff failed: {rej}");
    let rej_json = tool_json(&rej);
    assert_eq!(rej_json["findings"][0]["severity"], "P1");

    for include_history in [false, true] {
        let st = mcp_call(
            &router,
            &run.coord_token,
            "verify",
            json!({ "action": "status", "include_history": include_history }),
        )
        .await;
        assert!(!is_error(&st), "status failed: {st}");
        let st_json = tool_json(&st);
        let signoff = st_json["proofs"]
            .as_array()
            .and_then(|arr| {
                arr.iter()
                    .find(|p| p["kind"] == "review_sign_off" && p["passed"] == false)
            })
            .expect("rejected signoff proof present");
        assert_eq!(
            signoff["findings"][0]["issue"], "ISSUE-AUDIT-P26",
            "verify status (include_history={include_history}) must surface findings: {st_json}"
        );
        assert_eq!(signoff["findings"][0]["severity"], "P1");
    }
}

#[test]
fn audit_p2_7_check_results_redacts_host_paths_and_blind_board_rules() {
    let run = AuditRun::open("p2-7-redaction", 2);
    let head = run.land(&[("src/lib.rs", "pub fn v() -> u32 { 2 }\n")], "v2");
    run.launch().expect("launch");

    let mut ledger = run.broker.get_verification_ledger().expect("ledger");
    ledger.record(ProofRecord {
        kind: ProofKind::FullCheck,
        commit_sha: Some(head.clone()),
        runner: member("rita-reviewer"),
        runner_role: RoleId::Reviewer,
        passed: false,
        summary: format!(
            "failed in {} with state under {}",
            run.repo.display(),
            run.broker.run_dir().display()
        ),
        recorded_at_utc: "2026-12-15T00:00:00Z".to_owned(),
        detail: ProofDetail::FullCheck {
            mode: CheckMode::Full,
            clean_commit: true,
            on_repo_root: true,
        },
    });
    let db = rusqlite::Connection::open(run.broker.run_dir().join("run.db")).expect("open db");
    db.execute(
        "INSERT OR REPLACE INTO meta (key, value) VALUES ('verification_ledger', ?1)",
        rusqlite::params![serde_json::to_string(&ledger).expect("encode ledger")],
    )
    .expect("save ledger");
    drop(db);

    let text = run
        .broker
        .council_check_results(&head)
        .expect("check results text");
    assert!(
        !text.contains(&run.repo.to_string_lossy().into_owned())
            && !text.contains(&run.broker.run_dir().to_string_lossy().into_owned()),
        "host repo/run paths must be redacted from CHECK_RESULTS.txt:\n{text}"
    );
    assert!(!text.contains("rita-reviewer"), "{text}");

    let judge_prompt = compose_worker_prompt(&PromptInputs {
        member_name: &member(J1),
        role: RoleId::Reviewer,
        proof_tier: ProofTier::Standard,
        workflow_mode: WorkflowMode::Standard,
        role_persona: "judge persona",
        profile_hints: &[],
        principles: &[],
        jig_hints: &[],
        brief: "Evaluate diff",
    });
    assert!(
        judge_prompt.contains("council_submit")
            && judge_prompt.contains("You are read-only")
            && !judge_prompt.contains("Put `@name`")
            && !judge_prompt.contains("@coordinator")
            && !judge_prompt.contains("[done]"),
        "blind judge prompt should instruct council_submit and not [done]/@coordinator board rules:\n{judge_prompt}"
    );
}

#[test]
fn audit_p2_8_lock_boundaries_catches_intra_layer_cycle_with_untouched_sibling() {
    let tmp = TempDir::new().expect("tempdir");
    let repo = tmp.path().join("repo");
    let swarm_toml = r#"[project]
name = "cycle-test"

[[boundaries.layers]]
name = "core"
paths = ["src/core/**"]
pure = true
"#;
    init_lf_repo(
        &repo,
        &[
            (".swarm.toml", swarm_toml),
            // Untouched sibling `a.rs` already imports `b.rs`.
            ("src/core/a.rs", "use crate::core::b;\npub fn a() {}\n"),
            ("src/core/b.rs", "pub fn b() {}\n"),
            ("src/core/x.rs", "use crate::core::y;\npub fn x() {}\n"),
            ("src/core/y.rs", "use crate::core::x;\npub fn y() {}\n"),
            ("src/core/clean.rs", "pub fn clean() {}\n"),
        ],
    );
    let (broker, _) = SwarmBroker::open_with_models_config(
        repo.clone(),
        tmp.path().join("run"),
        ModelsConfig::default(),
    )
    .expect("open broker");
    let coord = MemberName::coordinator();
    let spec_auth = broker
        .add_worker(
            &coord,
            worker_params("sam-spec", RoleId::SpecAuthor, WorkspaceMode::Share),
        )
        .expect("add spec-author");
    let rev = broker
        .add_worker(
            &coord,
            worker_params("rita-reviewer", RoleId::Reviewer, WorkspaceMode::Inherit),
        )
        .expect("add reviewer");
    let wt = PathBuf::from(spec_auth.workspace_path);

    let submit_and_approve = |id: &str| {
        broker
            .submit_pdd_spec(
                &spec_auth.name,
                id.to_owned(),
                vec!["INV-1".to_owned()],
                vec!["tests/t.rs".to_owned()],
                Some(ProofTier::Standard),
                Some("echo 'assertion failed'; exit 1".to_owned()),
                None,
            )
            .expect("submit spec");
        broker
            .approve_invariants_as_member(&rev.name, id)
            .expect("approve spec");
    };

    // Case 1: Touching clean.rs does NOT get blamed for pre-existing untouched `x <-> y` cycle.
    let head_clean = commit(
        &wt,
        &[
            ("tests/t.rs", "fn red() {}\n"),
            ("src/core/clean.rs", "pub fn clean() -> u8 { 1 }\n"),
        ],
        "clean edit",
    );
    submit_and_approve("s-clean");
    broker
        .lock_pdd_spec(&coord, "s-clean", Some(head_clean))
        .expect("pre-existing untouched cycle in x<->y must not block clean.rs");

    // Case 2: Remove pre-existing x<->y noise, then edit ONLY `b.rs` to import untouched sibling
    // `a.rs` -> `lock_spec` MUST catch the new cycle `a -> b -> a`.
    let head_cycle = commit(
        &wt,
        &[
            ("src/core/x.rs", "pub fn x() {}\n"),
            ("src/core/y.rs", "pub fn y() {}\n"),
            ("src/core/b.rs", "use crate::core::a;\npub fn b() {}\n"),
        ],
        "introduce cycle with untouched sibling a",
    );
    submit_and_approve("s-cycle");
    let err = broker
        .lock_pdd_spec(&coord, "s-cycle", Some(head_cycle))
        .expect_err("cycle completed through untouched sibling `a.rs` must fail lock_spec")
        .to_string();
    assert!(
        err.contains("a -> b -> a") && err.contains("boundaries"),
        "expected cycle a -> b -> a reported in boundaries error, got: {err}"
    );
}
