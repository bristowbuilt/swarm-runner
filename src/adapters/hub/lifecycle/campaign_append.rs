use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::sync::{Arc, MutexGuard};

use crate::adapters::broker::SwarmBroker;
use crate::adapters::drivers::TurnExecutor;
use crate::adapters::hub::SwarmHub;
use crate::adapters::hub::store::AdvisorStore;
use crate::adapters::hub::types::{ActiveSwarm, AddedBatchTicket, HubError, HubEvent};
use crate::core::advisor::BriefProposal;
use crate::core::board::MemberRecord;
use crate::core::campaign::{
    AddTicketRefusal, BatchRunPhase, CampaignTicket, ExistingTicketContext, RunningBatchContext,
    extract_brief_owned_paths, format_mid_run_ticket_notice, validate_add_ticket_to_batch,
};
use crate::core::completion::is_independent_qa_role;
use crate::core::ticket::{Ticket, ticket_of};
use crate::core::types::{MemberName, MemberState, PlanGoal, RoleId, Seq, SwarmPlan, WorkflowMode};

impl<E: TurnExecutor + 'static> SwarmHub<E> {
    /// Appends a pending brief proposal as a new ticket (`t<N+1>`) to an already-running Batch,
    /// serialized per repo from phase check through plan/broker persistence so concurrent adds
    /// cannot interleave, drop `plan.json` tracks, or leave orphan tickets.
    pub fn add_ticket_to_running_batch(
        self: &Arc<Self>,
        repo_id: &str,
        run_id: &str,
        brief_id: &str,
        depends_on: Option<Vec<String>>,
    ) -> Result<AddedBatchTicket, HubError> {
        let (_repo, store) = self.open_store(repo_id)?;
        let active = self.resolve_live_batch_for_append(repo_id, run_id, &store)?;
        let broker = Arc::clone(&active.broker);
        let lifecycle_guard = broker.lock_batch_lifecycle()?;
        let brief = store.get_brief_proposal(brief_id)?;

        let live_tickets = broker.stored_tickets()?;
        if live_tickets.is_empty() {
            return Err(HubError::BatchAddConflict(
                "This run predates Batches; launch it after this run finishes.".to_owned(),
            ));
        }

        let proof_tier = broker.get_proof_tier()?;
        let workflow_mode = broker.get_workflow_mode()?;
        let members = broker.list_members()?;
        let existing_plan = load_existing_plan(broker.run_dir())?;
        let phase =
            detect_live_batch_phase(&active, &broker, workflow_mode, &live_tickets, &members)?;

        let existing_tickets =
            build_existing_ticket_contexts(&store, &live_tickets, &members, existing_plan.as_ref());

        let ctx = RunningBatchContext {
            run_id: run_id.to_owned(),
            proof_tier,
            workflow_mode,
            phase,
            existing_tickets,
        };
        let raw_deps = depends_on.unwrap_or_default();
        let campaign_ticket =
            validate_add_ticket_to_batch(&ctx, &brief, &raw_deps).map_err(|refusal| {
                if refusal.is_conflict() {
                    HubError::BatchAddConflict(refusal.plain_words_message())
                } else {
                    HubError::BatchAddInvalid(refusal.plain_words_message())
                }
            })?;

        let overlap_notice = extract_brief_owned_paths(&brief)
            .is_empty()
            .then(|| "no files detected, overlap not checked".to_owned());

        let (updated_tickets, updated_brief, post_seq) = persist_added_ticket(
            &active,
            &store,
            &live_tickets,
            existing_plan.as_ref(),
            &campaign_ticket,
            brief.benchmark_required,
            &lifecycle_guard,
        )?;
        drop(lifecycle_guard);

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
            notice_seq: post_seq,
            ticket_count: updated_tickets.len(),
            overlap_notice,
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

fn persist_added_ticket(
    active: &ActiveSwarm,
    store: &AdvisorStore,
    live_tickets: &[Ticket],
    existing_plan: Option<&SwarmPlan>,
    campaign_ticket: &CampaignTicket,
    benchmark_required: bool,
    lifecycle_guard: &MutexGuard<'_, ()>,
) -> Result<(Vec<Ticket>, BriefProposal, Seq), HubError> {
    let broker = &active.broker;
    let coordinator = MemberName::coordinator();
    broker.create_channel(
        &coordinator,
        &campaign_ticket.channel,
        &campaign_ticket.title,
    )?;

    let mut plan = existing_plan.cloned().unwrap_or_else(|| SwarmPlan {
        goal: PlanGoal {
            title: active.title.clone(),
            line: String::new(),
        },
        tasks: BTreeMap::new(),
        threads: Vec::new(),
        tracks: Vec::new(),
    });
    super::campaign::append_ticket_to_plan(&mut plan, campaign_ticket);
    broker.set_plan_with_lock(&coordinator, plan, lifecycle_guard)?;

    let rollback_plan = || {
        if let Some(prev) = existing_plan {
            let _ = broker.set_plan_with_lock(&coordinator, prev.clone(), lifecycle_guard);
        } else {
            let _ = fs::remove_file(broker.run_dir().join("plan.json"));
        }
    };

    let prev_benchmark_required = broker.get_benchmark_required()?;
    if benchmark_required && !prev_benchmark_required {
        broker.set_benchmark_required(true)?;
    }
    let rollback_bench = || {
        if benchmark_required && !prev_benchmark_required {
            let _ = broker.set_benchmark_required(prev_benchmark_required);
        }
    };

    let updated_tickets = broker
        .append_ticket(campaign_ticket.to_run_ticket())
        .map_err(|err| {
            rollback_bench();
            rollback_plan();
            match err {
                crate::adapters::broker::BrokerError::Core(
                    crate::core::error::CoreError::InvalidConfig(_),
                ) => HubError::BatchAddConflict(
                    "Another ticket was just added to this running batch at the same time; retry adding this brief or launch it after this run finishes."
                        .to_owned(),
                ),
                other => HubError::Broker(other),
            }
        })?;

    let updated_brief = match store.mark_brief_launched(&campaign_ticket.brief_id, &active.run_id) {
        Ok(b) => b,
        Err(err) => {
            let _ = broker.set_tickets(live_tickets);
            rollback_bench();
            rollback_plan();
            return Err(err);
        }
    };
    super::github_pr::attach_run_to_brief_issue_link(
        store,
        &campaign_ticket.brief_id,
        &active.run_id,
    );

    let owner = MemberName::parse_any("owner")?;
    let notice = format_mid_run_ticket_notice(campaign_ticket);
    let post = broker.post_message(&owner, Some("main"), &notice)?;
    Ok((updated_tickets, updated_brief, post.seq))
}

fn load_existing_plan(run_dir: &Path) -> Result<Option<SwarmPlan>, HubError> {
    match fs::read(run_dir.join("plan.json")) {
        Ok(raw) => serde_json::from_slice(&raw).map(Some).map_err(|err| {
            HubError::BatchAddConflict(format!(
                "Cannot add a ticket because plan.json could not be parsed ({err}); fix plan.json or launch it after this run finishes."
            ))
        }),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(HubError::Io(err)),
    }
}

fn detect_live_batch_phase(
    active: &ActiveSwarm,
    broker: &SwarmBroker,
    workflow_mode: WorkflowMode,
    tickets: &[Ticket],
    members: &[MemberRecord],
) -> Result<BatchRunPhase, HubError> {
    if *active.shutdown_tx.borrow() || broker.has_coordinator_done()? {
        return Ok(BatchRunPhase::ClosingOrEnded);
    }
    let has_whole_run_reviewer = members.iter().any(|m| {
        if m.state == MemberState::Killed {
            return false;
        }
        if !is_independent_qa_role(m.role) {
            return false;
        }
        if ticket_of(tickets, &m.name).is_none() {
            return true;
        }
        tickets.len() == 1
            && matches!(
                workflow_mode,
                WorkflowMode::QuickFix | WorkflowMode::DesignIteration
            )
            && matches!(m.role, RoleId::Reviewer | RoleId::Qa)
    });
    if has_whole_run_reviewer {
        return Ok(BatchRunPhase::FinalReview);
    }
    let ledger = broker.get_verification_ledger()?;
    if ledger
        .sign_offs()
        .any(|s| s.passed && s.signoff_builder().is_none())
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
