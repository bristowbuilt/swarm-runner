use swarm_core::controls::RunControlsView;
use swarm_core::council::{CouncilFinding, FindingSeverity, ReviewCoverage};
use swarm_core::gates::{DecisionKind, DecisionStatus, ProofKind};
use swarm_core::ids::{CommitSha, DecisionCardId, RepoId, RunId, TicketId, TreeOid};
use swarm_core::ports::{CheckStatus, TurnStatus};
use swarm_core::scheduler::{PauseReason, RunSnapshot, RunState};
use swarm_core::ticket::TicketState;
use swarm_core::types::{BudgetConfig, MemberState, ModelFamily, Rigour, RoleId, UsageMetrics};
use swarm_store::{BoardMessage, TurnUsageRow};

use super::*;

type Res<T> = Result<T, Box<dyn std::error::Error>>;

fn sample_entry(
    id: &str,
    goal: String,
    state: RunState,
    cost: f64,
    unrep: u32,
) -> Res<HubRunEntry> {
    Ok(HubRunEntry {
        id: RunId::parse(id)?,
        repo_id: RepoId::parse("repo-1")?,
        title: format!("Title {id}"),
        goal,
        rigour: Rigour::Standard,
        state,
        base_branch: "main".to_owned(),
        base_sha: CommitSha::parse(&"a".repeat(40))?,
        run_branch: format!("swarm/{id}"),
        run_root_path: format!("/tmp/{id}"),
        max_cost_usd: Some(25.0),
        max_turns_per_worker: 20,
        total_input_tokens: 1000,
        total_output_tokens: 500,
        total_cost_usd: Some(cost),
        unreported_cost_turns: unrep,
        created_at_utc: "2026-12-20T00:00:00Z".to_owned(),
        updated_at_utc: "2026-12-20T00:10:00Z".to_owned(),
        finished_at_utc: None,
        applied_at_utc: None,
    })
}

#[test]
fn truncate_preview_is_utf8_char_safe_and_bounded() {
    assert_eq!(
        truncate_preview("  short goal  ", MAX_GOAL_PREVIEW_CHARS),
        "short goal"
    );
    let exact = "a".repeat(MAX_GOAL_PREVIEW_CHARS);
    assert_eq!(truncate_preview(&exact, MAX_GOAL_PREVIEW_CHARS), exact);
    let preview = truncate_preview(&"🦀日本語".repeat(100), MAX_GOAL_PREVIEW_CHARS);
    assert_eq!(preview.chars().count(), MAX_GOAL_PREVIEW_CHARS);
    assert!(preview.ends_with('…'));
    assert_eq!(truncate_preview("abc", 0), "");
}

#[test]
fn compact_runs_truncates_goal_and_preserves_required_fields() -> Res<()> {
    let entry = sample_entry("run-big", "G".repeat(60_000), RunState::Running, 3.25, 2)?;
    let compact = compact_runs(&RunsResponse { runs: vec![entry] });
    let item = &compact["runs"][0];
    assert!(item.get("goal").is_none());
    assert_eq!(
        item["goal_preview"].as_str().map(|s| s.chars().count()),
        Some(MAX_GOAL_PREVIEW_CHARS)
    );
    assert_eq!(item["id"], "run-big");
    assert_eq!(item["repo_id"], "repo-1");
    assert_eq!(item["title"], "Title run-big");
    assert_eq!(item["state"], "running");
    assert_eq!(item["rigour"], "standard");
    assert_eq!(item["total_cost_usd"], 3.25);
    assert_eq!(item["max_cost_usd"], 25.0);
    assert_eq!(item["unreported_cost_turns"], 2);
    assert_eq!(item["created_at_utc"], "2026-12-20T00:00:00Z");
    assert_eq!(item["updated_at_utc"], "2026-12-20T00:10:00Z");
    assert_eq!(item["run_branch"], "swarm/run-big");
    assert!(serde_json::to_string(&compact)?.len() < 1024);
    Ok(())
}

fn sample_council(sha: CommitSha, tree: TreeOid, judge: &MemberName) -> Res<CouncilRound> {
    let mut round = CouncilRound::new(
        "council-1".to_owned(),
        sha,
        tree,
        0,
        3,
        vec![
            (judge.clone(), ModelFamily::Claude),
            (MemberName::parse("judge-2")?, ModelFamily::Gemini),
        ],
        false,
    )?;
    round.scope_base_sha = Some(CommitSha::parse(&"c".repeat(40))?);
    round.findings.push(CouncilFinding {
        id: 1,
        judge_member: judge.clone(),
        judge_family: ModelFamily::Claude,
        severity: FindingSeverity::P1,
        file_path: "src/lib.rs".to_owned(),
        summary: "F".repeat(1_000),
        auditor: None,
        audit_verdict: None,
        audit_note: Some("N".repeat(2_000)),
    });
    round.judge_coverage.insert(
        judge.clone(),
        ReviewCoverage::from_submission(
            vec!["src/lib.rs".to_owned()],
            Vec::new(),
            &["src/lib.rs".to_owned()],
        ),
    );
    Ok(round)
}

fn heavy_snapshot(
    sha: &CommitSha,
    tree: &TreeOid,
    ticket_id: &TicketId,
    builder: &MemberName,
    round: CouncilRound,
) -> Res<RunSnapshot> {
    let run_id = RunId::parse("run-heavy")?;
    let mut snap = RunSnapshot::new(
        RepoId::parse("repo-1")?,
        run_id.clone(),
        Rigour::Standard,
        sha.clone(),
        tree.clone(),
        vec![ModelFamily::Claude, ModelFamily::Gemini],
        Vec::new(),
        BudgetConfig::default(),
    )?;
    snap.state = RunState::Paused;
    snap.pause_reason = Some(PauseReason::CouncilEscalated);
    snap.unreported_cost_turns = 3;
    snap.usage.cost_usd = Some(4.5);
    snap.prev_council_head = Some(CommitSha::parse(&"c".repeat(40))?);
    snap.tickets.push(Ticket {
        id: ticket_id.clone(),
        title: "Core".to_owned(),
        goal: "T".repeat(12_000),
        state: TicketState::Merged,
        owned_paths: vec!["src/lib.rs".to_owned()],
        depends_on: Vec::new(),
        acceptance_scenarios: vec!["sc".to_owned()],
        covers_requirements: Vec::new(),
        must_haves: Vec::new(),
        reference_files: Vec::new(),
        wiring: Vec::new(),
        handoff_summary: Some("H".repeat(2_000)),
        base_sha: Some(sha.clone()),
        head_sha: Some(sha.clone()),
        merged_sha: Some(sha.clone()),
        revision_count: 1,
    });
    snap.ticket_builders
        .insert(ticket_id.clone(), builder.clone());
    snap.decisions.push(DecisionCard {
        id: DecisionCardId::parse("dc-1")?,
        run_id,
        kind: DecisionKind::CouncilEscalation,
        gate_id: Some("blind_council".to_owned()),
        code_tree_oid: Some(tree.clone()),
        title: "Escalated".to_owned(),
        body: "B".repeat(8_000),
        options: vec!["approve".to_owned()],
        status: DecisionStatus::Pending,
        resolution_choice: None,
        resolution_note: None,
        reruns: Vec::new(),
    });
    for (passed, status, ts) in [
        (false, CheckStatus::Failed, "2026-12-20T00:01:00Z"),
        (true, CheckStatus::Passed, "2026-12-20T00:02:00Z"),
    ] {
        snap.proofs.push(ProofRecord {
            ticket_id: Some(ticket_id.clone()),
            kind: ProofKind::FastCheck,
            commit_sha: sha.clone(),
            code_tree_oid: tree.clone(),
            actor: builder.clone(),
            passed,
            status,
            summary: "cargo test".to_owned(),
            output: Some("O".repeat(10_000)),
            duration_ms: 500,
            env_keys: vec!["PATH".to_owned()],
            inherited_from_baseline: false,
            created_at_utc: ts.to_owned(),
        });
    }
    snap.council = Some(round);
    Ok(snap)
}

fn heavy_snapshot_fixture() -> Res<RunSnapshotResponse> {
    let sha = CommitSha::parse(&"a".repeat(40))?;
    let tree = TreeOid::parse(&"b".repeat(40))?;
    let ticket_id = TicketId::parse("t-1")?;
    let judge = MemberName::parse("judge-1")?;
    let builder = MemberName::parse("build-t-1")?;
    let round = sample_council(sha.clone(), tree.clone(), &judge)?;
    let snap = heavy_snapshot(&sha, &tree, &ticket_id, &builder, round.clone())?;
    Ok(RunSnapshotResponse {
        run: sample_entry("run-heavy", "G".repeat(30_000), RunState::Paused, 4.5, 3)?,
        snapshot: snap,
        members: vec![MemberRecord {
            name: builder,
            role: RoleId::Builder,
            lens: None,
            blinded: false,
            ticket_id: Some(ticket_id),
            provider: "anthropic".to_owned(),
            model: "claude-sonnet".to_owned(),
            worktree_path: Some("/tmp/wt".to_owned()),
            state: MemberState::Working,
            session_id: Some("sess-1".to_owned()),
            turns_used: 4,
            current_turn_started_at: Some("2026-12-20T00:04:00Z".to_owned()),
            last_activity_at: Some("2026-12-20T00:04:30Z".to_owned()),
        }],
        messages: (0..20)
            .map(|seq| BoardMessage {
                seq,
                channel: "all".to_owned(),
                sender: "coordinator".to_owned(),
                body: "M".repeat(2_000),
                created_at_utc: "2026-12-20T00:01:00Z".to_owned(),
            })
            .collect(),
        turn_usage: vec![TurnUsageRow {
            id: 1,
            member: judge,
            role: Some(RoleId::Verifier),
            ticket_id: None,
            provider: "anthropic".to_owned(),
            model: "claude-sonnet".to_owned(),
            usage: UsageMetrics::default(),
            outcome: TurnStatus::Completed,
            final_text: "X".repeat(15_000),
            error_message: None,
            review_coverage: None,
            created_at_utc: "2026-12-20T00:03:00Z".to_owned(),
        }],
        council_rounds: vec![round],
        controls: RunControlsView::default(),
        budget_notice: None,
        delivery: None,
    })
}

#[test]
fn compact_snapshot_shrinks_50kb_payload_while_preserving_orchestration_fields() -> Res<()> {
    let full = heavy_snapshot_fixture()?;
    let full_bytes = serde_json::to_string(&full)?.len();
    let v = compact_snapshot(&full);
    let compact_bytes = serde_json::to_string(&v)?.len();
    assert!(full_bytes > 100_000 && compact_bytes * 20 < full_bytes);
    assert_eq!(v["state"], "paused");
    assert_eq!(v["pause_reason"], "council_escalated");
    assert_eq!(v["usage"]["cost_usd"], 4.5);
    assert_eq!(v["unreported_cost_turns"], 3);
    assert_eq!(v["prev_council_head"], "c".repeat(40));
    assert!(v["run"].get("goal").is_none());
    assert!(v.get("messages").is_none() && v.get("turn_usage").is_none());
    assert_eq!(
        (v["messages_count"].as_u64(), v["turn_usage_count"].as_u64()),
        (Some(20), Some(1))
    );
    assert!(v["tickets"][0].get("goal").is_none() && v["tickets"][0]["id"] == "t-1");
    assert_eq!(
        v["members"][0]["current_turn_started_at"],
        "2026-12-20T00:04:00Z"
    );
    assert_eq!(v["members"][0]["last_activity_at"], "2026-12-20T00:04:30Z");
    assert!(v["decisions"][0].get("body").is_none() && v["decisions"][0]["status"] == "pending");
    assert_eq!(v["council"]["findings"][0]["severity"], "P1");
    assert_eq!(v["council"]["scope_base_sha"], "c".repeat(40));
    assert_eq!(
        v["council"]["judge_coverage"]["judge-1"]["reviewed_files"],
        json!(["src/lib.rs"])
    );
    assert_eq!(
        (
            v["total_proofs_count"].as_u64(),
            v["proofs"].as_array().map(Vec::len)
        ),
        (Some(2), Some(1))
    );
    assert!(v["proofs"][0]["passed"] == true && v["proofs"][0].get("output").is_none());
    Ok(())
}

#[tokio::test]
async fn compact_council_preserves_fallback_and_separate_counts_after_reopen() -> Res<()> {
    use swarm_core::council::{AuditVerdict, CouncilScopeDisposition};
    use swarm_store::RunStore;

    let mut full = heavy_snapshot_fixture()?;
    let round = full.snapshot.council.as_mut().ok_or("missing council")?;
    round.fix_round = 1;
    round.scope_base_sha = None;
    round.scope_disposition = Some(CouncilScopeDisposition::FallbackIdenticalHead);
    for (severity, verdict) in [
        (FindingSeverity::P0, Some(AuditVerdict::Confirmed)),
        (FindingSeverity::P1, Some(AuditVerdict::Confirmed)),
        (FindingSeverity::P1, Some(AuditVerdict::Duplicate)),
        (FindingSeverity::P1, Some(AuditVerdict::FalsePositive)),
        (FindingSeverity::P0, Some(AuditVerdict::OutOfScope)),
        (FindingSeverity::P2, None),
        (FindingSeverity::P2, None),
    ] {
        let mut finding = round.findings[0].clone();
        finding.id = u64::try_from(round.findings.len())? + 1;
        finding.severity = severity;
        finding.audit_verdict = verdict;
        round.findings.push(finding);
    }
    let dir = tempfile::tempdir()?;
    let db = dir.path().join("run.db");
    RunStore::open(&db)
        .await?
        .save_snapshot(&full.snapshot)
        .await?;
    let store = RunStore::open(&db).await?;
    full.snapshot = store.load_snapshot().await?.ok_or("missing snapshot")?;
    full.council_rounds = store.list_council_rounds().await?;
    let active = compact_snapshot(&full);
    let council = &active["council"];
    assert_eq!(council["scope_disposition"], "fallback_identical_head");
    assert_eq!(
        council["summary"],
        serde_json::json!({
            "raw_reports":8,"confirmed_blockers":2,
            "confirmed_p0":1,"confirmed_p1":1,"duplicates":1,"false_positives":1,
            "out_of_scope":1,"advisories":2,"pending_audits":1
        })
    );
    full.snapshot.council = None;
    assert_eq!(&compact_snapshot(&full)["council"], council);
    Ok(())
}
