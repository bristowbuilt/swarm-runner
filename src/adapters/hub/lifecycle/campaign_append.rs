use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::sync::Arc;

use crate::adapters::broker::SwarmBroker;
use crate::adapters::drivers::TurnExecutor;
use crate::adapters::hub::SwarmHub;
use crate::adapters::hub::store::AdvisorStore;
use crate::adapters::hub::types::{ActiveSwarm, AddedBatchTicket, HubError, HubEvent};
use crate::core::board::MemberRecord;
use crate::core::campaign::{
    AddTicketRefusal, BatchRunPhase, ExistingTicketContext, RunningBatchContext,
    extract_brief_owned_paths, format_mid_run_ticket_notice, validate_add_ticket_to_batch,
};
use crate::core::completion::is_independent_qa_role;
use crate::core::ticket::{Ticket, ticket_of};
use crate::core::types::{MemberName, MemberState, PlanGoal, RoleId, Seq, SwarmPlan};

impl<E: TurnExecutor + 'static> SwarmHub<E> {
    /// Appends a pending brief proposal as a new ticket (`t<N+1>`) to an already-running Batch,
    /// enforcing all mid-run refusal guards with zero side effects on refusal and reusing the
    /// launch-time per-ticket broker/plan/store/board steps on success.
    pub fn add_ticket_to_running_batch(
        self: &Arc<Self>,
        repo_id: &str,
        run_id: &str,
        brief_id: &str,
        depends_on: Option<Vec<String>>,
    ) -> Result<AddedBatchTicket, HubError> {
        let (_repo, store) = self.open_store(repo_id)?;
        let active = self.resolve_live_batch_for_append(repo_id, run_id, &store)?;
        let brief = store.get_brief_proposal(brief_id)?;
        let broker = Arc::clone(&active.broker);

        let proof_tier = broker.get_proof_tier()?;
        let workflow_mode = broker.get_workflow_mode()?;
        let live_tickets = broker.get_tickets()?;
        let members = broker.list_members()?;
        let channels = broker.list_channels()?;
        let existing_plan = load_existing_plan(broker.run_dir());
        let phase = detect_live_batch_phase(&active, &broker, &live_tickets, &members)?;

        let existing_tickets =
            build_existing_ticket_contexts(&store, &live_tickets, &members, existing_plan.as_ref());
        let existing_channels = channels
            .into_iter()
            .map(|c| c.name.as_str().to_owned())
            .collect();

        let ctx = RunningBatchContext {
            run_id: run_id.to_owned(),
            proof_tier,
            workflow_mode,
            phase,
            existing_tickets,
            existing_channels,
        };
        let raw_deps = depends_on.unwrap_or_default();
        let campaign_ticket =
            validate_add_ticket_to_batch(&ctx, &brief, &raw_deps, &[]).map_err(|refusal| {
                if refusal.is_conflict() {
                    HubError::BatchAddConflict(refusal.plain_words_message())
                } else {
                    HubError::BatchAddInvalid(refusal.plain_words_message())
                }
            })?;

        let coordinator = MemberName::coordinator();
        let updated_tickets = broker
            .append_ticket(campaign_ticket.to_run_ticket())
            .map_err(|err| match err {
                crate::adapters::broker::BrokerError::Core(
                    crate::core::error::CoreError::InvalidConfig(_),
                ) => HubError::BatchAddConflict(
                    "Another ticket was just added to this running batch at the same time; retry adding this brief or queue it for the next run instead."
                        .to_owned(),
                ),
                other => HubError::Broker(other),
            })?;
        broker.create_channel(
            &coordinator,
            &campaign_ticket.channel,
            &campaign_ticket.title,
        )?;

        let mut plan = existing_plan.unwrap_or_else(|| SwarmPlan {
            goal: PlanGoal {
                title: active.title.clone(),
                line: String::new(),
            },
            tasks: BTreeMap::new(),
            threads: Vec::new(),
            tracks: Vec::new(),
        });
        super::campaign::append_ticket_to_plan(&mut plan, &campaign_ticket);
        broker.set_plan(&coordinator, plan)?;

        let updated_brief = store.mark_brief_launched(&brief.id, run_id)?;
        super::github_pr::attach_run_to_brief_issue_link(&store, &brief.id, run_id);

        let owner = MemberName::parse_any("owner")?;
        let notice = format_mid_run_ticket_notice(&campaign_ticket);
        let post = broker.post_message(&owner, Some("main"), &notice)?;

        self.emit(HubEvent::BriefUpdated {
            repo_id: repo_id.to_owned(),
            brief: updated_brief,
        });
        self.emit(HubEvent::ReposUpdated);

        super::campaign::spawn_linear_launch_sync(
            Arc::clone(self),
            repo_id.to_owned(),
            run_id.to_owned(),
            active.title,
            vec![campaign_ticket.brief_id.clone()],
            "Ticket added to running Batch.",
        );

        Ok(AddedBatchTicket {
            run_id: run_id.to_owned(),
            ticket_id: campaign_ticket.ticket_id,
            brief_id: campaign_ticket.brief_id,
            title: campaign_ticket.title,
            channel: campaign_ticket.channel,
            spec_id: campaign_ticket.spec_id,
            depends_on: campaign_ticket.depends_on,
            notice_seq: post.seq,
            ticket_count: updated_tickets.len(),
        })
    }

    fn resolve_live_batch_for_append(
        &self,
        repo_id: &str,
        run_id: &str,
        store: &AdvisorStore,
    ) -> Result<ActiveSwarm, HubError> {
        match self.active_swarm(repo_id) {
            Some(active) if active.run_id == run_id => Ok(active),
            _ => {
                let known_run = store.list_run_records()?.iter().any(|r| r.run_id == run_id)
                    || self.resolve_run_broker(repo_id, run_id).is_ok();
                if !known_run {
                    return Err(HubError::RunNotFound(run_id.to_owned()));
                }
                let refusal = AddTicketRefusal::RunInFinalReviewOrLater {
                    phase: BatchRunPhase::ClosingOrEnded,
                };
                Err(HubError::BatchAddConflict(refusal.plain_words_message()))
            }
        }
    }
}

fn load_existing_plan(run_dir: &Path) -> Option<SwarmPlan> {
    let raw = fs::read(run_dir.join("plan.json")).ok()?;
    serde_json::from_slice(&raw).ok()
}

fn detect_live_batch_phase(
    active: &ActiveSwarm,
    broker: &SwarmBroker,
    tickets: &[Ticket],
    members: &[MemberRecord],
) -> Result<BatchRunPhase, HubError> {
    if *active.shutdown_tx.borrow() {
        return Ok(BatchRunPhase::ClosingOrEnded);
    }
    let main_posts = broker.read_board(&MemberName::coordinator(), Seq::ZERO, Some("main"), 500)?;
    if main_posts
        .iter()
        .any(|p| p.sender.is_coordinator() && p.signals.is_done())
    {
        return Ok(BatchRunPhase::ClosingOrEnded);
    }
    let has_whole_run_reviewer = members.iter().any(|m| {
        if m.state == MemberState::Killed {
            return false;
        }
        if m.role == RoleId::SeamReviewer {
            return true;
        }
        tickets.len() >= 2
            && is_independent_qa_role(m.role)
            && ticket_of(tickets, &m.name).is_none()
    });
    if has_whole_run_reviewer {
        return Ok(BatchRunPhase::FinalReview);
    }
    let ledger = broker.get_verification_ledger()?;
    if ledger
        .qa_sign_offs
        .iter()
        .any(|s| s.approved && s.builder.is_none())
    {
        return Ok(BatchRunPhase::FinalReview);
    }
    Ok(BatchRunPhase::Active)
}

fn build_existing_ticket_contexts(
    store: &AdvisorStore,
    tickets: &[Ticket],
    members: &[MemberRecord],
    plan: Option<&SwarmPlan>,
) -> Vec<ExistingTicketContext> {
    tickets
        .iter()
        .map(|tk| {
            let track = plan.and_then(|p| p.tracks.iter().find(|tr| tr.ticket_id == tk.id));
            let brief_id = track.map(|tr| tr.brief_id.clone());
            let channel = track.map(|tr| tr.channel.clone());
            let mut owned_paths = Vec::new();
            for member in members {
                if member.state != MemberState::Killed && tk.builders.contains(&member.name) {
                    for path in &member.owned_paths {
                        if !owned_paths.contains(path) {
                            owned_paths.push(path.clone());
                        }
                    }
                }
            }
            if owned_paths.is_empty()
                && tk.merged_sha.is_none()
                && let Some(ref bid) = brief_id
                && let Ok(existing_brief) = store.get_brief_proposal(bid)
            {
                owned_paths = extract_brief_owned_paths(&existing_brief);
            }
            ExistingTicketContext {
                ticket_id: tk.id.clone(),
                brief_id,
                title: tk.title.clone(),
                channel,
                merged: tk.merged_sha.is_some(),
                owned_paths,
            }
        })
        .collect()
}
