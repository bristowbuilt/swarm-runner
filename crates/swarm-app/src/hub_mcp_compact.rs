//! Compact projections for `hub-mcp` `list_runs` and `run_snapshot` responses.
//!
//! Omits bulky prose (`goal`, ticket goals, decision bodies, board message history,
//! per-turn `final_text` / `turn_usage` logs, and check `output` tails) while keeping
//! every orchestration status field intact.

use serde_json::{Value, json};
use swarm_core::council::{CouncilRound, RepairAttempt};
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
    let repairs: Vec<Value> = snap.repair_attempts.iter().map(compact_repair).collect();
    json!({
        "run": compact_run_entry(&resp.run),
        "state": snap.state,
        "delivery": resp.delivery,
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
        "prev_council_head": snap.prev_council_head,
        "tickets": tickets,
        "members": members,
        "decisions": decisions,
        "council": council,
        "council_rounds_count": resp.council_rounds.len(),
        "repair_attempts": repairs,
        "proofs": latest_proofs(&snap.proofs),
        "total_proofs_count": snap.proofs.len(),
        "messages_count": resp.messages.len(),
        "turn_usage_count": resp.turn_usage.len(),
    })
}

fn compact_repair(a: &RepairAttempt) -> Value {
    json!({
        "attempt": a.attempt,
        "predecessor": a.predecessor,
        "round_id": a.round_id,
        "finding_ids": a.finding_ids,
        "failure": a.failure,
        "reason_preview": truncate_preview(&a.reason, MAX_GOAL_PREVIEW_CHARS),
        "head": a.head,
        "recovery_ref": a.recovery_ref,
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
        "open_finding_ids": round.open_findings().iter().map(|f| f.id).collect::<Vec<_>>(),
        "judge_coverage": round.judge_coverage,
        "summary": round.summary(),
        "scope_disposition": round.scope_disposition,
        "scope_base_sha": round.scope_base_sha,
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
#[path = "hub_mcp_compact_tests.rs"]
mod tests;
