use std::sync::Arc;

use crate::adapters::drivers::TurnExecutor;
use crate::adapters::hub::SwarmHub;
use crate::adapters::hub::types::{ChatMessage, HubError, HubEvent};
use crate::core::advisor::{
    BriefProposal, BriefStatus, InterviewAnswer, InterviewCard, InterviewQuestion,
    format_brief_revision_prompt, format_interview_answers_message, recommended_interview_answers,
    validate_brief_proposal, validate_interview_card,
};
use crate::core::error::CoreError;
use crate::core::types::{ProofTier, WorkflowMode};

impl<E: TurnExecutor + 'static> SwarmHub<E> {
    pub(super) fn emit_superseded_interviews(&self, repo_id: &str, superseded: Vec<InterviewCard>) {
        if superseded.is_empty() {
            return;
        }
        for card in superseded {
            self.emit(HubEvent::InterviewCardUpdated {
                repo_id: repo_id.to_owned(),
                card,
            });
        }
        self.emit(HubEvent::ReposUpdated);
    }

    pub fn create_interview_card(
        &self,
        repo_id: &str,
        title: &str,
        questions: &[InterviewQuestion],
    ) -> Result<InterviewCard, HubError> {
        validate_interview_card(title, questions)?;
        let (_repo, store) = self.open_store(repo_id)?;
        let superseded = store.dismiss_all_pending_interviews()?;
        let card = store.create_interview_card(title, questions)?;
        let msg = store.append_message(
            "advisor",
            &format!("Interview: {}", card.title),
            Some("interview"),
            Some(&card.id),
        )?;
        for stale in superseded {
            self.emit(HubEvent::InterviewCardUpdated {
                repo_id: repo_id.to_owned(),
                card: stale,
            });
        }
        self.emit(HubEvent::InterviewCardCreated {
            repo_id: repo_id.to_owned(),
            card: card.clone(),
        });
        self.emit(HubEvent::AdvisorMessage {
            repo_id: repo_id.to_owned(),
            message: msg,
        });
        self.emit(HubEvent::ReposUpdated);
        Ok(card)
    }

    pub fn create_brief_proposal(
        &self,
        repo_id: &str,
        title: &str,
        goal: &str,
        locked_decisions: &[String],
        proof_tier: ProofTier,
    ) -> Result<BriefProposal, HubError> {
        validate_brief_proposal(title, goal)?;
        let (_repo, store) = self.open_store(repo_id)?;
        let superseded = store.dismiss_all_pending_interviews()?;
        let brief = store.create_brief_proposal(title, goal, locked_decisions, proof_tier)?;
        let msg = store.append_message(
            "advisor",
            &format!("Brief Preview: {}", brief.title),
            Some("brief"),
            Some(&brief.id),
        )?;
        for stale in superseded {
            self.emit(HubEvent::InterviewCardUpdated {
                repo_id: repo_id.to_owned(),
                card: stale,
            });
        }
        self.emit(HubEvent::BriefCreated {
            repo_id: repo_id.to_owned(),
            brief: brief.clone(),
        });
        self.emit(HubEvent::AdvisorMessage {
            repo_id: repo_id.to_owned(),
            message: msg,
        });
        self.emit(HubEvent::ReposUpdated);
        Ok(brief)
    }

    pub fn set_brief_workflow_mode(
        &self,
        repo_id: &str,
        brief_id: &str,
        workflow_mode: WorkflowMode,
    ) -> Result<BriefProposal, HubError> {
        let (_repo, store) = self.open_store(repo_id)?;
        let brief = store.set_brief_workflow_mode(brief_id, workflow_mode)?;
        self.emit(HubEvent::BriefUpdated {
            repo_id: repo_id.to_owned(),
            brief: brief.clone(),
        });
        self.emit(HubEvent::ReposUpdated);
        Ok(brief)
    }

    pub fn set_brief_benchmark_required(
        &self,
        repo_id: &str,
        brief_id: &str,
        benchmark_required: bool,
    ) -> Result<BriefProposal, HubError> {
        let (_repo, store) = self.open_store(repo_id)?;
        let brief = store.set_brief_benchmark_required(brief_id, benchmark_required)?;
        self.emit(HubEvent::BriefUpdated {
            repo_id: repo_id.to_owned(),
            brief: brief.clone(),
        });
        self.emit(HubEvent::ReposUpdated);
        Ok(brief)
    }

    pub fn dismiss_interview(
        &self,
        repo_id: &str,
        card_id: &str,
    ) -> Result<InterviewCard, HubError> {
        let (_repo, store) = self.open_store(repo_id)?;
        let card = store.dismiss_interview_card(card_id)?;
        self.emit(HubEvent::InterviewCardUpdated {
            repo_id: repo_id.to_owned(),
            card: card.clone(),
        });
        self.emit(HubEvent::ReposUpdated);
        Ok(card)
    }

    pub fn dismiss_brief(&self, repo_id: &str, brief_id: &str) -> Result<BriefProposal, HubError> {
        let (_repo, store) = self.open_store(repo_id)?;
        let brief = store.dismiss_brief(brief_id)?;
        self.emit(HubEvent::BriefUpdated {
            repo_id: repo_id.to_owned(),
            brief: brief.clone(),
        });
        self.emit(HubEvent::ReposUpdated);
        Ok(brief)
    }

    /// Updates a pending brief proposal in place (`title`, `goal`, `locked_decisions`, `proof_tier`)
    /// and broadcasts both `BriefUpdated` and `ReposUpdated` so board and drawer stay live.
    pub fn update_brief_proposal(
        &self,
        repo_id: &str,
        brief_id: &str,
        title: &str,
        goal: &str,
        locked_decisions: &[String],
        proof_tier: ProofTier,
    ) -> Result<BriefProposal, HubError> {
        let (_repo, store) = self.open_store(repo_id)?;
        let brief =
            store.update_brief_proposal(brief_id, title, goal, locked_decisions, proof_tier)?;
        self.emit(HubEvent::BriefUpdated {
            repo_id: repo_id.to_owned(),
            brief: brief.clone(),
        });
        self.emit(HubEvent::ReposUpdated);
        Ok(brief)
    }

    /// Partially updates a pending brief proposal in place, preserving unspecified fields.
    pub fn patch_brief_proposal(
        &self,
        repo_id: &str,
        brief_id: &str,
        title: Option<&str>,
        goal: Option<&str>,
        locked_decisions: Option<&[String]>,
        proof_tier: Option<ProofTier>,
    ) -> Result<BriefProposal, HubError> {
        let (_repo, store) = self.open_store(repo_id)?;
        let existing = store.get_brief_proposal(brief_id)?;
        let next_title = title.unwrap_or(&existing.title);
        let next_goal = goal.unwrap_or(&existing.goal);
        let next_decisions = locked_decisions.unwrap_or(&existing.locked_decisions);
        let next_tier = proof_tier.unwrap_or(existing.proof_tier);
        let brief = store.update_brief_proposal(
            brief_id,
            next_title,
            next_goal,
            next_decisions,
            next_tier,
        )?;
        self.emit(HubEvent::BriefUpdated {
            repo_id: repo_id.to_owned(),
            brief: brief.clone(),
        });
        self.emit(HubEvent::ReposUpdated);
        Ok(brief)
    }

    /// Dispatches a strictly read-only Advisor revision turn instructing the Advisor to update
    /// the pending brief in place via `update_swarm_brief`.
    pub fn revise_brief_with_advisor(
        self: &Arc<Self>,
        repo_id: &str,
        brief_id: &str,
        feedback: &str,
    ) -> Result<ChatMessage, HubError> {
        let clean_feedback = feedback.trim();
        if clean_feedback.is_empty() {
            return Err(HubError::Core(CoreError::InvalidConfig(
                "revision feedback must not be empty".to_owned(),
            )));
        }
        let (_repo, store) = self.open_store(repo_id)?;
        let brief = store.get_brief_proposal(brief_id)?;
        if brief.status != BriefStatus::Pending {
            return Err(HubError::Core(CoreError::InvalidConfig(format!(
                "brief '{brief_id}' cannot be revised in status {:?}",
                brief.status
            ))));
        }
        let prompt = format_brief_revision_prompt(&brief, clean_feedback);
        self.send_advisor_message(repo_id, &prompt)
    }

    /// Submits answers to a pending Interview Card (or auto-selects recommended defaults) and
    /// spawns the follow-up Advisor turn so the Advisor immediately drafts a Brief Preview Card.
    pub fn submit_interview(
        self: &Arc<Self>,
        repo_id: &str,
        card_id: &str,
        answers: Option<Vec<InterviewAnswer>>,
        use_recommended: bool,
    ) -> Result<InterviewCard, HubError> {
        let (_repo, store) = self.open_store(repo_id)?;
        let existing = store.get_interview_card(card_id)?;
        let resolved = if use_recommended {
            recommended_interview_answers(&existing)
        } else {
            answers.unwrap_or_else(|| recommended_interview_answers(&existing))
        };
        let updated = store.submit_interview_card(card_id, &resolved)?;
        self.emit(HubEvent::InterviewCardUpdated {
            repo_id: repo_id.to_owned(),
            card: updated.clone(),
        });
        let prompt = format_interview_answers_message(&updated, &resolved);
        self.send_advisor_message(repo_id, &prompt)?;
        Ok(updated)
    }
}
