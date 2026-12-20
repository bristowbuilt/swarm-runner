//! Compact projections for `hub-mcp` `list_runs` and `run_snapshot` responses.
//!
//! Omits bulky prose (`goal`, ticket goals, decision bodies, board message history,
//! per-turn `final_text` / `turn_usage` logs, and check `output` tails) while keeping
//! every orchestration status field intact.

use serde_json::{Value, json};
use swarm_core::council::CouncilRound;
use swarm_core::gates::{DecisionCard, ProofRecord};
use swarm_core::ids::MemberName;
use swarm_core::ticket::Ticket;
use swarm_core::types::MemberRecord;
use swarm_store::HubRunEntry;

use crate::dto::{RunSnapshotResponse, RunsResponse};

/// Maximum Unicode scalar values kept in `goal_preview` and compact summary previews.
pub(crate) const MAX_GOAL_PREVIEW_CHARS: usize = 240;

/// Truncates `raw` to at most `max_chars` Unicode scalar values (UTF-8 char-safe),
/// appending `'…'` when truncated.
pub(crate) fn truncate_preview(raw: &str, max_chars: usize) -> String {
    let trimmed = raw.trim();
    if trimmed.chars().count() <= max_chars {
        return trimmed.to_owned();
    }
    if max_chars == 0 {
        return String::new();
    }
    let mut out: String = trimmed.chars().take(max_chars.saturating_sub(1)).collect();
    out.push('…');
    out
}

/// Projects `RunsResponse` into a compact list omitting multi-KB `goal` prose.
pub(crate) fn compact_runs(resp: &RunsResponse) -> Value {
    let runs: Vec<Value> = resp.runs.iter().map(compact_run_entry).collect();
    json!({ "runs": runs })
}

/// Projects `RunSnapshotResponse` into a concise orchestration status payload.
pub(crate) fn compact_snapshot(resp: &RunSnapshotResponse) -> Value {
    let snap = &resp.snapshot;
    let council = snap
        .council
        .as_ref()
        .or_else(|| resp.council_rounds.last())
        .map(compact_council);
    let tickets: Vec<Value> = snap
        .tickets
        .iter()
        .map(|t| compact_ticket(t, snap.ticket_builders.get(&t.id)))
        .collect();
    let members: Vec<Value> = resp.members.iter().map(compact_member).collect();
    let decisions: Vec<Value> = snap.decisions.iter().map(compact_decision).collect();
    json!({
        "run": compact_run_entry(&resp.run),
        "state": snap.state,
        "pause_reason": snap.pause_reason,
        "paused_from": snap.paused_from,
        "usage": snap.usage,
        "unreported_cost_turns": snap.unreported_cost_turns,
        "budget": snap.budget,
        "budget_notice": resp.budget_notice,
        "run_root_head": snap.run_root_head,
        "changed_file_count": snap.changed_file_count,
        "unreviewed_commits": snap.unreviewed_commits,
        "completed_council_fix_rounds": snap.completed_council_fix_rounds,
        "tickets": tickets,
        "members": members,
        "decisions": decisions,
        "council": council,
        "council_rounds_count": resp.council_rounds.len(),
        "proofs": latest_proofs(&snap.proofs),
        "total_proofs_count": snap.proofs.len(),
        "messages_count": resp.messages.len(),
        "turn_usage_count": resp.turn_usage.len(),
    })
}

fn compact_run_entry(run: &HubRunEntry) -> Value {
    json!({
        "id": run.id,
        "repo_id": run.repo_id,
        "title": run.title,
        "goal_preview": truncate_preview(&run.goal, MAX_GOAL_PREVIEW_CHARS),
        "rigour": run.rigour,
        "state": run.state,
        "run_branch": run.run_branch,
        "max_cost_usd": run.max_cost_usd,
        "total_cost_usd": run.total_cost_usd,
        "unreported_cost_turns": run.unreported_cost_turns,
        "created_at_utc": run.created_at_utc,
        "updated_at_utc": run.updated_at_utc,
        "finished_at_utc": run.finished_at_utc,
        "applied_at_utc": run.applied_at_utc,
    })
}

fn compact_ticket(ticket: &Ticket, builder: Option<&MemberName>) -> Value {
    json!({
        "id": ticket.id,
        "title": ticket.title,
        "state": ticket.state,
        "depends_on": ticket.depends_on,
        "owned_paths_count": ticket.owned_paths.len(),
        "revision_count": ticket.revision_count,
        "builder": builder,
        "head_sha": ticket.head_sha,
        "merged_sha": ticket.merged_sha,
    })
}

fn compact_member(member: &MemberRecord) -> Value {
    json!({
        "name": member.name,
        "role": member.role,
        "lens": member.lens,
        "ticket_id": member.ticket_id,
        "provider": member.provider,
        "model": member.model,
        "state": member.state,
        "turns_used": member.turns_used,
        "current_turn_started_at": member.current_turn_started_at,
        "last_activity_at": member.last_activity_at,
    })
}

fn compact_decision(card: &DecisionCard) -> Value {
    json!({
        "id": card.id,
        "kind": card.kind,
        "gate_id": card.gate_id,
        "title": card.title,
        "status": card.status,
        "options": card.options,
        "resolution_choice": card.resolution_choice,
    })
}

fn compact_council(round: &CouncilRound) -> Value {
    let dropped: Vec<&MemberName> = round.dropped_judges.iter().map(|d| &d.member).collect();
    let findings: Vec<Value> = round
        .findings
        .iter()
        .map(|f| {
            json!({
                "id": f.id,
                "judge_member": f.judge_member,
                "judge_family": f.judge_family,
                "severity": f.severity,
                "file_path": f.file_path,
                "summary_preview": truncate_preview(&f.summary, MAX_GOAL_PREVIEW_CHARS),
                "auditor": f.auditor,
                "audit_verdict": f.audit_verdict,
            })
        })
        .collect();
    json!({
        "id": round.id,
        "fix_round": round.fix_round,
        "max_fix_rounds": round.max_fix_rounds,
        "status": round.status,
        "degraded_single_family": round.degraded_single_family,
        "expected_judges": round.expected_judges,
        "submitted_judges": round.submitted_judges,
        "dropped_judges": dropped,
        "findings": findings,
        "judge_coverage": round.judge_coverage,
    })
}

fn latest_proofs(proofs: &[ProofRecord]) -> Vec<Value> {
    let mut latest: Vec<&ProofRecord> = Vec::new();
    for proof in proofs {
        if let Some(slot) = latest
            .iter_mut()
            .find(|existing| existing.kind == proof.kind && existing.ticket_id == proof.ticket_id)
        {
            *slot = proof;
        } else {
            latest.push(proof);
        }
    }
    latest
        .into_iter()
        .map(|p| {
            json!({
                "kind": p.kind,
                "ticket_id": p.ticket_id,
                "passed": p.passed,
                "status": p.status,
                "summary_preview": truncate_preview(&p.summary, MAX_GOAL_PREVIEW_CHARS),
                "duration_ms": p.duration_ms,
                "inherited_from_baseline": p.inherited_from_baseline,
                "created_at_utc": p.created_at_utc,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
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
        assert!(
            v["decisions"][0].get("body").is_none() && v["decisions"][0]["status"] == "pending"
        );
        assert_eq!(v["council"]["findings"][0]["severity"], "P1");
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
}
