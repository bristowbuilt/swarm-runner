//! PDD Specification for Ticket T2 (`feat-c3-council-ui-persistence`):
//! `run.db` Council Persistence, Hub API, Desktop UI Scorecard & Jev Cards, and PR Body Summary.
//!
//! Invariants:
//! - INV-C3-1: Idempotent SQLite migration on pre-existing `run.db` without council tables, plus
//!   full cold broker close/reopen persistence for multi-round council evaluations (Stage 1 +
//!   Stage 2 + Stage 3 + Fix Round delta) and Jev (`t=0`, `t=spec`, `t=pr`) receipts.
//! - INV-C3-2: Hub REST API endpoints `GET /api/repos/{repo_id}/runs/{run_id}/council` and
//!   `GET /api/repos/{repo_id}/runs/{run_id}/jev` serve exact structured JSON for both active and
//!   historical runs, gracefully handle runs with no council/Jev data, return 404 on missing
//!   repo/run, and NEVER leak vault secrets.
//! - INV-C3-3: Pure Markdown formatters (`format_council_pr_summary`, `format_jev_pr_summary`,
//!   `build_swarm_pr_body_with_reports`) produce compact scorecard + remediation delta + Jev
//!   tables, omit empty sections cleanly, redact secrets, and strip raw `.swarm/` paths.
//! - INV-C3-4: Compiled `HUB_HTML` obeys `INV-A7` (zero external URLs/`@import`/`cdn.`) and
//!   renders Council Scorecard + Jev Routing Receipt cards cleanly in a real Node JS VM via
//!   `renderVerificationSection`, escaping untrusted XSS payloads safely and hiding both cards
//!   on legacy runs without council/Jev data.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::too_many_lines,
    clippy::float_cmp,
    clippy::similar_names,
    reason = "PDD specification test suite"
)]

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use rusqlite::Connection;
use serde_json::{Value, json};
use tempfile::TempDir;
use tower::ServiceExt;

use swarm_runner::adapters::broker::{AddWorkerParams, SwarmBroker};
use swarm_runner::adapters::config::{ModelsConfig, save_global_models_config};
use swarm_runner::adapters::drivers::{BoxTurnFuture, TurnExecutor, TurnOutcome, TurnRequest};
use swarm_runner::adapters::hub::SwarmHub;
use swarm_runner::adapters::hub::lifecycle::github_pr::render_run_pr_body;
use swarm_runner::adapters::hub_web::{HUB_HTML, build_hub_router};
use swarm_runner::adapters::secrets::set_secret;
use swarm_runner::core::council::{
    AppealBullet, AppealDecision, AppealRuling, AppealSubmission, CouncilFinalVerdict,
    CouncilFinding, CouncilFindingView, CouncilJudgeEvent, CouncilJudgeSummary,
    CouncilRemediationDelta, CouncilRoundRecord, CouncilRoundSummary, CouncilRunSummary,
    CouncilSubmitPayload, CouncilTriageCounts, CouncilVerdict, DEFAULT_COUNCIL_RUBRIC_CATEGORIES,
    FindingSeverity, FixVerifyItem, FixVerifyStatus, FixVerifySubmission, JudgeSubmission,
    Rule5Tag, TriageDisposition, TriageEntry, format_council_pr_summary,
};
use swarm_runner::core::github::build_swarm_pr_body_with_reports;
use swarm_runner::core::jev::{
    DEFAULT_JEV_CONFIDENCE_THRESHOLD, DEFAULT_JEV_MODEL, DecisionSource, JevAnswer,
    JevDecisionReceipt, JevGatedDecision, JevPhase, ResolvedLaunchPlan, ReviewGateMode,
    format_jev_pr_summary, summarize_jev_receipts,
};
use swarm_runner::core::providers::ModelFamily;
use swarm_runner::core::types::{MemberName, ProofTier, RoleId, WorkflowMode, WorkspaceMode};

#[derive(Debug, Default)]
struct NoopExecutor;

impl TurnExecutor for NoopExecutor {
    fn execute_turn(&self, _req: TurnRequest) -> BoxTurnFuture<'_> {
        Box::pin(async move {
            Ok(TurnOutcome {
                session_id: None,
                final_text: String::new(),
                quota_exhausted: false,
            })
        })
    }
}

/// Cross-platform hermetic git repo initializer persisting LF line endings in `.git/config`.
fn init_temp_git_repo(dir: &Path) {
    fs::create_dir_all(dir).expect("mkdir repo");
    let run_git = |args: &[&str]| {
        let out = Command::new("git")
            .args(args)
            .current_dir(dir)
            .output()
            .expect("spawn git");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    };
    run_git(&["init", "-q"]);
    run_git(&["config", "core.autocrlf", "false"]);
    run_git(&["config", "core.eol", "lf"]);
    run_git(&["config", "user.email", "c3-spec@local"]);
    run_git(&["config", "user.name", "C3 Spec"]);
    fs::write(dir.join("README.md"), "# c3 test repo\n").unwrap();
    run_git(&["add", "-A"]);
    run_git(&["commit", "-q", "-m", "initial"]);
}

fn category_scores_with_deduction(deduction: u32) -> BTreeMap<String, u32> {
    let mut map = BTreeMap::new();
    let mut rem = deduction;
    for (name, max_pts) in DEFAULT_COUNCIL_RUBRIC_CATEGORIES {
        let d = rem.min(max_pts);
        rem -= d;
        map.insert(name.to_owned(), max_pts - d);
    }
    map
}

fn sample_council_summary(secret_sentinel: Option<&str>) -> CouncilRunSummary {
    let leak_suffix = secret_sentinel.map_or_else(String::new, |s| format!(" token={s}"));
    CouncilRunSummary {
        head_sha: "abc1234deadbeef".to_owned(),
        rounds: vec![
            CouncilRoundSummary {
                round_id: "r1".to_owned(),
                head_sha: "abc1234deadbeef".to_owned(),
                fix_round: 0,
                panel_mean: 87.5,
                hard_gates_passed: true,
                status: "remediation_required".to_owned(),
            },
            CouncilRoundSummary {
                round_id: "r2".to_owned(),
                head_sha: "def5678cafebabe".to_owned(),
                fix_round: 1,
                panel_mean: 94.0,
                hard_gates_passed: true,
                status: "passed".to_owned(),
            },
        ],
        judges: vec![
            CouncilJudgeSummary {
                judge_id: "judge-google".to_owned(),
                family: ModelFamily::Google,
                verdict: CouncilVerdict::Ship,
                initial_score: 86,
                final_score: 95,
                category_scores: category_scores_with_deduction(5),
                strengths: vec!["Pure core boundaries".to_owned()],
                weaknesses: vec!["Add edge test".to_owned()],
            },
            CouncilJudgeSummary {
                judge_id: "judge-anthropic".to_owned(),
                family: ModelFamily::Anthropic,
                verdict: CouncilVerdict::ShipWithCleanup,
                initial_score: 89,
                final_score: 93,
                category_scores: category_scores_with_deduction(7),
                strengths: vec!["Strict error handling".to_owned()],
                weaknesses: Vec::new(),
            },
        ],
        panel_mean: 94.0,
        hard_gates_passed: true,
        triage_counts: CouncilTriageCounts {
            conceded: 1,
            baseline_proven: 1,
            appealed_upheld: 1,
            appealed_dismissed: 0,
        },
        remediation_delta: Some(CouncilRemediationDelta {
            fix_round: 1,
            resolved_count: 1,
            still_open_count: 0,
            initial_mean: 87.5,
            final_mean: 94.0,
        }),
        final_verdict: CouncilFinalVerdict::Ship,
        findings: vec![
            CouncilFindingView {
                id: "f-p1-1".to_owned(),
                judge_id: "judge-google".to_owned(),
                severity: FindingSeverity::P1,
                file: "src/adapters/store.rs".to_owned(),
                line: Some(142),
                mechanism: format!(
                    "Missing index on council_judges(round_id) reading .swarm/run.db{leak_suffix}"
                ),
                rule5_tag: Rule5Tag::None,
                disposition: Some(TriageDisposition::Concede),
                appeal_ruling: None,
                fix_status: Some(FixVerifyStatus::Resolved),
            },
            CouncilFindingView {
                id: "f-base-2".to_owned(),
                judge_id: "judge-anthropic".to_owned(),
                severity: FindingSeverity::P1,
                file: "src/legacy.rs".to_owned(),
                line: Some(18),
                mechanism: "Legacy parser unchanged from base".to_owned(),
                rule5_tag: Rule5Tag::InheritedBaselineGap,
                disposition: Some(TriageDisposition::BaselineProven),
                appeal_ruling: None,
                fix_status: None,
            },
            CouncilFindingView {
                id: "f-app-3".to_owned(),
                judge_id: "judge-google".to_owned(),
                severity: FindingSeverity::P2,
                file: "ui/hub/js/06c_verification_panel.js".to_owned(),
                line: Some(410),
                mechanism: "Spec conflict with backend contract".to_owned(),
                rule5_tag: Rule5Tag::SpecConflict,
                disposition: Some(TriageDisposition::AppealDefensible),
                appeal_ruling: Some(AppealRuling::Uphold),
                fix_status: None,
            },
        ],
    }
}

fn sample_jev_receipts(secret_sentinel: Option<&str>) -> Vec<JevDecisionReceipt> {
    let ans = |choice: &str, conf: f64| {
        let mut probs = BTreeMap::new();
        probs.insert(choice.to_owned(), conf);
        JevAnswer {
            choice: choice.to_owned(),
            probabilities: probs,
            confidence: conf,
        }
    };
    let leak_note = secret_sentinel.map_or_else(
        || "timeout reading .swarm/plan.json".to_owned(),
        |s| format!("timeout with key={s} at .swarm/run.db"),
    );

    vec![
        JevDecisionReceipt {
            id: "dec_launch_01".to_owned(),
            model: DEFAULT_JEV_MODEL.to_owned(),
            phase: JevPhase::Launch,
            answers: BTreeMap::from([
                ("proof_tier".to_owned(), ans("standard", 0.94)),
                ("review_gate".to_owned(), ans("two_judge_council", 0.91)),
                ("needs_scouts".to_owned(), ans("yes", 0.62)),
            ]),
            latency_ms: 285,
            cost_usd: 0.00028,
            fallback_used: false,
            fallback_reason: None,
        },
        JevDecisionReceipt {
            id: "dec_spec_02".to_owned(),
            model: DEFAULT_JEV_MODEL.to_owned(),
            phase: JevPhase::Spec,
            answers: BTreeMap::from([("persistence_reopen".to_owned(), ans("required", 0.88))]),
            latency_ms: 240,
            cost_usd: 0.00019,
            fallback_used: false,
            fallback_reason: None,
        },
        JevDecisionReceipt {
            id: "dec_pr_03".to_owned(),
            model: DEFAULT_JEV_MODEL.to_owned(),
            phase: JevPhase::PrTriage,
            answers: BTreeMap::new(),
            latency_ms: 3001,
            cost_usd: 0.0,
            fallback_used: true,
            fallback_reason: Some(leak_note),
        },
    ]
}

fn sample_launch_plan_with_override() -> ResolvedLaunchPlan {
    ResolvedLaunchPlan {
        workflow_mode: WorkflowMode::Standard,
        workflow_mode_source: DecisionSource::JevLocked,
        proof_tier: ProofTier::Standard,
        proof_tier_source: DecisionSource::ExplicitOverride,
        needs_formal: false,
        needs_formal_source: DecisionSource::DeterministicDefault,
        needs_benchmark: false,
        needs_benchmark_source: DecisionSource::DeterministicDefault,
        review_gate: ReviewGateMode::TwoJudgeCouncil,
        review_gate_source: DecisionSource::JevLocked,
        needs_scouts: false,
        needs_scouts_source: DecisionSource::DeterministicDefault,
        needs_visual_critic: true,
        needs_visual_critic_source: DecisionSource::JevLocked,
        needs_verify_pack_extension: false,
        needs_verify_pack_extension_source: DecisionSource::DeterministicDefault,
        needs_exploratory_qa: false,
        needs_exploratory_qa_source: DecisionSource::DeterministicDefault,
        multi_ticket_batch: true,
        multi_ticket_batch_source: DecisionSource::JevLocked,
        gated: BTreeMap::from([(
            "review_gate".to_owned(),
            JevGatedDecision::Locked {
                choice: "two_judge_council".to_owned(),
                confidence: 0.91,
            },
        )]),
    }
}

fn populate_council_in_broker(broker: &SwarmBroker, summary: &CouncilRunSummary) {
    let r1_summary = CouncilRunSummary {
        rounds: vec![summary.rounds[0].clone()],
        remediation_delta: None,
        final_verdict: CouncilFinalVerdict::Rework,
        panel_mean: 87.5,
        ..summary.clone()
    };
    broker
        .record_council_round(&CouncilRoundRecord {
            round_id: "r1".to_owned(),
            head_sha: "abc1234deadbeef".to_owned(),
            fix_round: 0,
            hard_gates_passed: true,
            status: "remediation_required".to_owned(),
            created_at_utc: "2026-12-12T10:00:00Z".to_owned(),
            summary: r1_summary,
        })
        .expect("record r1");

    broker
        .record_council_judge_event(&CouncilJudgeEvent {
            round_id: "r1".to_owned(),
            stage: "judge".to_owned(),
            head_sha: "abc1234deadbeef".to_owned(),
            judge_id: "judge-google".to_owned(),
            payload: CouncilSubmitPayload::Judge(JudgeSubmission {
                judge_id: "judge-google".to_owned(),
                family: ModelFamily::Google,
                verdict: CouncilVerdict::Rework,
                category_scores: category_scores_with_deduction(14),
                findings: vec![CouncilFinding {
                    id: "f-p1-1".to_owned(),
                    severity: FindingSeverity::P1,
                    file: "src/adapters/store.rs".to_owned(),
                    line: Some(142),
                    mechanism: summary.findings[0].mechanism.clone(),
                    trigger_scenario: Some("Two writers save the same row at once".to_owned()),
                    root_cause: Some("The store write is not serialized".to_owned()),
                    suggested_fix: None,
                    rule5_tag: Rule5Tag::None,
                }],
                strengths: vec!["Pure core boundaries".to_owned()],
                weaknesses: vec!["Add edge test".to_owned()],
            }),
            recorded_at_utc: "2026-12-12T10:01:00Z".to_owned(),
        })
        .expect("record stage 1 judge");

    broker
        .record_council_triage(
            "r1",
            "abc1234deadbeef",
            &[
                TriageEntry {
                    finding_id: "f-p1-1".to_owned(),
                    judge_id: "judge-google".to_owned(),
                    severity: FindingSeverity::P1,
                    disposition: TriageDisposition::Concede,
                    rationale: "Real missing index".to_owned(),
                    appeal_bullets: vec![],
                },
                TriageEntry {
                    finding_id: "f-base-2".to_owned(),
                    judge_id: "judge-anthropic".to_owned(),
                    severity: FindingSeverity::P1,
                    disposition: TriageDisposition::BaselineProven,
                    rationale: "Unchanged from base".to_owned(),
                    appeal_bullets: vec![],
                },
                TriageEntry {
                    finding_id: "f-app-3".to_owned(),
                    judge_id: "judge-google".to_owned(),
                    severity: FindingSeverity::P2,
                    disposition: TriageDisposition::AppealDefensible,
                    rationale: "Backend spec authoritative".to_owned(),
                    appeal_bullets: vec![AppealBullet {
                        file: "docs/api.md".to_owned(),
                        line: Some(12),
                        citation: "docs/api.md:12".to_owned(),
                        rationale: "Authoritative contract".to_owned(),
                    }],
                },
            ],
        )
        .expect("record stage 2 triage");

    broker
        .record_council_judge_event(&CouncilJudgeEvent {
            round_id: "r1".to_owned(),
            stage: "appeal".to_owned(),
            head_sha: "abc1234deadbeef".to_owned(),
            judge_id: "judge-google".to_owned(),
            payload: CouncilSubmitPayload::Appeal(AppealSubmission {
                judge_id: "judge-google".to_owned(),
                decisions: vec![AppealDecision {
                    finding_id: "f-app-3".to_owned(),
                    ruling: AppealRuling::Uphold,
                    rationale: "Confirmed".to_owned(),
                    score_delta: 2,
                }],
                adjusted_total_score: Some(88),
            }),
            recorded_at_utc: "2026-12-12T10:02:00Z".to_owned(),
        })
        .expect("record stage 3 appeal");

    broker
        .record_council_judge_event(&CouncilJudgeEvent {
            round_id: "r2".to_owned(),
            stage: "fix_verify".to_owned(),
            head_sha: "def5678cafebabe".to_owned(),
            judge_id: "judge-google".to_owned(),
            payload: CouncilSubmitPayload::FixVerify(FixVerifySubmission {
                judge_id: "judge-google".to_owned(),
                fix_round: 1,
                items: vec![FixVerifyItem {
                    finding_id: "f-p1-1".to_owned(),
                    status: FixVerifyStatus::Resolved,
                    note: "Index added and verified".to_owned(),
                }],
            }),
            recorded_at_utc: "2026-12-12T10:05:00Z".to_owned(),
        })
        .expect("record fix_verify");

    broker
        .record_council_round(&CouncilRoundRecord {
            round_id: "r2".to_owned(),
            head_sha: "def5678cafebabe".to_owned(),
            fix_round: 1,
            hard_gates_passed: true,
            status: "passed".to_owned(),
            created_at_utc: "2026-12-12T10:06:00Z".to_owned(),
            summary: summary.clone(),
        })
        .expect("record r2 final");
}

async fn get_json(router: &axum::Router, uri: &str) -> (StatusCode, Value) {
    let req = Request::builder()
        .method("GET")
        .uri(uri)
        .body(Body::empty())
        .unwrap();
    let resp = router.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let val: Value = serde_json::from_slice(&bytes)
        .unwrap_or_else(|_| json!({ "raw": String::from_utf8_lossy(&bytes).to_string() }));
    (status, val)
}

fn extract_inline_scripts(html: &str) -> String {
    let mut out = String::new();
    let mut rest = html;
    while let Some(start) = rest.find("<script>") {
        let after_start = &rest[start + "<script>".len()..];
        if let Some(end) = after_start.find("</script>") {
            out.push_str(&after_start[..end]);
            out.push('\n');
            rest = &after_start[end + "</script>".len()..];
        } else {
            break;
        }
    }
    out
}

// =========================================================================
// INV-C3-1: SQLite Legacy Migration + Cold Broker Close/Reopen Round-Trip
// =========================================================================

#[test]
fn inv_c3_1_legacy_run_db_migration_and_cold_reopen_council_and_jev_persistence() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    init_temp_git_repo(&repo);
    let run_dir = tmp.path().join("legacy-run");
    fs::create_dir_all(&run_dir).unwrap();
    let db_path = run_dir.join("run.db");

    // 1. Seed a pre-existing legacy `run.db` WITHOUT any `council_*` tables!
    {
        let conn = Connection::open(&db_path).expect("create legacy run.db");
        conn.execute_batch(
            "CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
             CREATE TABLE channels (name TEXT PRIMARY KEY, topic TEXT NOT NULL, creator TEXT NOT NULL, archived INTEGER NOT NULL DEFAULT 0);
             CREATE TABLE messages (seq INTEGER PRIMARY KEY AUTOINCREMENT, timestamp_utc TEXT NOT NULL, channel TEXT NOT NULL, sender TEXT NOT NULL, text TEXT NOT NULL, signals_json TEXT NOT NULL);
             CREATE TABLE members (name TEXT PRIMARY KEY, role TEXT NOT NULL, parent TEXT, model TEXT NOT NULL, workspace_mode TEXT NOT NULL, workspace_path TEXT NOT NULL, channels_json TEXT NOT NULL, state TEXT NOT NULL, wake_mode TEXT NOT NULL, wait_since INTEGER NOT NULL DEFAULT 0, last_read_seq INTEGER NOT NULL DEFAULT 0, last_post_seq INTEGER NOT NULL DEFAULT 0, last_error TEXT, auth_token TEXT NOT NULL UNIQUE);
             CREATE TABLE pdd_specs (spec_id TEXT PRIMARY KEY, spec_json TEXT NOT NULL);
             CREATE TABLE jev_receipts (seq INTEGER PRIMARY KEY AUTOINCREMENT, receipt_id TEXT NOT NULL, phase TEXT NOT NULL, receipt_json TEXT NOT NULL);",
        )
        .expect("seed legacy tables");
    }

    // 2. Open SwarmBroker on the legacy DB -> idempotent migration, empty council summary = None.
    let summary = sample_council_summary(None);
    let receipts = sample_jev_receipts(None);
    {
        let (broker, _) = SwarmBroker::open(repo.clone(), run_dir.clone())
            .expect("legacy run.db must migrate cleanly on open");
        assert!(
            broker
                .get_council_summary()
                .expect("load empty council")
                .is_none(),
            "legacy run without council rows must return Ok(None)"
        );

        populate_council_in_broker(&broker, &summary);
        for r in &receipts {
            broker.append_jev_receipt(r).expect("append jev receipt");
        }
        broker
            .set_jev_launch_plan(&sample_launch_plan_with_override())
            .expect("save jev launch plan");
    }
    // Broker is completely dropped here (cold teardown).

    // 3. Reopen fresh from disk and verify full multi-round council + Jev survival!
    {
        let (reopened, _) = SwarmBroker::open(repo, run_dir).expect("reopen migrated run.db cold");
        let loaded = reopened
            .get_council_summary()
            .expect("load council summary")
            .expect("persisted council summary must survive reopen");
        assert_eq!(loaded.rounds.len(), 2);
        assert_eq!(loaded.judges.len(), 2);
        assert!((loaded.panel_mean - 94.0).abs() < 0.01);
        assert!(loaded.hard_gates_passed);
        assert_eq!(loaded.triage_counts, summary.triage_counts);
        assert_eq!(loaded.final_verdict, CouncilFinalVerdict::Ship);
        let delta = loaded
            .remediation_delta
            .expect("remediation_delta must survive reopen");
        assert_eq!(delta.fix_round, 1);
        assert_eq!(delta.resolved_count, 1);
        assert_eq!(delta.still_open_count, 0);
        assert!((delta.final_mean - 94.0).abs() < 0.01);
        assert_eq!(loaded.findings.len(), 3);

        let loaded_receipts = reopened.get_jev_receipts().expect("load jev receipts");
        assert_eq!(loaded_receipts.len(), 3);
        assert_eq!(loaded_receipts[0].phase, JevPhase::Launch);
        assert_eq!(loaded_receipts[1].phase, JevPhase::Spec);
        assert_eq!(loaded_receipts[2].phase, JevPhase::PrTriage);

        // 4. Verify normalized per-stage rows (`council_judges` & `council_triage`) survive cold reopen!
        let r1_events = reopened
            .list_council_judge_events("r1")
            .expect("list r1 judge events");
        assert_eq!(
            r1_events.len(),
            2,
            "r1 must persist both Stage 1 (judge) and Stage 3 (appeal) rows: {r1_events:?}"
        );
        assert!(
            r1_events
                .iter()
                .any(|e| e.stage == "judge" && e.judge_id == "judge-google"),
            "missing persisted Stage 1 judge row: {r1_events:?}"
        );
        assert!(
            r1_events
                .iter()
                .any(|e| e.stage == "appeal" && e.judge_id == "judge-google"),
            "missing persisted Stage 3 appeal row: {r1_events:?}"
        );

        let r2_events = reopened
            .list_council_judge_events("r2")
            .expect("list r2 judge events");
        assert_eq!(
            r2_events.len(),
            1,
            "r2 must persist Fix Round fix_verify row: {r2_events:?}"
        );
        assert_eq!(r2_events[0].stage, "fix_verify");
        assert_eq!(r2_events[0].judge_id, "judge-google");

        let r1_triage = reopened
            .list_council_triage("r1")
            .expect("list r1 triage rows");
        assert_eq!(
            r1_triage.len(),
            3,
            "r1 must persist all 3 Stage 2 triage rows: {r1_triage:?}"
        );
        assert!(
            r1_triage
                .iter()
                .any(|t| t.finding_id == "f-p1-1" && t.disposition == TriageDisposition::Concede)
        );
        assert!(r1_triage.iter().any(|t| {
            t.finding_id == "f-base-2" && t.disposition == TriageDisposition::BaselineProven
        }));
        assert!(r1_triage.iter().any(|t| {
            t.finding_id == "f-app-3" && t.disposition == TriageDisposition::AppealDefensible
        }));
    }
}

// =========================================================================
// INV-C3-2: Hub HTTP REST API (`/council` and `/jev`) Active + Historical + Redaction
// =========================================================================

#[tokio::test]
async fn inv_c3_2_hub_rest_council_and_jev_endpoints_active_historical_and_secret_safe() {
    let tmp = TempDir::new().unwrap();
    let repo_dir = tmp.path().join("repo-hub");
    init_temp_git_repo(&repo_dir);
    let hub_home = tmp.path().join("hub-home");
    save_global_models_config(&hub_home, &ModelsConfig::default()).unwrap();

    // Plant a unique sentinel secret in the Hub vault to verify zero leakage in API responses.
    let sentinel = "sk-or-v1-C3-SENTINEL-SECRET-99887766";
    set_secret(&hub_home, "OPENROUTER_API_KEY", sentinel).expect("save vault secret");

    let hub = Arc::new(SwarmHub::open(hub_home, Arc::new(NoopExecutor)).expect("open hub"));
    let reg = hub.register_repo(&repo_dir).expect("register repo");
    let router = build_hub_router(Arc::clone(&hub));

    // 1. Create a historical run on disk (`<repo>/.swarm/runs/hist-run-1/run.db`) with council + Jev data
    //    that accidentally contains the sentinel secret string in diagnostic text.
    let hist_run_id = "hist-run-1";
    let hist_dir = repo_dir.join(".swarm/runs").join(hist_run_id);
    {
        let (broker, _) =
            SwarmBroker::open(repo_dir.clone(), hist_dir).expect("open historical broker");
        let summary = sample_council_summary(Some(sentinel));
        populate_council_in_broker(&broker, &summary);
        for r in &sample_jev_receipts(Some(sentinel)) {
            broker.append_jev_receipt(r).expect("append jev");
        }
        broker
            .set_jev_launch_plan(&sample_launch_plan_with_override())
            .expect("set launch plan");
    }

    // 2. Also create a legacy historical run with NO council or Jev data.
    let empty_run_id = "hist-empty-1";
    {
        let empty_dir = repo_dir.join(".swarm/runs").join(empty_run_id);
        let (_broker, _) =
            SwarmBroker::open(repo_dir.clone(), empty_dir).expect("open empty historical broker");
    }

    // 3. Query historical `/council` endpoint (strict `{ run_id, council }` envelope).
    let (st_c, body_c) = get_json(
        &router,
        &format!("/api/repos/{}/runs/{hist_run_id}/council", reg.id),
    )
    .await;
    assert_eq!(st_c, StatusCode::OK, "historical /council failed: {body_c}");
    let raw_c = serde_json::to_string(&body_c).unwrap();
    assert!(
        !raw_c.contains(sentinel),
        "CRITICAL: /council leaked vault secret: {raw_c}"
    );
    assert_eq!(body_c["run_id"], json!(hist_run_id));
    let council_obj = body_c
        .get("council")
        .filter(|v| v.is_object())
        .expect("/council must return { run_id, council: { ... } } envelope");
    assert_eq!(council_obj["panel_mean"], json!(94.0));
    assert_eq!(council_obj["hard_gates_passed"], json!(true));
    assert_eq!(council_obj["judges"].as_array().map(Vec::len), Some(2));
    assert_eq!(council_obj["triage_counts"]["conceded"], json!(1));
    assert_eq!(council_obj["triage_counts"]["baseline_proven"], json!(1));
    assert_eq!(council_obj["remediation_delta"]["fix_round"], json!(1));

    // 4. Query historical `/jev` endpoint.
    let (st_j, body_j) = get_json(
        &router,
        &format!("/api/repos/{}/runs/{hist_run_id}/jev", reg.id),
    )
    .await;
    assert_eq!(st_j, StatusCode::OK, "historical /jev failed: {body_j}");
    let raw_j = serde_json::to_string(&body_j).unwrap();
    assert!(
        !raw_j.contains(sentinel),
        "CRITICAL: /jev leaked vault secret: {raw_j}"
    );
    let receipts_arr = body_j
        .get("receipts")
        .and_then(Value::as_array)
        .or_else(|| body_j.pointer("/jev/receipts").and_then(Value::as_array))
        .expect("/jev response must expose receipts array");
    assert_eq!(receipts_arr.len(), 3);

    // 4b. Real UI board endpoint `GET /runs/{repo_id}/{run_id}/board` (consumed by 06_run_overview_diff.js
    //     and passed directly to `renderVerificationSection`) MUST expose redacted `council` & `jev`!
    let (st_b, body_b) = get_json(&router, &format!("/runs/{}/{hist_run_id}/board", reg.id)).await;
    assert_eq!(st_b, StatusCode::OK, "/runs/.../board failed: {body_b}");
    let raw_b = serde_json::to_string(&body_b).unwrap();
    assert!(
        !raw_b.contains(sentinel),
        "CRITICAL: /runs/.../board leaked vault secret: {raw_b}"
    );
    assert_eq!(
        body_b["council"]["panel_mean"],
        json!(94.0),
        "live /runs/.../board must surface council summary for UI verification panel: {body_b}"
    );
    assert_eq!(
        body_b["jev"]["receipts"].as_array().map(Vec::len),
        Some(3),
        "live /runs/.../board must surface jev summary for UI verification panel: {body_b}"
    );

    // 5. Legacy run with no council/Jev returns 200 cleanly (null/empty, no error) on API & /board.
    let (st_ec, body_ec) = get_json(
        &router,
        &format!("/api/repos/{}/runs/{empty_run_id}/council", reg.id),
    )
    .await;
    assert_eq!(st_ec, StatusCode::OK, "empty /council failed: {body_ec}");
    assert_eq!(body_ec["run_id"], json!(empty_run_id));
    assert!(
        body_ec["council"].is_null(),
        "empty run must have council=null: {body_ec}"
    );

    let (st_ej, body_ej) = get_json(
        &router,
        &format!("/api/repos/{}/runs/{empty_run_id}/jev", reg.id),
    )
    .await;
    assert_eq!(st_ej, StatusCode::OK, "empty /jev failed: {body_ej}");
    let empty_arr = body_ej
        .get("receipts")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    assert_eq!(empty_arr.len(), 0);

    let (st_eb, body_eb) =
        get_json(&router, &format!("/runs/{}/{empty_run_id}/board", reg.id)).await;
    assert_eq!(
        st_eb,
        StatusCode::OK,
        "empty /runs/.../board failed: {body_eb}"
    );
    assert!(
        body_eb.get("council").is_none_or(Value::is_null),
        "legacy run /board must have council=null or absent: {body_eb}"
    );
    assert!(
        body_eb.get("jev").is_none_or(Value::is_null),
        "legacy run /board must have jev=null or absent: {body_eb}"
    );

    // 5b. Lifecycle PR body seam (`render_run_pr_body`) wires persisted council + Jev summaries
    //     from run.db into PR bodies with secret redaction and zero `.swarm/` leakage.
    let lifecycle_pr_body = render_run_pr_body(
        &hub,
        &reg.id,
        hist_run_id,
        "Lifecycle PR Body",
        "Delivered Batch B features",
        &[71],
    );
    assert!(
        lifecycle_pr_body.contains("## Lifecycle PR Body")
            && lifecycle_pr_body.contains("Closes #71")
            && lifecycle_pr_body.contains("94.0")
            && lifecycle_pr_body.contains("87.5"),
        "lifecycle render_run_pr_body must include council scorecard & remediation delta:\n{lifecycle_pr_body}"
    );
    assert!(
        lifecycle_pr_body.contains("t=0") || lifecycle_pr_body.to_ascii_lowercase().contains("jev"),
        "lifecycle render_run_pr_body must include Jev summary:\n{lifecycle_pr_body}"
    );
    assert!(
        !lifecycle_pr_body.contains(sentinel) && !lifecycle_pr_body.contains(".swarm/"),
        "lifecycle PR body must redact vault secrets and omit .swarm/ paths:\n{lifecycle_pr_body}"
    );

    // 6. Launch an active run and verify live `/council` and `/jev` routes resolve from live broker.
    let brief = hub
        .create_brief_proposal(
            &reg.id,
            "Active run test",
            "Verify active council/jev endpoints",
            &[],
            ProofTier::Standard,
        )
        .expect("create brief");
    let launched = hub
        .launch_brief(&reg.id, &brief.id, None, None, None)
        .expect("launch active swarm");
    let active_broker = hub
        .resolve_run_broker(&reg.id, &launched.run_id)
        .expect("resolve active broker");
    populate_council_in_broker(&active_broker, &sample_council_summary(Some(sentinel)));
    active_broker
        .append_jev_receipt(&sample_jev_receipts(Some(sentinel))[0])
        .expect("append active jev");

    let (st_ac, body_ac) = get_json(
        &router,
        &format!("/api/repos/{}/runs/{}/council", reg.id, launched.run_id),
    )
    .await;
    assert_eq!(st_ac, StatusCode::OK, "active /council failed: {body_ac}");
    assert!(!serde_json::to_string(&body_ac).unwrap().contains(sentinel));
    assert_eq!(body_ac["run_id"], json!(launched.run_id));
    let active_c = body_ac
        .get("council")
        .filter(|v| v.is_object())
        .expect("active /council must return { run_id, council: { ... } } envelope");
    assert_eq!(active_c["panel_mean"], json!(94.0));

    let (st_aj, body_aj) = get_json(
        &router,
        &format!("/api/repos/{}/runs/{}/jev", reg.id, launched.run_id),
    )
    .await;
    assert_eq!(st_aj, StatusCode::OK, "active /jev failed: {body_aj}");
    assert!(!serde_json::to_string(&body_aj).unwrap().contains(sentinel));

    hub.stop_active_swarm(&reg.id).expect("stop active swarm");

    // 7. Unknown repo or unknown run -> 404 Not Found.
    let (st_404_repo, _) = get_json(&router, "/api/repos/no-such-repo/runs/r1/council").await;
    assert_eq!(st_404_repo, StatusCode::NOT_FOUND);
    let (st_404_run, _) = get_json(
        &router,
        &format!("/api/repos/{}/runs/no-such-run/jev", reg.id),
    )
    .await;
    assert_eq!(st_404_run, StatusCode::NOT_FOUND);
}

// =========================================================================
// INV-C3-3: Pure Markdown PR Body & `#main [done]` Formatters
// =========================================================================

#[test]
fn inv_c3_3_markdown_pr_formatters_table_delta_redaction_and_graceful_omission() {
    let sentinel = "ghp_C3_SUPER_SECRET_TOKEN_XYZ";
    let secrets = vec![sentinel.to_owned()];

    let council = sample_council_summary(Some(sentinel));
    let jev_receipts = sample_jev_receipts(Some(sentinel));
    let jev_summary = summarize_jev_receipts(
        &jev_receipts,
        DEFAULT_JEV_CONFIDENCE_THRESHOLD,
        Some(sample_launch_plan_with_override()),
    );

    // 1. Council PR summary includes compact scorecard, judge scores, triage, remediation delta,
    //    NEVER leaks secret sentinel, and NEVER exposes raw `.swarm/` paths.
    let council_md = format_council_pr_summary(&council, &secrets);
    assert!(
        council_md.contains("94.0") && council_md.contains("100"),
        "council summary must display panel mean out of 100:\n{council_md}"
    );
    assert!(
        council_md.contains("judge-google") && council_md.contains("judge-anthropic"),
        "council summary must list both judges:\n{council_md}"
    );
    assert!(
        council_md.contains("87.5") && council_md.contains("94.0"),
        "council summary must display remediation delta (87.5 -> 94.0):\n{council_md}"
    );
    assert!(
        !council_md.contains(sentinel),
        "council PR summary MUST redact secrets:\n{council_md}"
    );
    assert!(
        !council_md.contains(".swarm/"),
        "council PR summary MUST omit raw .swarm/ paths:\n{council_md}"
    );

    // 2. Jev PR summary includes phases, latency/cost, NEVER leaks secrets or `.swarm/` paths.
    let jev_md = format_jev_pr_summary(&jev_summary, &secrets);
    assert!(
        jev_md.contains("t=0") || jev_md.to_ascii_lowercase().contains("launch"),
        "jev PR summary must display launch phase:\n{jev_md}"
    );
    assert!(
        jev_md.contains("ms") && jev_md.contains('$'),
        "jev PR summary must display latency (ms) and cost ($):\n{jev_md}"
    );
    assert!(
        !jev_md.contains(sentinel),
        "jev PR summary MUST redact secrets:\n{jev_md}"
    );
    assert!(
        !jev_md.contains(".swarm/"),
        "jev PR summary MUST omit raw .swarm/ paths:\n{jev_md}"
    );

    // 3. Full PR body builder appends Council + Jev sections cleanly and omits them when absent.
    let full_body = build_swarm_pr_body_with_reports(
        "Batch B Council Engine",
        "run-2026-01",
        "Shipped council engine and UI",
        &[71],
        Some(&council),
        Some(&jev_summary),
        &secrets,
    );
    assert!(full_body.contains("## Batch B Council Engine"));
    assert!(full_body.contains("Closes #71"));
    assert!(full_body.contains("94.0"));
    assert!(!full_body.contains(sentinel));
    assert!(!full_body.contains(".swarm/"));

    let plain_body = build_swarm_pr_body_with_reports(
        "Simple Fix",
        "run-2026-02",
        "Fixed typo",
        &[],
        None,
        None,
        &secrets,
    );
    assert!(plain_body.contains("## Simple Fix"));
    assert!(
        !plain_body
            .to_ascii_lowercase()
            .contains("council scorecard"),
        "PR body must omit council section when no council ran:\n{plain_body}"
    );
    assert!(
        !plain_body.to_ascii_lowercase().contains("jev routing"),
        "PR body must omit Jev section when no Jev ran:\n{plain_body}"
    );

    // Empty council summary returns empty string.
    let empty_council = CouncilRunSummary {
        head_sha: "abc".to_owned(),
        rounds: Vec::new(),
        judges: Vec::new(),
        panel_mean: 0.0,
        hard_gates_passed: false,
        triage_counts: CouncilTriageCounts::default(),
        remediation_delta: None,
        final_verdict: CouncilFinalVerdict::Pending,
        findings: Vec::new(),
    };
    assert_eq!(format_council_pr_summary(&empty_council, &[]), "");
}

#[test]
fn inv_c3_3_main_done_post_appends_compact_council_and_jev_summary() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("done-repo");
    init_temp_git_repo(&repo);
    let hub_home = tmp.path().join("hub-home");
    save_global_models_config(&hub_home, &ModelsConfig::default()).unwrap();
    let sentinel = "sk-or-v1-C3-DONE-SENTINEL-443322";
    set_secret(&hub_home, "OPENROUTER_API_KEY", sentinel).expect("save vault secret");

    let run_dir = tmp.path().join("run-done");
    let (broker, _) =
        SwarmBroker::open_for_hub(repo.clone(), run_dir, &hub_home).expect("open_for_hub");
    broker.set_proof_tier(ProofTier::Fast).expect("fast tier");

    // Record a clean builder change + passing Hard Gates so terminal [done] succeeds.
    let bld = broker
        .add_worker(
            &MemberName::coordinator(),
            AddWorkerParams {
                name: "builder-1".to_owned(),
                role: RoleId::Builder,
                model: Some("neon".to_owned()),
                workspace: WorkspaceMode::Share,
                brief: "build feature".to_owned(),
                channels: vec![],
                fork: None,
                owned_paths: vec![],
            },
        )
        .expect("add builder");
    let rev = broker
        .add_worker(
            &MemberName::coordinator(),
            AddWorkerParams {
                name: "reviewer-1".to_owned(),
                role: RoleId::Reviewer,
                model: Some("opus".to_owned()),
                workspace: WorkspaceMode::Inherit,
                brief: "review feature".to_owned(),
                channels: vec![],
                fork: None,
                owned_paths: vec![],
            },
        )
        .expect("add reviewer");
    let wt = broker.member_workspace_path(&bld.name).expect("wt");
    fs::write(wt.join("README.md"), "# updated\n").unwrap();
    for args in [
        &["add", "-A"][..],
        &["commit", "-q", "-m", "update readme"][..],
    ] {
        let out = Command::new("git")
            .args(args)
            .current_dir(&wt)
            .output()
            .expect("git in wt");
        assert!(out.status.success());
    }
    broker
        .record_qa_signoff(&rev.name, Some(&bld.name), true, "ok", "verified", vec![])
        .expect("builder signoff");
    broker
        .record_qa_signoff(&rev.name, None, true, "whole run ok", "verified", vec![])
        .expect("whole run signoff");
    broker
        .run_checks(&rev.name, None, true, None)
        .expect("full check pass");

    // Persist council scorecard + Jev receipts (containing sentinel + `.swarm/` path).
    populate_council_in_broker(&broker, &sample_council_summary(Some(sentinel)));
    for r in &sample_jev_receipts(Some(sentinel)) {
        broker.append_jev_receipt(r).expect("append jev");
    }

    let post = broker
        .post_message_with_gate(
            &MemberName::coordinator(),
            Some("main"),
            "[done] All Batch B tickets merged.",
            None,
        )
        .expect("terminal [done] must succeed once gates pass");
    assert!(
        post.text.contains("94.0") && post.text.contains("87.5"),
        "#main [done] closing summary must include council scorecard & remediation delta:\n{}",
        post.text
    );
    assert!(
        post.text.contains("t=0") || post.text.to_ascii_lowercase().contains("jev"),
        "#main [done] closing summary must include Jev routing summary:\n{}",
        post.text
    );
    assert!(
        !post.text.contains(sentinel) && !post.text.contains(".swarm/"),
        "#main [done] closing summary must redact secrets and omit raw .swarm/ paths:\n{}",
        post.text
    );
}

// =========================================================================
// INV-C3-4: Hub/Desktop UI Scorecard + Jev Cards VM Contract & XSS Safety
// =========================================================================

#[test]
fn inv_c3_4_hub_html_renders_council_and_jev_cards_safely_and_hides_on_legacy_runs() {
    // 1. Verify INV-A7 self-contained constraint on compiled HUB_HTML.
    let lower_html = HUB_HTML.to_ascii_lowercase();
    for forbidden in ["http://", "https://", "@import", "cdn."] {
        assert!(
            !lower_html.contains(forbidden),
            "INV-A7 violated in HUB_HTML: contains forbidden literal '{forbidden}'"
        );
    }

    // 2. Execute the actual compiled inline JS from HUB_HTML inside Node's vm module
    //    (written to a temp .js file for full Windows + macOS cross-platform CI hygiene).
    let tmp = TempDir::new().unwrap();
    let inline_js_path = tmp.path().join("hub_inline.js");
    fs::write(&inline_js_path, extract_inline_scripts(HUB_HTML)).expect("write hub_inline.js");

    let mut xss_council = sample_council_summary(None);
    xss_council.findings[0].mechanism =
        "Untrusted <img src=x onerror=alert(1)> and <script>evil()</script> payload".to_owned();
    let jev_summary = summarize_jev_receipts(
        &sample_jev_receipts(None),
        DEFAULT_JEV_CONFIDENCE_THRESHOLD,
        Some(sample_launch_plan_with_override()),
    );

    let rich_board = json!({
        "head_sha": "def5678cafebabe",
        "proof_tier": "standard",
        "obligations": [],
        "proofs": [],
        "council": xss_council,
        "jev": jev_summary,
    });
    let legacy_board = json!({
        "head_sha": "111222333444",
        "proof_tier": "standard",
        "obligations": [],
        "proofs": [],
    });

    let rich_path = tmp.path().join("rich_board.json");
    let legacy_path = tmp.path().join("legacy_board.json");
    fs::write(&rich_path, serde_json::to_vec(&rich_board).unwrap()).unwrap();
    fs::write(&legacy_path, serde_json::to_vec(&legacy_board).unwrap()).unwrap();

    let harness_path = tmp.path().join("verify_ui.js");
    let harness_code = r"
const fs = require('fs');
const vm = require('vm');
const makeEl = () => ({
  classList: { toggle() {}, add() {}, remove() {}, contains() { return false; } },
  addEventListener() {},
  setAttribute() {},
  getAttribute() { return 'dark'; },
  dataset: {},
  style: {},
  innerHTML: '',
  textContent: '',
  children: [],
  querySelector: () => null,
  querySelectorAll: () => [],
});
global.window = {
  addEventListener() {},
  location: { protocol: 'http:', host: '127.0.0.1:7742', search: '', pathname: '/', hash: '' },
  matchMedia: () => ({ matches: true, addEventListener() {} }),
};
global.location = global.window.location;
global.WebSocket = class { constructor() {} close() {} send() {} addEventListener() {} };
global.fetch = async () => ({ ok: false, status: 503, json: async () => ({}), text: async () => '' });
global.localStorage = { getItem() { return null; }, setItem() {} };
global.document = {
  documentElement: makeEl(),
  body: makeEl(),
  getElementById: () => makeEl(),
  querySelector: () => makeEl(),
  querySelectorAll: () => [],
  addEventListener() {},
  createElement: () => makeEl(),
};
const inlineCode = fs.readFileSync(process.argv[2], 'utf8');
vm.runInThisContext(inlineCode, { filename: 'hub_inline.js' });
const rich = JSON.parse(fs.readFileSync(process.argv[3], 'utf8'));
const legacy = JSON.parse(fs.readFileSync(process.argv[4], 'utf8'));
const richHtml = renderVerificationSection(rich, { repoId: 'r1', runId: 'run1' });
const legacyHtml = renderVerificationSection(legacy, { repoId: 'r1', runId: 'run0' });
process.stdout.write(JSON.stringify({ richHtml, legacyHtml }), () => process.exit(0));
";
    fs::write(&harness_path, harness_code).expect("write verify_ui.js");

    let out = Command::new("node")
        .arg(&harness_path)
        .arg(&inline_js_path)
        .arg(&rich_path)
        .arg(&legacy_path)
        .output()
        .expect("run node UI verification harness");
    assert!(
        out.status.success(),
        "node UI harness failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    let parsed: Value = serde_json::from_slice(&out.stdout).expect("parse harness json");
    let rich_html = parsed["richHtml"].as_str().expect("richHtml string");
    let legacy_html = parsed["legacyHtml"].as_str().expect("legacyHtml string");

    // Council Scorecard card assertions:
    assert!(
        rich_html.contains("94.0")
            && rich_html.contains("judge-google")
            && rich_html.contains("judge-anthropic"),
        "rendered verification HTML must include Council Scorecard mean and per-judge scores:\n{rich_html}"
    );
    assert!(
        rich_html.contains("src/adapters/store.rs") && rich_html.contains("142"),
        "rendered Council Scorecard findings drawer must include exact file:line:\n{rich_html}"
    );
    assert!(
        rich_html.contains("87.5"),
        "rendered Council Scorecard must surface remediation delta when Fix Round ran:\n{rich_html}"
    );
    // Strict XSS escaping:
    assert!(
        !rich_html.contains("<img src=x onerror=alert(1)>")
            && !rich_html.contains("<script>evil()</script>"),
        "XSS payload MUST be escaped in rendered Council findings:\n{rich_html}"
    );
    assert!(
        rich_html.contains("&lt;img src=x onerror=alert(1)&gt;")
            || rich_html.contains("&lt;script&gt;evil()&lt;/script&gt;"),
        "escaped finding text should still be visibly preserved:\n{rich_html}"
    );

    // Jev Routing & Classifier Receipts card assertions:
    let rich_lower = rich_html.to_ascii_lowercase();
    assert!(
        rich_lower.contains("jev") && (rich_html.contains("t=0") || rich_lower.contains("launch")),
        "rendered verification HTML must include Jev Routing Receipts card:\n{rich_html}"
    );
    assert!(
        rich_lower.contains("locked")
            && rich_lower.contains("advisory")
            && rich_lower.contains("fallback"),
        "Jev card must distinguish locked, advisory, and fallback states:\n{rich_html}"
    );
    assert!(
        rich_html.contains("285") && rich_html.contains('$'),
        "Jev card must render latency (ms) and cost ($):\n{rich_html}"
    );
    assert!(
        rich_lower.contains("override"),
        "Jev card must show override indicator when explicit override won:\n{rich_html}"
    );

    // Legacy run hides both cards cleanly (zero visual noise).
    let legacy_lower = legacy_html.to_ascii_lowercase();
    assert!(
        !legacy_lower.contains("council") && !legacy_lower.contains("jev"),
        "legacy run without council/jev data must hide both cards:\n{legacy_html}"
    );
}
