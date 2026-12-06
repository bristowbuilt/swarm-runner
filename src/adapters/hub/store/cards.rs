use chrono::Utc;
use rusqlite::{OptionalExtension, params};
use uuid::Uuid;

use super::AdvisorStore;
use crate::adapters::hub::types::HubError;
use crate::core::advisor::{
    BriefProposal, BriefStatus, CardStatus, InterviewAnswer, InterviewCard, InterviewQuestion,
    can_dismiss_brief, can_dismiss_interview, validate_brief_proposal, validate_interview_card,
};
use crate::core::error::CoreError;
use crate::core::types::{ProofTier, WorkflowMode};

impl AdvisorStore {
    pub fn create_interview_card(
        &self,
        title: &str,
        questions: &[InterviewQuestion],
    ) -> Result<InterviewCard, HubError> {
        validate_interview_card(title, questions)?;
        let id = format!("int-{}", &Uuid::new_v4().to_string()[..8]);
        let now = Utc::now().to_rfc3339();
        let questions_json = serde_json::to_string(questions)?;
        let status_str = serde_json::to_string(&CardStatus::Pending)?;
        self.conn.execute(
            "INSERT INTO interview_cards (id, title, questions_json, status, answers_json, created_at_utc)
             VALUES (?1, ?2, ?3, ?4, '[]', ?5)",
            params![id, title.trim(), questions_json, status_str, now],
        )?;
        Ok(InterviewCard {
            id,
            title: title.trim().to_owned(),
            questions: questions.to_vec(),
            status: CardStatus::Pending,
            answers: Vec::new(),
            created_at_utc: now,
        })
    }

    pub fn get_interview_card(&self, card_id: &str) -> Result<InterviewCard, HubError> {
        let row = self
            .conn
            .query_row(
                "SELECT id, title, questions_json, status, answers_json, created_at_utc
                 FROM interview_cards WHERE id = ?1",
                params![card_id],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, String>(4)?,
                        r.get::<_, String>(5)?,
                    ))
                },
            )
            .optional()?
            .ok_or_else(|| HubError::CardNotFound(card_id.to_owned()))?;
        decode_interview_row(row)
    }

    pub fn submit_interview_card(
        &self,
        card_id: &str,
        answers: &[InterviewAnswer],
    ) -> Result<InterviewCard, HubError> {
        let mut card = self.get_interview_card(card_id)?;
        if card.status != CardStatus::Pending {
            return Err(HubError::Core(CoreError::InvalidConfig(format!(
                "interview card '{card_id}' cannot be submitted in status {:?}",
                card.status
            ))));
        }
        let pending_str = serde_json::to_string(&CardStatus::Pending)?;
        card.status = CardStatus::Submitted;
        card.answers = answers.to_vec();
        let status_str = serde_json::to_string(&card.status)?;
        let answers_json = serde_json::to_string(&card.answers)?;
        let updated = self.conn.execute(
            "UPDATE interview_cards SET status = ?1, answers_json = ?2 WHERE id = ?3 AND status = ?4",
            params![status_str, answers_json, card_id, pending_str],
        )?;
        if updated == 0 {
            let current = self.get_interview_card(card_id)?;
            return Err(HubError::Core(CoreError::InvalidConfig(format!(
                "interview card '{card_id}' cannot be submitted in status {:?}",
                current.status
            ))));
        }
        Ok(card)
    }

    pub fn dismiss_interview_card(&self, card_id: &str) -> Result<InterviewCard, HubError> {
        let mut card = self.get_interview_card(card_id)?;
        if !can_dismiss_interview(card.status) {
            return Err(HubError::Core(CoreError::InvalidConfig(format!(
                "interview card '{card_id}' is already submitted and cannot be dismissed"
            ))));
        }
        if card.status == CardStatus::Dismissed {
            return Ok(card);
        }
        card.status = CardStatus::Dismissed;
        let status_str = serde_json::to_string(&card.status)?;
        self.conn.execute(
            "UPDATE interview_cards SET status = ?1 WHERE id = ?2",
            params![status_str, card_id],
        )?;
        Ok(card)
    }

    pub fn dismiss_all_pending_interviews(&self) -> Result<Vec<InterviewCard>, HubError> {
        let pending_str = serde_json::to_string(&CardStatus::Pending)?;
        let dismissed_str = serde_json::to_string(&CardStatus::Dismissed)?;
        let tx = self.conn.unchecked_transaction()?;
        let mut superseded = Vec::new();
        {
            let mut stmt = tx.prepare(
                "SELECT id, title, questions_json, status, answers_json, created_at_utc
                 FROM interview_cards
                 WHERE status = ?1
                 ORDER BY rowid ASC",
            )?;
            let rows = stmt.query_map(params![pending_str], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, String>(5)?,
                ))
            })?;
            for row in rows {
                let mut card = decode_interview_row(row?)?;
                if can_dismiss_interview(card.status) && card.status == CardStatus::Pending {
                    card.status = CardStatus::Dismissed;
                    superseded.push(card);
                }
            }
        }
        if !superseded.is_empty() {
            tx.execute(
                "UPDATE interview_cards SET status = ?1 WHERE status = ?2",
                params![dismissed_str, pending_str],
            )?;
        }
        tx.commit()?;
        Ok(superseded)
    }

    pub fn list_interview_cards(&self) -> Result<Vec<InterviewCard>, HubError> {
        let mut stmt = self.conn.prepare(
            "SELECT id, title, questions_json, status, answers_json, created_at_utc
             FROM interview_cards ORDER BY rowid ASC",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, String>(5)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(decode_interview_row(row?)?);
        }
        Ok(out)
    }

    pub fn create_brief_proposal(
        &self,
        title: &str,
        goal: &str,
        locked_decisions: &[String],
        proof_tier: ProofTier,
    ) -> Result<BriefProposal, HubError> {
        validate_brief_proposal(title, goal)?;
        let id = format!("brief-{}", &Uuid::new_v4().to_string()[..8]);
        let now = Utc::now().to_rfc3339();
        let clean_decisions: Vec<String> = locked_decisions
            .iter()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .collect();
        let decisions_json = serde_json::to_string(&clean_decisions)?;
        let tier_str = serde_json::to_string(&proof_tier)?;
        let status_str = serde_json::to_string(&BriefStatus::Pending)?;
        self.conn.execute(
            "INSERT INTO brief_proposals
                 (id, title, goal, locked_decisions_json, proof_tier, status, launched_run_id, created_at_utc)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, NULL, ?7)",
            params![
                id,
                title.trim(),
                goal.trim(),
                decisions_json,
                tier_str,
                status_str,
                now
            ],
        )?;
        Ok(BriefProposal {
            id,
            title: title.trim().to_owned(),
            goal: goal.trim().to_owned(),
            locked_decisions: clean_decisions,
            proof_tier,
            workflow_mode: WorkflowMode::Standard,
            status: BriefStatus::Pending,
            launched_run_id: None,
            created_at_utc: now,
        })
    }

    pub fn set_brief_workflow_mode(
        &self,
        brief_id: &str,
        workflow_mode: WorkflowMode,
    ) -> Result<BriefProposal, HubError> {
        let mut brief = self.get_brief_proposal(brief_id)?;
        brief.workflow_mode = workflow_mode;
        let mode_str = serde_json::to_string(&workflow_mode)?;
        self.conn.execute(
            "UPDATE brief_proposals SET workflow_mode = ?1 WHERE id = ?2",
            params![mode_str, brief_id],
        )?;
        Ok(brief)
    }

    pub fn get_brief_proposal(&self, brief_id: &str) -> Result<BriefProposal, HubError> {
        let row = self
            .conn
            .query_row(
                "SELECT id, title, goal, locked_decisions_json, proof_tier, status, launched_run_id, created_at_utc, workflow_mode
                 FROM brief_proposals WHERE id = ?1",
                params![brief_id],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, String>(4)?,
                        r.get::<_, String>(5)?,
                        r.get::<_, Option<String>>(6)?,
                        r.get::<_, String>(7)?,
                        r.get::<_, String>(8)?,
                    ))
                },
            )
            .optional()?
            .ok_or_else(|| HubError::BriefNotFound(brief_id.to_owned()))?;
        decode_brief_row(row)
    }

    pub fn update_brief_proposal(
        &self,
        brief_id: &str,
        title: &str,
        goal: &str,
        locked_decisions: &[String],
        proof_tier: ProofTier,
    ) -> Result<BriefProposal, HubError> {
        let mut brief = self.get_brief_proposal(brief_id)?;
        if brief.status != BriefStatus::Pending {
            return Err(HubError::Core(CoreError::InvalidConfig(format!(
                "brief '{brief_id}' cannot be updated in status {:?}",
                brief.status
            ))));
        }
        validate_brief_proposal(title, goal)?;
        let clean_decisions: Vec<String> = locked_decisions
            .iter()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .collect();
        title.trim().clone_into(&mut brief.title);
        goal.trim().clone_into(&mut brief.goal);
        brief.locked_decisions = clean_decisions;
        brief.proof_tier = proof_tier;
        let decisions_json = serde_json::to_string(&brief.locked_decisions)?;
        let tier_str = serde_json::to_string(&brief.proof_tier)?;
        self.conn.execute(
            "UPDATE brief_proposals
             SET title = ?1, goal = ?2, locked_decisions_json = ?3, proof_tier = ?4
             WHERE id = ?5",
            params![brief.title, brief.goal, decisions_json, tier_str, brief_id],
        )?;
        Ok(brief)
    }

    pub fn update_brief_launched(
        &self,
        brief_id: &str,
        title: &str,
        goal: &str,
        proof_tier: ProofTier,
        run_id: &str,
    ) -> Result<BriefProposal, HubError> {
        let mut brief = self.get_brief_proposal(brief_id)?;
        title.trim().clone_into(&mut brief.title);
        goal.trim().clone_into(&mut brief.goal);
        brief.proof_tier = proof_tier;
        brief.status = BriefStatus::Launched;
        brief.launched_run_id = Some(run_id.to_owned());
        let tier_str = serde_json::to_string(&proof_tier)?;
        let status_str = serde_json::to_string(&brief.status)?;
        self.conn.execute(
            "UPDATE brief_proposals
             SET title = ?1, goal = ?2, proof_tier = ?3, status = ?4, launched_run_id = ?5
             WHERE id = ?6",
            params![
                brief.title,
                brief.goal,
                tier_str,
                status_str,
                run_id,
                brief_id
            ],
        )?;
        Ok(brief)
    }

    pub fn dismiss_brief(&self, brief_id: &str) -> Result<BriefProposal, HubError> {
        let mut brief = self.get_brief_proposal(brief_id)?;
        if !can_dismiss_brief(brief.status) {
            return Err(HubError::Core(CoreError::InvalidConfig(format!(
                "brief '{brief_id}' is already launched and cannot be dismissed"
            ))));
        }
        if brief.status == BriefStatus::Dismissed {
            return Ok(brief);
        }
        brief.status = BriefStatus::Dismissed;
        let status_str = serde_json::to_string(&brief.status)?;
        self.conn.execute(
            "UPDATE brief_proposals SET status = ?1 WHERE id = ?2",
            params![status_str, brief_id],
        )?;
        Ok(brief)
    }

    pub fn list_brief_proposals(&self) -> Result<Vec<BriefProposal>, HubError> {
        let mut stmt = self.conn.prepare(
            "SELECT id, title, goal, locked_decisions_json, proof_tier, status, launched_run_id, created_at_utc, workflow_mode
             FROM brief_proposals ORDER BY rowid ASC",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, String>(5)?,
                r.get::<_, Option<String>>(6)?,
                r.get::<_, String>(7)?,
                r.get::<_, String>(8)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(decode_brief_row(row?)?);
        }
        Ok(out)
    }
}

type InterviewRow = (String, String, String, String, String, String);
type BriefRow = (
    String,
    String,
    String,
    String,
    String,
    String,
    Option<String>,
    String,
    String,
);

fn decode_interview_row(row: InterviewRow) -> Result<InterviewCard, HubError> {
    Ok(InterviewCard {
        id: row.0,
        title: row.1,
        questions: serde_json::from_str(&row.2)?,
        status: serde_json::from_str(&row.3)?,
        answers: serde_json::from_str(&row.4)?,
        created_at_utc: row.5,
    })
}

fn decode_brief_row(row: BriefRow) -> Result<BriefProposal, HubError> {
    Ok(BriefProposal {
        id: row.0,
        title: row.1,
        goal: row.2,
        locked_decisions: serde_json::from_str(&row.3)?,
        proof_tier: serde_json::from_str(&row.4)?,
        workflow_mode: serde_json::from_str(&row.8).unwrap_or(WorkflowMode::Standard),
        status: serde_json::from_str(&row.5)?,
        launched_run_id: row.6,
        created_at_utc: row.7,
    })
}
