use std::sync::Arc;
use std::time::Duration;

use crate::adapters::drivers::{ActivityEvent, TurnExecutor};
use crate::adapters::hub::SwarmHub;
use crate::adapters::hub::types::{HubError, HubEvent, truncate_chars};
use crate::adapters::secrets::redact_with_vault_secrets;
use crate::core::error::CoreError;
use crate::core::escalation::{
    ADVISOR_DECISION_RUN_ID, EscalationCategory, EscalationOption, EscalationStatus,
    SwarmEscalation, can_transition_escalation, format_advisor_triage_prompt,
    format_coordinator_resolution_post, is_pr_fallback_blocked_escalation,
    is_worktree_fallback_escalation, pr_fallback_resolution_requests_push,
    validate_user_escalation_presentation, worktree_fallback_resolution_grants_consent,
};
use crate::core::types::MemberName;

impl<E: TurnExecutor + 'static> SwarmHub<E> {
    /// Advisor silently resolves a `PendingAdvisor` escalation without interrupting the user.
    pub fn resolve_escalation_by_advisor(
        &self,
        repo_id: &str,
        escalation_id: &str,
        resolution: &str,
        note_for_user: Option<&str>,
    ) -> Result<SwarmEscalation, HubError> {
        let clean_res = resolution.trim();
        if clean_res.is_empty() {
            return Err(HubError::Core(CoreError::InvalidConfig(
                "escalation resolution must not be empty".to_owned(),
            )));
        }
        let (_repo, store) = self.open_store(repo_id)?;
        let existing = store.get_escalation(escalation_id)?;
        if existing.design_check.is_some() {
            return Err(HubError::Core(CoreError::InvalidConfig(
                "a design check is the owner's to answer, not the Advisor's".to_owned(),
            )));
        }
        if is_worktree_fallback_escalation(&existing) {
            return Err(HubError::Core(CoreError::InvalidConfig(
                "a worktree-fallback consent card requires explicit owner approval and cannot be resolved by the Advisor".to_owned(),
            )));
        }
        let updated = store.resolve_escalation_by_advisor(escalation_id, clean_res)?;
        self.post_escalation_resolution_to_swarm(repo_id, &updated, clean_res, "advisor");

        let chat_note = note_for_user
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map_or_else(
                || {
                    format!(
                        "Resolved swarm escalation ({}): {}",
                        updated.id,
                        truncate_chars(clean_res, 180)
                    )
                },
                |n| format!("Resolved swarm escalation ({}): {n}", updated.id),
            );
        if let Ok(msg) = store.append_message(
            "system",
            &chat_note,
            Some("escalation_resolved"),
            Some(&updated.id),
        ) {
            self.emit(HubEvent::AdvisorMessage {
                repo_id: repo_id.to_owned(),
                message: msg,
            });
        }
        self.emit(HubEvent::EscalationUpdated {
            repo_id: repo_id.to_owned(),
            escalation: updated.clone(),
        });
        self.emit(HubEvent::ReposUpdated);
        Ok(updated)
    }

    /// Advisor promotes a `PendingAdvisor` escalation into a curated `AwaitingUser` Decision Card.
    pub fn escalate_to_user(
        &self,
        repo_id: &str,
        escalation_id: &str,
        title: &str,
        summary: &str,
        options: &[EscalationOption],
    ) -> Result<SwarmEscalation, HubError> {
        validate_user_escalation_presentation(title, summary, options)?;
        let (_repo, store) = self.open_store(repo_id)?;
        let updated = store.escalate_to_user(escalation_id, title, summary, options)?;
        let display_title = updated.user_title.as_deref().unwrap_or(title.trim());
        if let Ok(msg) = store.append_message(
            "advisor",
            &format!("Decision needed: {display_title}"),
            Some("escalation"),
            Some(&updated.id),
        ) {
            self.emit(HubEvent::AdvisorMessage {
                repo_id: repo_id.to_owned(),
                message: msg,
            });
        }
        self.emit(HubEvent::EscalationUpdated {
            repo_id: repo_id.to_owned(),
            escalation: updated.clone(),
        });
        self.emit(HubEvent::ReposUpdated);
        Ok(updated)
    }

    /// Advisor raises its own Decision Card (no swarm, no triage turn). The user's answer
    /// comes back to the Advisor as a new turn (see `resolve_escalation_by_user`).
    pub fn raise_advisor_decision(
        &self,
        repo_id: &str,
        title: &str,
        summary: &str,
        options: &[EscalationOption],
    ) -> Result<SwarmEscalation, HubError> {
        if !(2..=4).contains(&options.len()) {
            return Err(HubError::Core(CoreError::InvalidConfig(format!(
                "raise_decision needs 2-4 options (got {})",
                options.len()
            ))));
        }
        validate_user_escalation_presentation(title, summary, options)?;
        let (_repo, store) = self.open_store(repo_id)?;
        let esc = store.create_escalation(
            ADVISOR_DECISION_RUN_ID,
            "main",
            EscalationCategory::ProductAmbiguity,
            summary,
            None,
        )?;
        self.escalate_to_user(repo_id, &esc.id, title, summary, options)
    }

    /// User resolves an `AwaitingUser` Decision Card via Hub HTTP endpoint. An answer to a card
    /// the Advisor raised starts a new Advisor turn carrying the answer.
    pub fn resolve_escalation_by_user(
        self: &Arc<Self>,
        repo_id: &str,
        escalation_id: &str,
        resolution: Option<&str>,
        selected_option: Option<&str>,
        reply: Option<&str>,
        use_recommended: bool,
    ) -> Result<SwarmEscalation, HubError> {
        let (_repo, store) = self.open_store(repo_id)?;
        let existing = store.get_escalation(escalation_id)?;
        // A design check checks the card's status itself, under its lock.
        if let Some(design_check) = &existing.design_check {
            return self.resolve_design_check(
                repo_id,
                &existing,
                design_check,
                selected_option,
                resolution.or(reply),
            );
        }
        if !can_transition_escalation(existing.status, EscalationStatus::ResolvedByUser) {
            return Err(HubError::Core(CoreError::InvalidConfig(format!(
                "escalation '{escalation_id}' cannot be resolved by user in status {:?}",
                existing.status
            ))));
        }
        let resolved_text = compute_user_resolution_text(
            &existing,
            resolution,
            selected_option,
            reply,
            use_recommended,
        )?;
        let advisor_raised = existing.run_id == ADVISOR_DECISION_RUN_ID;
        if advisor_raised {
            // Start the Advisor's turn first. If it cannot start (busy, bad config) the error
            // goes back to the user and the card stays open, so the answer is not lost.
            let title = existing
                .user_title
                .as_deref()
                .unwrap_or(&existing.coordinator_summary);
            self.send_advisor_message(
                repo_id,
                &format!("Decision on \"{title}\": {resolved_text}"),
            )?;
        }
        if is_worktree_fallback_escalation(&existing) {
            let granted = worktree_fallback_resolution_grants_consent(&resolved_text);
            if let Ok(broker) = self.resolve_run_broker(repo_id, &existing.run_id) {
                broker.set_inherit_workspace_consent(granted)?;
            }
        }
        let updated = store.resolve_escalation_by_user(escalation_id, &resolved_text)?;
        if is_pr_fallback_blocked_escalation(&existing)
            && pr_fallback_resolution_requests_push(&resolved_text)
        {
            let hub_clone = Arc::clone(self);
            let repo_id_owned = repo_id.to_owned();
            let run_id_owned = existing.run_id.clone();
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn(async move {
                    let _ = crate::adapters::hub::lifecycle::github_pr::push_and_open_pr_for_run(
                        &hub_clone,
                        &repo_id_owned,
                        &run_id_owned,
                    )
                    .await;
                });
            } else {
                tracing::warn!(
                    repo_id,
                    run_id = %existing.run_id,
                    "no Tokio runtime active while resolving blocked-PR card; skipping background push-and-open PR"
                );
            }
        }
        // The Advisor's turn already put the answer in the chat; a swarm's card still needs both.
        if !advisor_raised {
            self.post_escalation_resolution_to_swarm(repo_id, &updated, &resolved_text, "owner");
            if let Ok(msg) = store.append_message(
                "user",
                &format!("Decision ({}): {resolved_text}", updated.id),
                Some("escalation_resolved"),
                Some(&updated.id),
            ) {
                self.emit(HubEvent::AdvisorMessage {
                    repo_id: repo_id.to_owned(),
                    message: msg,
                });
            }
        }
        self.emit(HubEvent::EscalationUpdated {
            repo_id: repo_id.to_owned(),
            escalation: updated.clone(),
        });
        self.emit(HubEvent::ReposUpdated);
        Ok(updated)
    }

    /// User dismisses a `PendingAdvisor` or `AwaitingUser` escalation ("Let Swarm Decide").
    pub fn dismiss_escalation(
        &self,
        repo_id: &str,
        escalation_id: &str,
        note: Option<&str>,
    ) -> Result<SwarmEscalation, HubError> {
        let (_repo, store) = self.open_store(repo_id)?;
        let existing = store.get_escalation(escalation_id)?;
        if existing.run_id == ADVISOR_DECISION_RUN_ID {
            return Err(HubError::Core(CoreError::InvalidConfig(
                "this decision was raised by the Advisor, so there is no swarm to hand it to; answer it instead"
                    .to_owned(),
            )));
        }
        if let Some(design_check) = &existing.design_check {
            return self.dismiss_design_check(repo_id, &existing, design_check, note);
        }
        let updated = store.dismiss_escalation(escalation_id, note)?;
        let guidance = if is_worktree_fallback_escalation(&existing) {
            note.map(str::trim).filter(|s| !s.is_empty()).map_or_else(
                || "User dismissed worktree-fallback consent — worktree isolation remains required; do not fall back to workspace 'inherit'.".to_owned(),
                |n| format!("User dismissed worktree-fallback consent ({n}) — worktree isolation remains required; do not fall back to workspace 'inherit'."),
            )
        } else {
            note.map(str::trim).filter(|s| !s.is_empty()).map_or_else(
                || "User dismissed this escalation — proceed with your best judgment.".to_owned(),
                |n| format!("User dismissed this escalation ({n}) — proceed with best judgment."),
            )
        };
        self.post_escalation_resolution_to_swarm(repo_id, &updated, &guidance, "owner");

        if let Ok(msg) = store.append_message(
            "system",
            &format!(
                "Dismissed escalation ({}) — Coordinator instructed to proceed with best judgment.",
                updated.id
            ),
            Some("escalation_dismissed"),
            Some(&updated.id),
        ) {
            self.emit(HubEvent::AdvisorMessage {
                repo_id: repo_id.to_owned(),
                message: msg,
            });
        }
        self.emit(HubEvent::EscalationUpdated {
            repo_id: repo_id.to_owned(),
            escalation: updated.clone(),
        });
        self.emit(HubEvent::ReposUpdated);
        Ok(updated)
    }

    /// Queues behind `advisor_busy` (never drops), runs a strictly read-only Advisor triage turn,
    /// and fail-safe promotes `PendingAdvisor -> AwaitingUser` if the turn errors or exits without
    /// calling `resolve_escalation` or `escalate_to_user`.
    pub(in crate::adapters::hub) async fn run_advisor_triage_turn(
        self: &Arc<Self>,
        repo_id: &str,
        escalation_id: &str,
        run_title: &str,
    ) {
        let mut events_rx = self.subscribe_events();
        loop {
            let acquired = self
                .advisor_busy
                .lock()
                .is_ok_and(|mut busy| busy.insert(repo_id.to_owned()));
            if acquired {
                break;
            }
            let still_pending = self
                .open_store(repo_id)
                .ok()
                .and_then(|(_, store)| store.get_escalation(escalation_id).ok())
                .is_some_and(|e| e.status == EscalationStatus::PendingAdvisor);
            if !still_pending {
                return;
            }
            tokio::select! {
                _ = events_rx.recv() => {}
                () = tokio::time::sleep(Duration::from_millis(150)) => {}
            }
        }

        let (repo, esc) = match self
            .open_store(repo_id)
            .and_then(|(repo, store)| Ok((repo, store.get_escalation(escalation_id)?)))
        {
            Ok(pair) => pair,
            Err(err) => {
                self.release_advisor_turn(repo_id, Some(err.to_string()));
                return;
            }
        };
        if esc.status != EscalationStatus::PendingAdvisor {
            self.release_advisor_turn(repo_id, None);
            return;
        }

        self.emit(HubEvent::AdvisorTurnState {
            repo_id: repo_id.to_owned(),
            busy: true,
            error: None,
        });
        self.emit(HubEvent::ReposUpdated);

        let prompt = format_advisor_triage_prompt(&esc, run_title);
        let mut req = match self
            .build_advisor_turn_request(&repo, &prompt, Vec::new())
            .await
        {
            Ok(r) => r,
            Err(err) => {
                let safe_err = redact_with_vault_secrets(&self.hub_home, &err.to_string());
                self.release_advisor_turn(repo_id, Some(safe_err));
                self.failsafe_promote_escalation(repo_id, escalation_id);
                return;
            }
        };

        let (activity_tx, mut activity_rx) =
            tokio::sync::mpsc::unbounded_channel::<ActivityEvent>();
        req.activity_tx = Some(activity_tx);
        let act_hub = Arc::clone(self);
        let act_repo = repo_id.to_owned();
        let forwarder = tokio::spawn(async move {
            while let Some(ev) = activity_rx.recv().await {
                if ev.kind == "text_delta" {
                    act_hub.emit(HubEvent::AdvisorTextDelta {
                        repo_id: act_repo.clone(),
                        delta: ev.summary,
                    });
                } else {
                    act_hub.emit(HubEvent::AdvisorActivity {
                        repo_id: act_repo.clone(),
                        kind: ev.kind,
                        summary: ev.summary,
                    });
                }
            }
        });

        let result = self.executor.execute_turn(req).await;
        forwarder.abort();

        match result {
            Ok(outcome) => {
                if let Some(sid) = outcome.session_id.as_deref() {
                    if let Ok((_, store)) = self.open_store(repo_id) {
                        let _ = store.set_session_id(Some(sid));
                    }
                }
                self.release_advisor_turn(repo_id, None);
            }
            Err(err) => {
                let safe_err = redact_with_vault_secrets(&self.hub_home, &err.to_string());
                self.release_advisor_turn(repo_id, Some(safe_err));
            }
        }

        // Fail-safe: if Advisor exited without resolving or escalating, promote to AwaitingUser
        // so the swarm can never deadlock.
        self.failsafe_promote_escalation(repo_id, escalation_id);
    }

    fn failsafe_promote_escalation(&self, repo_id: &str, escalation_id: &str) {
        let Ok((_, store)) = self.open_store(repo_id) else {
            return;
        };
        let Ok(esc) = store.get_escalation(escalation_id) else {
            return;
        };
        if esc.status != EscalationStatus::PendingAdvisor {
            return;
        }
        let fallback_title = format!(
            "Decision needed: {}",
            truncate_chars(esc.coordinator_summary.trim(), 72)
        );
        let fallback_summary = match esc
            .coordinator_details
            .as_deref()
            .map(str::trim)
            .filter(|d| !d.is_empty())
        {
            Some(details) => format!("{}\n\n{details}", esc.coordinator_summary),
            None => esc.coordinator_summary.clone(),
        };
        let _ = self.escalate_to_user(
            repo_id,
            escalation_id,
            &fallback_title,
            &fallback_summary,
            &[],
        );
    }

    fn post_escalation_resolution_to_swarm(
        &self,
        repo_id: &str,
        esc: &SwarmEscalation,
        resolution: &str,
        actor: &str,
    ) {
        let Some(active) = self.active_swarm(repo_id) else {
            return;
        };
        if active.run_id != esc.run_id {
            return;
        }
        self.sync_escalation_channel_holds(repo_id, &esc.run_id, &active.broker);
        let sender = MemberName::parse_any(actor).unwrap_or_else(|_| MemberName::coordinator());
        let post_text = format_coordinator_resolution_post(esc, resolution, actor);
        let _ = active
            .broker
            .post_message(&sender, Some(esc.channel.as_str()), &post_text);
    }
}

fn compute_user_resolution_text(
    esc: &SwarmEscalation,
    resolution: Option<&str>,
    selected_option: Option<&str>,
    reply: Option<&str>,
    use_recommended: bool,
) -> Result<String, HubError> {
    let clean_res = resolution.map(str::trim).filter(|s| !s.is_empty());
    let clean_opt = selected_option.map(str::trim).filter(|s| !s.is_empty());
    let clean_reply = reply.map(str::trim).filter(|s| !s.is_empty());

    if use_recommended {
        let rec_label = esc
            .options
            .iter()
            .find(|o| o.recommended)
            .or_else(|| esc.options.first())
            .map(|o| o.label.trim())
            .filter(|s| !s.is_empty());
        if let Some(label) = rec_label {
            return Ok(match clean_reply {
                Some(r) => format!("{label} — {r}"),
                None => label.to_owned(),
            });
        }
    }

    if let Some(res) = clean_res {
        return Ok(res.to_owned());
    }
    match (clean_opt, clean_reply) {
        (Some(opt), Some(rep)) => Ok(format!("{opt} — {rep}")),
        (Some(opt), None) => Ok(opt.to_owned()),
        (None, Some(rep)) => Ok(rep.to_owned()),
        (None, None) => Err(HubError::Core(CoreError::InvalidConfig(
            "escalation resolution must not be empty".to_owned(),
        ))),
    }
}
