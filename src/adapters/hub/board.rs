use std::path::{Path, PathBuf};

use chrono::Utc;

use crate::adapters::drivers::TurnExecutor;
use crate::core::advisor::{BriefStatus, CardStatus};
use crate::core::escalation::{EscalationStatus, SwarmEscalation};
use crate::core::pdd::{
    MemberStatusSummary, PddSignoffContext, PddSpec, SignOffMode, spec_needs_human_signoff,
};
use crate::core::types::RoleId;

use super::SwarmHub;
use super::store::{AdvisorStore, merge_discovered_disk_runs};
use super::types::{
    ActiveSwarm, HubBoardCard, HubError, RegisteredRepo, RepoAttention, lock_hub, truncate_chars,
};

impl<E: TurnExecutor + 'static> SwarmHub<E> {
    /// Derives the cross-repo 4-column Kanban board (`plan`, `in_progress`, `needs_you`, `done`)
    /// directly from persisted interviews, briefs, active swarms, PDD blockers, and completed runs.
    pub fn list_board_cards(&self) -> Result<Vec<HubBoardCard>, HubError> {
        let repos = lock_hub(&self.repos)?.clone();
        let mut cards = Vec::new();
        for repo in repos {
            self.collect_repo_board_cards(&repo, &mut cards);
        }
        Ok(cards)
    }

    fn collect_repo_board_cards(&self, repo: &RegisteredRepo, cards: &mut Vec<HubBoardCard>) {
        let att = self.repo_attention(&repo.id);
        let Ok((_, store)) = self.open_store(&repo.id) else {
            return;
        };
        collect_plan_cards(repo, &store, cards);
        if let Some(active) = self.active_swarm(&repo.id) {
            cards.push(build_active_swarm_card(repo, &att, active));
        }
        collect_interrupted_run_cards(repo, &store, att.active_run_id.as_deref(), cards);
        collect_done_run_cards(repo, &store, att.active_run_id.as_deref(), cards);
    }

    pub fn repo_attention(&self, repo_id: &str) -> RepoAttention {
        let advisor_busy = self.advisor_busy.lock().is_ok_and(|s| s.contains(repo_id));
        let (
            pending_interviews,
            pending_briefs,
            latest_completed,
            interrupted_run_id,
            all_escalations,
        ) = self
            .open_store(repo_id)
            .ok()
            .map_or((0, 0, false, None, Vec::new()), |(_, store)| {
                let ints = store.list_interview_cards().map_or(0, |v| {
                    v.into_iter()
                        .filter(|c| c.status == CardStatus::Pending)
                        .count()
                });
                let briefs = store.list_brief_proposals().map_or(0, |v| {
                    v.into_iter()
                        .filter(|b| b.status == BriefStatus::Pending)
                        .count()
                });
                let runs = store.list_run_records().unwrap_or_default();
                let done = runs.first().is_some_and(|r| r.status == "completed");
                let interrupted = runs
                    .iter()
                    .find(|r| is_resumable_run_status(&r.status))
                    .map(|r| (r.run_id.clone(), r.status.clone()));
                let escalations = store.list_escalations().unwrap_or_default();
                (ints, briefs, done, interrupted, escalations)
            });
        let (interrupted_run_id, resumable_status) = match interrupted_run_id {
            Some((id, status)) => (Some(id), Some(status)),
            None => (None, None),
        };

        let Some(active) = self.active_swarm(repo_id) else {
            let stage = derive_inactive_stage(
                resumable_status.as_deref(),
                pending_interviews,
                pending_briefs,
                latest_completed,
            );
            return RepoAttention {
                active_run_id: None,
                interrupted_run_id,
                pending_pdd_approvals: 0,
                pending_human_mentions: 0,
                latest_human_mention: None,
                pending_escalations: 0,
                triaging_escalations: 0,
                active_escalations: Vec::new(),
                pending_interviews,
                pending_briefs,
                stage: stage.to_owned(),
                advisor_busy,
            };
        };
        let specs = active.broker.list_pdd_specs().unwrap_or_default();
        let active_escalations: Vec<SwarmEscalation> = all_escalations
            .into_iter()
            .filter(|e| {
                e.run_id == active.run_id
                    && matches!(
                        e.status,
                        EscalationStatus::PendingAdvisor | EscalationStatus::AwaitingUser
                    )
            })
            .collect();
        let pending_escalations = active_escalations
            .iter()
            .filter(|e| e.status == EscalationStatus::AwaitingUser)
            .count();
        let triaging_escalations = active_escalations
            .iter()
            .filter(|e| e.status == EscalationStatus::PendingAdvisor)
            .count();
        let pending_human_mentions = pending_escalations;
        let members = active.broker.list_members().unwrap_or_default();
        // No swarm-level sign-off policy is stored yet; default to autonomous Phase 1 review.
        let sign_off_mode = SignOffMode::Autonomous;
        let pending_pdd_approvals = count_specs_needing_human_signoff(
            &specs,
            &members,
            sign_off_mode,
            pending_escalations > 0,
        );
        let stage = derive_active_stage(pending_escalations, &specs, &members, sign_off_mode);
        RepoAttention {
            active_run_id: Some(active.run_id),
            interrupted_run_id,
            pending_pdd_approvals,
            pending_human_mentions,
            latest_human_mention: None,
            pending_escalations,
            triaging_escalations,
            active_escalations,
            pending_interviews,
            pending_briefs,
            stage: stage.to_owned(),
            advisor_busy,
        }
    }
}

fn count_specs_needing_human_signoff(
    specs: &[PddSpec],
    members: &[crate::core::board::MemberRecord],
    sign_off_mode: SignOffMode,
    has_unresolved_human_escalation: bool,
) -> usize {
    let member_summaries: Vec<MemberStatusSummary> = members
        .iter()
        .map(|m| MemberStatusSummary {
            role: m.role,
            state: m.state,
        })
        .collect();
    specs
        .iter()
        .filter(|s| {
            spec_needs_human_signoff(&PddSignoffContext {
                is_locked: s.is_locked(),
                has_sign_off: s.sign_off.is_some(),
                sign_off_mode,
                has_unresolved_human_escalation,
                members: &member_summaries,
            })
        })
        .count()
}

fn derive_inactive_stage(
    resumable_status: Option<&str>,
    pending_interviews: usize,
    pending_briefs: usize,
    latest_completed: bool,
) -> &'static str {
    if let Some(status) = resumable_status {
        if status == "paused" {
            "paused"
        } else {
            "interrupted"
        }
    } else if pending_interviews > 0 {
        "needs_interview"
    } else if pending_briefs > 0 {
        "brief_ready"
    } else if latest_completed {
        "ready"
    } else {
        "idle"
    }
}

fn derive_active_stage(
    pending_human_mentions: usize,
    specs: &[PddSpec],
    members: &[crate::core::board::MemberRecord],
    sign_off_mode: SignOffMode,
) -> &'static str {
    if count_specs_needing_human_signoff(specs, members, sign_off_mode, pending_human_mentions > 0)
        > 0
    {
        return "needs_signoff";
    }
    if pending_human_mentions > 0 {
        return "needs_human";
    }
    let has_active_reviewer = members.iter().any(|m| {
        matches!(
            m.role,
            RoleId::Reviewer | RoleId::FormalVerifier | RoleId::VisualCritic | RoleId::Qa
        ) && m.state == crate::core::types::MemberState::Working
    });
    if has_active_reviewer {
        return "reviewing";
    }
    let has_active_builder = members.iter().any(|m| {
        matches!(m.role, RoleId::Builder | RoleId::Tester)
            && m.state == crate::core::types::MemberState::Working
    });
    if has_active_builder {
        return "building";
    }
    let has_spec_worker = members.iter().any(|m| {
        matches!(m.role, RoleId::SpecAuthor | RoleId::SpecChallenger)
            && m.state != crate::core::types::MemberState::Killed
    });
    if has_spec_worker || specs.iter().any(|s| !s.is_locked()) {
        return "spec";
    }
    if members.iter().any(|m| {
        matches!(
            m.role,
            RoleId::Reviewer | RoleId::FormalVerifier | RoleId::VisualCritic | RoleId::Qa
        )
    }) {
        return "reviewing";
    }
    if members
        .iter()
        .any(|m| matches!(m.role, RoleId::Builder | RoleId::Tester))
    {
        return "building";
    }
    "planning"
}

fn collect_plan_cards(repo: &RegisteredRepo, store: &AdvisorStore, cards: &mut Vec<HubBoardCard>) {
    if let Ok(interviews) = store.list_interview_cards() {
        for card in interviews
            .into_iter()
            .filter(|c| c.status == CardStatus::Pending)
        {
            let q_count = card.questions.len();
            cards.push(HubBoardCard {
                id: card.id.clone(),
                column: "plan".to_owned(),
                kind: "interview".to_owned(),
                repo_id: repo.id.clone(),
                repo_name: repo.name.clone(),
                title: card.title.clone(),
                subtitle: format!(
                    "Advisor asked {q_count} clarifying question{}",
                    if q_count == 1 { "" } else { "s" }
                ),
                badge: "Interview".to_owned(),
                target_tab: "advisor".to_owned(),
                run_id: None,
                brief: None,
                timestamp_utc: card.created_at_utc.clone(),
                interview: Some(card),
                escalation: None,
            });
        }
    }
    if let Ok(briefs) = store.list_brief_proposals() {
        for brief in briefs
            .into_iter()
            .filter(|b| b.status == BriefStatus::Pending)
        {
            cards.push(HubBoardCard {
                id: brief.id.clone(),
                column: "plan".to_owned(),
                kind: "brief".to_owned(),
                repo_id: repo.id.clone(),
                repo_name: repo.name.clone(),
                title: brief.title.clone(),
                subtitle: truncate_chars(brief.goal.lines().next().unwrap_or(""), 90),
                badge: "Brief ready".to_owned(),
                target_tab: "advisor".to_owned(),
                run_id: None,
                interview: None,
                escalation: None,
                timestamp_utc: brief.created_at_utc.clone(),
                brief: Some(brief),
            });
        }
    }
}

fn build_active_swarm_card(
    repo: &RegisteredRepo,
    att: &RepoAttention,
    active: ActiveSwarm,
) -> HubBoardCard {
    let primary_escalation = att
        .active_escalations
        .iter()
        .find(|e| e.status == EscalationStatus::AwaitingUser)
        .cloned();
    let (column, badge, subtitle, target_tab, escalation) = if att.pending_pdd_approvals > 0 {
        (
            "needs_you",
            "Sign-off",
            "PDD spec ready — approve invariants to unlock build".to_owned(),
            "overview",
            None,
        )
    } else if att.pending_escalations > 0 {
        let subtitle = primary_escalation
            .as_ref()
            .and_then(|e| e.user_title.as_deref())
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .map_or_else(
                || "Advisor prepared a decision for your review".to_owned(),
                |t| truncate_chars(t, 120),
            );
        (
            "needs_you",
            "Decision",
            subtitle,
            "overview",
            primary_escalation,
        )
    } else if att.triaging_escalations > 0 {
        (
            "in_progress",
            "Triaging",
            "Advisor is reviewing a swarm question".to_owned(),
            "overview",
            None,
        )
    } else {
        (
            "in_progress",
            match att.stage.as_str() {
                "spec" => "Spec",
                "building" => "Building",
                "reviewing" => "Reviewing",
                _ => "Running",
            },
            format!("Active swarm · stage: {}", att.stage),
            "overview",
            None,
        )
    };
    HubBoardCard {
        id: active.run_id.clone(),
        column: column.to_owned(),
        kind: "swarm".to_owned(),
        repo_id: repo.id.clone(),
        repo_name: repo.name.clone(),
        title: active.title,
        subtitle,
        badge: badge.to_owned(),
        target_tab: target_tab.to_owned(),
        run_id: Some(active.run_id),
        brief: None,
        interview: None,
        escalation,
        timestamp_utc: active.started_at_utc,
    }
}

pub(super) fn reconcile_interrupted_runs(repos: &[RegisteredRepo]) {
    for repo in repos {
        let repo_path = PathBuf::from(&repo.path);
        // `AdvisorStore::open` creates `<repo>/.swarm`; skip missing repos and non-absolute
        // paths (such as synthetic Windows paths opened on Unix in `tests/pdd_win_paths.rs`) so
        // startup never materializes ghost `.swarm` directories.
        if !repo_path.is_absolute() || !repo_path.join(".swarm").is_dir() {
            continue;
        }
        let Ok(store) = AdvisorStore::open(&repo_path) else {
            continue;
        };
        let Ok(runs) = store.list_run_records() else {
            continue;
        };
        for mut rec in runs {
            if rec.status != "running" {
                continue;
            }
            "interrupted".clone_into(&mut rec.status);
            rec.finished_at_utc = Some(Utc::now().to_rfc3339());
            if rec.summary.trim().is_empty() {
                "Interrupted by hub restart — board & worktrees preserved. Click Resume to continue."
                    .clone_into(&mut rec.summary);
            }
            if store.upsert_run_record(&rec).is_ok() {
                let _ = store.append_message(
                    "system",
                    &format!(
                        "Swarm `{}` was interrupted by a hub restart. Its board and worktrees are intact — click **Resume Swarm** to continue.",
                        rec.run_id
                    ),
                    Some("run_interrupted"),
                    Some(&rec.run_id),
                );
            }
        }
    }
}

fn is_resumable_run_status(status: &str) -> bool {
    matches!(status, "interrupted" | "paused")
}

fn format_paused_run_subtitle(summary: &str) -> String {
    let line = summary.lines().next().unwrap_or("").trim();
    if line.is_empty() {
        return "Paused — fix the tool or PATH, then click to resume.".to_owned();
    }
    let stripped = line.strip_prefix("[spawn-blocked]").map_or(line, str::trim);
    if let Some((_, rest)) = stripped.split_once("(program: ")
        && let Some((program_path, err)) = rest.split_once(") — error: ")
    {
        return format!(
            "Paused — can't start {} ({})",
            program_path.trim(),
            err.trim()
        );
    }
    stripped.to_owned()
}

fn collect_interrupted_run_cards(
    repo: &RegisteredRepo,
    store: &AdvisorStore,
    active_run_id: Option<&str>,
    cards: &mut Vec<HubBoardCard>,
) {
    let Ok(runs) = store.list_run_records() else {
        return;
    };
    for run in runs
        .into_iter()
        .filter(|r| is_resumable_run_status(&r.status) && Some(r.run_id.as_str()) != active_run_id)
    {
        let is_paused = run.status == "paused";
        let subtitle = if is_paused {
            format_paused_run_subtitle(&run.summary)
        } else {
            "Interrupted by restart — board & worktrees preserved. Click to resume.".to_owned()
        };
        let badge = if is_paused { "Paused" } else { "Interrupted" };
        cards.push(HubBoardCard {
            id: run.run_id.clone(),
            column: "needs_you".to_owned(),
            kind: "interrupted_run".to_owned(),
            repo_id: repo.id.clone(),
            repo_name: repo.name.clone(),
            title: if run.title.trim().is_empty() {
                run.run_id.clone()
            } else {
                run.title
            },
            subtitle,
            badge: badge.to_owned(),
            target_tab: "overview".to_owned(),
            run_id: Some(run.run_id),
            brief: None,
            interview: None,
            escalation: None,
            timestamp_utc: run.finished_at_utc.unwrap_or(run.started_at_utc),
        });
    }
}

fn collect_done_run_cards(
    repo: &RegisteredRepo,
    store: &AdvisorStore,
    active_run_id: Option<&str>,
    cards: &mut Vec<HubBoardCard>,
) {
    let Ok(mut runs) = store.list_run_records() else {
        return;
    };
    merge_discovered_disk_runs(Path::new(&repo.path), &mut runs);
    for run in runs
        .into_iter()
        .filter(|r| !is_resumable_run_status(&r.status) && Some(r.run_id.as_str()) != active_run_id)
        .take(4)
    {
        let summary_line = if run.summary.trim().is_empty() {
            format!("Status: {}", run.status)
        } else {
            truncate_chars(run.summary.lines().next().unwrap_or(""), 96)
        };
        cards.push(HubBoardCard {
            id: run.run_id.clone(),
            column: "done".to_owned(),
            kind: "run".to_owned(),
            repo_id: repo.id.clone(),
            repo_name: repo.name.clone(),
            title: if run.title.trim().is_empty() {
                run.run_id.clone()
            } else {
                run.title
            },
            subtitle: summary_line,
            badge: if run.status == "completed" {
                "Landed".to_owned()
            } else {
                run.status
            },
            target_tab: "overview".to_owned(),
            run_id: Some(run.run_id),
            brief: None,
            interview: None,
            escalation: None,
            timestamp_utc: run.finished_at_utc.unwrap_or(run.started_at_utc),
        });
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use tempfile::TempDir;

    use super::*;
    use crate::adapters::drivers::{BoxTurnFuture, TurnOutcome, TurnRequest};
    use crate::adapters::hub::types::RunRecord;
    use crate::core::types::{ProofTier, WorkflowMode};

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

    #[test]
    fn paused_run_is_reported_as_resumable_in_repo_attention_and_needs_you_board()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = TempDir::new()?;
        let repo_dir = tmp.path().join("repo-paused");
        std::fs::create_dir_all(&repo_dir)?;
        let hub = SwarmHub::open(tmp.path().join("hub-home"), Arc::new(NoopExecutor))?;
        let reg = hub.register_repo(&repo_dir)?;

        let store = AdvisorStore::open(&repo_dir)?;
        store.upsert_run_record(&RunRecord {
            run_id: "run-spawn-paused".to_owned(),
            title: "Blocked Run".to_owned(),
            goal: "Verify paused run is resumable".to_owned(),
            run_dir: repo_dir
                .join(".swarm/runs/run-spawn-paused")
                .to_string_lossy()
                .into_owned(),
            proof_tier: ProofTier::Stateful,
            workflow_mode: WorkflowMode::Standard,
            status: "paused".to_owned(),
            started_at_utc: Utc::now().to_rfc3339(),
            finished_at_utc: Some(Utc::now().to_rfc3339()),
            summary: "Spawn failed 3x for /usr/local/bin/claude".to_owned(),
        })?;

        let att = hub.repo_attention(&reg.id);
        assert_eq!(att.active_run_id, None);
        assert_eq!(att.interrupted_run_id.as_deref(), Some("run-spawn-paused"));
        assert_eq!(att.stage, "paused");

        let cards = hub.list_board_cards()?;
        let needs_you: Vec<_> = cards
            .iter()
            .filter(|c| c.column == "needs_you" && c.run_id.as_deref() == Some("run-spawn-paused"))
            .collect();
        assert_eq!(needs_you.len(), 1);
        assert_eq!(needs_you[0].kind, "interrupted_run");
        assert_eq!(needs_you[0].badge, "Paused");
        assert!(
            !cards
                .iter()
                .any(|c| c.column == "done" && c.run_id.as_deref() == Some("run-spawn-paused")),
            "paused run must not be filed under done"
        );
        Ok(())
    }
}
