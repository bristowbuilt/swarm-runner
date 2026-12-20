//! Idempotent mirroring of a run's snapshot into `HubStore`, plus the domain events each
//! snapshot change implies.

use swarm_core::gates::DecisionStatus;
use swarm_core::ports::{DECISION_EXCERPT_BYTES, DomainEvent, tail};
use swarm_core::scheduler::RunSnapshot;
use swarm_store::{HubStore, StoreError};

use crate::context::RunCtx;
use crate::error::EngineError;
use crate::time::now_utc;

/// Mirrors the `prev -> next` change into `hub.db`; returns the domain events it implies.
pub(crate) async fn mirror(
    ctx: &RunCtx,
    prev: &RunSnapshot,
    next: &RunSnapshot,
) -> Result<Vec<DomainEvent>, EngineError> {
    let (hub, run_id, now) = (&ctx.shared.hub, &ctx.run_id, now_utc());
    let mut events = Vec::new();
    if prev.state != next.state {
        hub.update_run_state(run_id, next.state, &now).await?;
        events.push(DomainEvent::RunStateChanged {
            run_id: run_id.clone(),
            state: next.state,
        });
    }
    for ticket in &next.tickets {
        let before = prev.tickets.iter().find(|t| t.id == ticket.id);
        if before.is_none_or(|t| t.state != ticket.state) {
            events.push(DomainEvent::TicketStateChanged {
                run_id: run_id.clone(),
                ticket_id: ticket.id.clone(),
                state: ticket.state,
            });
        }
    }
    for card in &next.decisions {
        match prev.decisions.iter().find(|c| c.id == card.id) {
            None => {
                hub.upsert_decision_card(card, &now).await?;
                events.push(DomainEvent::DecisionOpened {
                    run_id: run_id.clone(),
                    card_id: card.id.clone(),
                    kind: card.kind,
                    title: card.title.clone(),
                    excerpt: tail(card.body.trim(), DECISION_EXCERPT_BYTES).to_owned(),
                });
                if card.status != DecisionStatus::Pending {
                    resolve_card(hub, card, &now).await?;
                }
            }
            Some(old) if old.status != card.status => {
                resolve_card(hub, card, &now).await?;
                events.push(DomainEvent::DecisionResolved {
                    run_id: run_id.clone(),
                    card_id: card.id.clone(),
                    status: card.status,
                });
            }
            // A pending card that changed (another faulted step joined it).
            Some(old) if old != card => hub.upsert_decision_card(card, &now).await?,
            Some(_) => {}
        }
    }
    if prev.usage != next.usage {
        hub.update_run_usage(run_id, &next.usage, &now).await?;
    }
    if prev.unreported_cost_turns != next.unreported_cost_turns {
        hub.update_run_unreported_cost_turns(run_id, next.unreported_cost_turns, &now)
            .await?;
    }
    if prev.budget != next.budget {
        let b = &next.budget;
        hub.update_run_budget(run_id, b.max_cost_usd, b.max_turns_per_worker, &now)
            .await?;
    }
    for reassignment in next
        .model_reassignments
        .iter()
        .skip(prev.model_reassignments.len())
    {
        events.push(DomainEvent::ModelReassigned {
            run_id: run_id.clone(),
            reassignment: reassignment.clone(),
        });
    }
    for record in &next.reduced_councils {
        let unchanged = prev.reduced_councils.iter().any(|r| r == record);
        if !unchanged {
            events.push(DomainEvent::CouncilReduced {
                run_id: run_id.clone(),
                record: record.clone(),
            });
        }
    }
    Ok(events)
}

async fn resolve_card(
    hub: &HubStore,
    card: &swarm_core::gates::DecisionCard,
    now: &str,
) -> Result<(), EngineError> {
    let resolved = hub
        .resolve_decision_card(
            &card.run_id,
            &card.id,
            card.status,
            card.resolution_choice.as_deref(),
            card.resolution_note.as_deref(),
            now,
        )
        .await;
    match resolved {
        // Already resolved (a replay after restart): the upsert below keeps it in step.
        Ok(()) | Err(StoreError::ConstraintViolation(_)) => {
            hub.upsert_decision_card(card, now).await?;
            Ok(())
        }
        Err(err) => Err(err.into()),
    }
}

/// Startup reconciliation: forces `hub.db` to match the authoritative `run.db` snapshot.
pub(crate) async fn reconcile(hub: &HubStore, snapshot: &RunSnapshot) -> Result<(), EngineError> {
    let (run_id, now) = (&snapshot.run_id, now_utc());
    hub.update_run_state(run_id, snapshot.state, &now).await?;
    hub.update_run_usage(run_id, &snapshot.usage, &now).await?;
    hub.update_run_unreported_cost_turns(run_id, snapshot.unreported_cost_turns, &now)
        .await?;
    let b = &snapshot.budget;
    hub.update_run_budget(run_id, b.max_cost_usd, b.max_turns_per_worker, &now)
        .await?;
    for card in &snapshot.decisions {
        let known = hub.get_decision(run_id, &card.id).await?;
        match known {
            Some(entry) if entry.card == *card => {}
            Some(_) if card.status != DecisionStatus::Pending => {
                resolve_card(hub, card, &now).await?;
            }
            _ => hub.upsert_decision_card(card, &now).await?,
        }
    }
    Ok(())
}
