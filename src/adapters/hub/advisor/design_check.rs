//! A worker's design check: straight to the owner (no Advisor triage), and the owner's answer
//! straight back to that worker. The run's board holds the open check; the card is a view of it.

use crate::adapters::broker::{DesignCheckAnswer, SwarmBroker};
use crate::adapters::drivers::TurnExecutor;
use crate::adapters::hub::SwarmHub;
use crate::adapters::hub::types::{HubError, HubEvent};
use crate::core::error::CoreError;
use crate::core::escalation::{DesignCheck, EscalationStatus, SwarmEscalation};
use crate::core::types::MemberName;

fn invalid(msg: &str) -> HubError {
    HubError::Core(CoreError::InvalidConfig(msg.to_owned()))
}

fn already_closed() -> HubError {
    invalid(
        "This design check was already closed, so your answer was not sent. The card is now closed.",
    )
}

impl<E: TurnExecutor + 'static> SwarmHub<E> {
    /// Makes `run_id`'s design-check cards match its board: every open check has exactly one
    /// card waiting on the owner, and every waiting card's check is open. A check whose card is
    /// already closed (dismissed while the run was not active) is closed on the board too, so
    /// its member stops waiting; a waiting card whose check is gone (answered before a Hub
    /// crash, or its member killed) is dismissed. Idempotent. Runs under the same lock as the
    /// owner's answers, so it never sees one half-done (board closed, card not yet).
    pub fn sync_design_checks(
        &self,
        repo_id: &str,
        run_id: &str,
        broker: &SwarmBroker,
    ) -> Result<(), HubError> {
        let _serial = self.design_checks_guard();
        let (_repo, store) = self.open_store(repo_id)?;
        let cards = store.list_escalations()?;
        let open = broker.open_design_checks()?;
        for check in &open {
            let card = cards.iter().find(|c| {
                c.run_id == run_id
                    && c.design_check
                        .as_ref()
                        .is_some_and(|d| d.post_seq == check.post_seq)
            });
            match card {
                Some(c) if c.status == EscalationStatus::AwaitingUser => {}
                Some(_) => {
                    let member = MemberName::parse_any(&check.target_member)?;
                    broker.answer_design_check(
                        &member,
                        check.post_seq,
                        &DesignCheckAnswer::Close,
                    )?;
                }
                None => {
                    if let Some(esc) = store.create_design_check_escalation(run_id, check)? {
                        self.tell_owner_about_design_check(repo_id, &esc);
                    }
                }
            }
        }
        for card in cards
            .iter()
            .filter(|c| c.run_id == run_id && c.status == EscalationStatus::AwaitingUser)
        {
            let Some(dc) = &card.design_check else {
                continue;
            };
            if !open.iter().any(|o| o.post_seq == dc.post_seq) {
                let closed = store.dismiss_escalation(
                    &card.id,
                    Some("This design check is no longer open on the board."),
                )?;
                self.emit_escalation_updated(repo_id, &closed);
            }
        }
        Ok(())
    }

    fn design_checks_guard(&self) -> std::sync::MutexGuard<'_, ()> {
        self.design_checks_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Best effort: a chat line and a live update. The card is already stored.
    fn tell_owner_about_design_check(&self, repo_id: &str, esc: &SwarmEscalation) {
        if let Ok((_, store)) = self.open_store(repo_id) {
            let title = esc
                .user_title
                .as_deref()
                .unwrap_or(&esc.coordinator_summary);
            if let Ok(msg) = store.append_message(
                "advisor",
                &format!("Decision needed: {title}"),
                Some("escalation"),
                Some(&esc.id),
            ) {
                self.emit(HubEvent::AdvisorMessage {
                    repo_id: repo_id.to_owned(),
                    message: msg,
                });
            }
        }
        self.emit(HubEvent::EscalationCreated {
            repo_id: repo_id.to_owned(),
            escalation: esc.clone(),
        });
        self.emit(HubEvent::ReposUpdated);
    }

    /// The broker of `esc`'s run if that run is the repo's active one.
    fn design_check_broker(
        &self,
        repo_id: &str,
        esc: &SwarmEscalation,
    ) -> Option<std::sync::Arc<SwarmBroker>> {
        self.active_swarm(repo_id)
            .filter(|a| a.run_id == esc.run_id)
            .map(|a| a.broker)
    }

    /// The owner approves the look (`selected_option` "approve") or sends notes. The answer goes
    /// to the board first; the card is closed only once the board has it. Two answers at once:
    /// the second waits for the first, then finds the card closed and sends nothing.
    pub(super) fn resolve_design_check(
        &self,
        repo_id: &str,
        esc: &SwarmEscalation,
        design_check: &DesignCheck,
        selected_option: Option<&str>,
        notes: Option<&str>,
    ) -> Result<SwarmEscalation, HubError> {
        let approved = selected_option
            .map(str::trim)
            .is_some_and(|o| o.eq_ignore_ascii_case("approve"));
        let notes = notes.map(str::trim).filter(|s| !s.is_empty());
        let (answer, resolution) = match (approved, notes) {
            (true, _) => (DesignCheckAnswer::Approve, "Approved this look."),
            (false, Some(notes)) => (DesignCheckAnswer::Notes(notes.to_owned()), notes),
            (false, None) => return Err(invalid("write what should change, or approve this look")),
        };
        let broker = self.design_check_broker(repo_id, esc).ok_or_else(|| {
            invalid("This run is not active. Resume it to answer, or dismiss this card.")
        })?;
        let member = MemberName::parse_any(&design_check.target_member)?;
        let _serial = self.design_checks_guard();
        let (_repo, store) = self.open_store(repo_id)?;
        if store.get_escalation(&esc.id)?.status != EscalationStatus::AwaitingUser {
            return Err(already_closed());
        }
        if !broker.answer_design_check(&member, design_check.post_seq, &answer)? {
            let closed = store.dismiss_escalation(
                &esc.id,
                Some("This design check was already closed on the board."),
            )?;
            self.emit_escalation_updated(repo_id, &closed);
            return Err(already_closed());
        }
        let updated = store.resolve_escalation_by_user(&esc.id, resolution)?;
        self.emit_escalation_updated(repo_id, &updated);
        Ok(updated)
    }

    /// Dismissing a design check: if its run is active, the check is closed on the board (no
    /// approval) and the member is told not to wait. If not, only the card closes; the board's
    /// check is closed when the run resumes (see [`Self::sync_design_checks`]).
    pub(super) fn dismiss_design_check(
        &self,
        repo_id: &str,
        esc: &SwarmEscalation,
        design_check: &DesignCheck,
        note: Option<&str>,
    ) -> Result<SwarmEscalation, HubError> {
        let _serial = self.design_checks_guard();
        let (_repo, store) = self.open_store(repo_id)?;
        if store.get_escalation(&esc.id)?.status != EscalationStatus::AwaitingUser {
            return Err(invalid("This design check was already closed."));
        }
        if let Some(broker) = self.design_check_broker(repo_id, esc) {
            let member = MemberName::parse_any(&design_check.target_member)?;
            broker.answer_design_check(
                &member,
                design_check.post_seq,
                &DesignCheckAnswer::Close,
            )?;
        }
        let updated = store.dismiss_escalation(&esc.id, note)?;
        self.emit_escalation_updated(repo_id, &updated);
        Ok(updated)
    }

    /// A finished run has no one left to answer: close its open design-check cards. One card
    /// that fails does not stop the rest; the first error is returned.
    pub(in crate::adapters::hub) fn dismiss_run_design_checks(
        &self,
        repo_id: &str,
        run_id: &str,
    ) -> Result<(), HubError> {
        let _serial = self.design_checks_guard();
        let (_repo, store) = self.open_store(repo_id)?;
        let mut first_err = None;
        for esc in store.list_escalations()? {
            if esc.run_id == run_id
                && esc.design_check.is_some()
                && esc.status == EscalationStatus::AwaitingUser
            {
                match store.dismiss_escalation(&esc.id, Some("The run ended before an answer.")) {
                    Ok(updated) => self.emit_escalation_updated(repo_id, &updated),
                    Err(err) => {
                        first_err.get_or_insert(err);
                    }
                }
            }
        }
        first_err.map_or(Ok(()), Err)
    }

    fn emit_escalation_updated(&self, repo_id: &str, esc: &SwarmEscalation) {
        self.emit(HubEvent::EscalationUpdated {
            repo_id: repo_id.to_owned(),
            escalation: esc.clone(),
        });
        self.emit(HubEvent::ReposUpdated);
    }
}
