use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::broadcast::error::RecvError;
use tokio::time::Instant;

use crate::adapters::broker::{BrokerEvent, EscalationRequest, SwarmBroker};
use crate::adapters::drivers::TurnExecutor;
use crate::adapters::hub::SwarmHub;
use crate::adapters::hub::types::HubEvent;
use crate::core::escalation::{EscalationStatus, WORKTREE_FALLBACK_MARKER};

/// Pause before retrying a design-check sync that failed; doubles after each failure, up to the cap.
const SYNC_RETRY_FIRST: Duration = Duration::from_millis(100);
const SYNC_RETRY_CAP: Duration = Duration::from_secs(5);

/// Subscribes synchronously to `broker.subscribe_events()` and spawns a background listener that
/// persists every `BrokerEvent::EscalationRequested` as `PendingAdvisor` and triggers Advisor-first
/// triage. Design-check cards are synced from the board when the listener starts and on a
/// design-check request, a killed worker or a lag. A sync that fails is retried on a timer until
/// it succeeds; the listener keeps taking events meanwhile, so none queue up behind a retry.
pub(super) fn spawn_escalation_listener<E: TurnExecutor + 'static>(
    hub: Arc<SwarmHub<E>>,
    repo_id: String,
    run_id: String,
    run_title: String,
    broker: Arc<SwarmBroker>,
) -> tokio::task::JoinHandle<()> {
    // Reconcile persisted broker holds against authoritative Hub escalation state on every
    // launch and cold resume so any escalation resolved while inactive cannot strand a channel.
    hub.sync_escalation_channel_holds(&repo_id, &run_id, &broker);
    let mut rx = broker.subscribe_events();
    tokio::spawn(async move {
        // When to sync without waiting for an event, and the pause to use if that try fails too.
        // Due at once, so a start or resume builds its cards here.
        let mut retry = Some((Instant::now(), SYNC_RETRY_FIRST));
        loop {
            let sync_now = tokio::select! {
                event = rx.recv() => match event {
                    // A design check's card comes from the board, not from the event.
                    Ok(BrokerEvent::EscalationRequested(req)) if req.design_check.is_some() => true,
                    // Worktree-fallback consent cards go straight to the owner (never Advisor triage).
                    Ok(BrokerEvent::EscalationRequested(req))
                        if req.summary.contains(WORKTREE_FALLBACK_MARKER) =>
                    {
                        let detail = req.details.as_deref().unwrap_or(&req.summary);
                        if let Err(err) =
                            hub.ensure_worktree_fallback_escalation(&repo_id, &run_id, detail)
                        {
                            tracing::error!(
                                repo_id = %repo_id,
                                run_id = %run_id,
                                %err,
                                "failed to raise worktree-fallback Decision Card"
                            );
                        }
                        false
                    }
                    Ok(BrokerEvent::EscalationRequested(req)) => {
                        hub.handle_broker_escalation_request(
                            &repo_id,
                            &run_id,
                            &run_title,
                            &broker,
                            &req,
                        );
                        false
                    }
                    Ok(BrokerEvent::WorkerKilled { .. }) => true,
                    Ok(_) => false,
                    Err(RecvError::Lagged(skipped)) => {
                        tracing::warn!(
                            repo_id = %repo_id,
                            run_id = %run_id,
                            skipped,
                            "escalation listener lagged on broker events"
                        );
                        true
                    }
                    Err(RecvError::Closed) => break,
                },
                () = sleep_until_due(retry.map(|(at, _)| at)) => true,
            };
            if sync_now {
                retry = if sync_design_checks_logged(&hub, &repo_id, &run_id, &broker) {
                    None
                } else {
                    let pause = retry.map_or(SYNC_RETRY_FIRST, |(_, pause)| pause);
                    Some((Instant::now() + pause, (pause * 2).min(SYNC_RETRY_CAP)))
                };
            }
        }
    })
}

/// Sleeps until `due`; with nothing due it never returns.
async fn sleep_until_due(due: Option<Instant>) {
    match due {
        Some(at) => tokio::time::sleep_until(at).await,
        None => std::future::pending().await,
    }
}

/// [`SwarmHub::sync_design_checks`], logging a failure; true when it succeeded.
fn sync_design_checks_logged<E: TurnExecutor + 'static>(
    hub: &SwarmHub<E>,
    repo_id: &str,
    run_id: &str,
    broker: &SwarmBroker,
) -> bool {
    match hub.sync_design_checks(repo_id, run_id, broker) {
        Ok(()) => true,
        Err(err) => {
            tracing::error!(repo_id, run_id, %err, "failed to sync design-check cards from the board");
            false
        }
    }
}

/// Re-queues any `PendingAdvisor` escalations persisted for `run_id` prior to a Hub restart or
/// resume so Advisor triage and its `AwaitingUser` fail-safe always run to completion.
pub(super) fn recover_pending_advisor_escalations<E: TurnExecutor + 'static>(
    hub: &Arc<SwarmHub<E>>,
    repo_id: &str,
    run_id: &str,
    run_title: &str,
) {
    let Ok((_, store)) = hub.open_store(repo_id) else {
        return;
    };
    let Ok(escalations) = store.list_escalations() else {
        return;
    };
    for esc in escalations {
        if esc.run_id != run_id || esc.status != EscalationStatus::PendingAdvisor {
            continue;
        }
        let triage_hub = Arc::clone(hub);
        let triage_repo = repo_id.to_owned();
        let triage_esc_id = esc.id;
        let triage_title = run_title.to_owned();
        tokio::spawn(async move {
            triage_hub
                .run_advisor_triage_turn(&triage_repo, &triage_esc_id, &triage_title)
                .await;
        });
    }
}

impl<E: TurnExecutor + 'static> SwarmHub<E> {
    /// Syncs the broker's escalation channel holds to match the Hub store's currently open
    /// (`PendingAdvisor` / `AwaitingUser`) non-design-check escalations on non-`main` ticket
    /// channels for `run_id`.
    pub(in crate::adapters::hub) fn sync_escalation_channel_holds(
        &self,
        repo_id: &str,
        run_id: &str,
        broker: &SwarmBroker,
    ) {
        let Ok((_, store)) = self.open_store(repo_id) else {
            return;
        };
        let Ok(escalations) = store.list_escalations() else {
            return;
        };
        let mut holds: BTreeMap<String, usize> = BTreeMap::new();
        for esc in escalations {
            if esc.run_id != run_id
                || esc.design_check.is_some()
                || !matches!(
                    esc.status,
                    EscalationStatus::PendingAdvisor | EscalationStatus::AwaitingUser
                )
            {
                continue;
            }
            let ch = esc.channel.trim();
            if !ch.is_empty() && ch != "main" {
                *holds.entry(ch.to_owned()).or_insert(0) += 1;
            }
        }
        let _ = broker.replace_escalation_channel_holds(holds);
    }

    fn handle_broker_escalation_request(
        self: &Arc<Self>,
        repo_id: &str,
        run_id: &str,
        run_title: &str,
        broker: &SwarmBroker,
        req: &EscalationRequest,
    ) {
        let esc = match self.open_store(repo_id).and_then(|(_, store)| {
            store.create_escalation(
                run_id,
                req.channel.as_str(),
                req.category,
                &req.summary,
                req.details.as_deref(),
            )
        }) {
            Ok(esc) => esc,
            Err(err) => {
                tracing::error!(
                    repo_id,
                    run_id,
                    %err,
                    "failed to persist coordinator escalation request"
                );
                return;
            }
        };

        self.sync_escalation_channel_holds(repo_id, run_id, broker);
        self.emit(HubEvent::EscalationCreated {
            repo_id: repo_id.to_owned(),
            escalation: esc.clone(),
        });
        self.emit(HubEvent::ReposUpdated);

        let triage_hub = Arc::clone(self);
        let triage_repo = repo_id.to_owned();
        let triage_esc_id = esc.id;
        let triage_title = run_title.to_owned();
        tokio::spawn(async move {
            triage_hub
                .run_advisor_triage_turn(&triage_repo, &triage_esc_id, &triage_title)
                .await;
        });
    }
}
