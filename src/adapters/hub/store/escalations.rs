use chrono::Utc;
use rusqlite::{OptionalExtension, params};
use uuid::Uuid;

use super::AdvisorStore;
use crate::adapters::hub::types::HubError;
use crate::core::error::CoreError;
use crate::core::escalation::{
    DesignCheck, EscalationCategory, EscalationOption, EscalationStatus, SwarmEscalation,
    can_transition_escalation, validate_user_escalation_presentation,
};

impl AdvisorStore {
    pub fn create_escalation(
        &self,
        run_id: &str,
        channel: &str,
        category: EscalationCategory,
        coordinator_summary: &str,
        coordinator_details: Option<&str>,
    ) -> Result<SwarmEscalation, HubError> {
        let clean_summary = coordinator_summary.trim();
        if clean_summary.is_empty() {
            return Err(HubError::Core(CoreError::InvalidConfig(
                "escalation summary must not be empty".to_owned(),
            )));
        }
        let clean_details = coordinator_details
            .map(str::trim)
            .filter(|d| !d.is_empty())
            .map(ToOwned::to_owned);
        let clean_channel = match channel.trim() {
            "" => "main",
            other => other,
        };
        let id = format!("esc-{}", &Uuid::new_v4().to_string()[..8]);
        let now = Utc::now().to_rfc3339();
        let status = EscalationStatus::PendingAdvisor;
        let category_str = serde_json::to_string(&category)?;
        let status_str = serde_json::to_string(&status)?;

        self.conn.execute(
            "INSERT INTO swarm_escalations
                 (id, run_id, channel, category, coordinator_summary, coordinator_details,
                  status, user_title, user_summary, options_json, resolution, resolved_by,
                  created_at_utc, updated_at_utc)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, NULL, NULL, '[]', NULL, NULL, ?8, ?9)",
            params![
                id,
                run_id,
                clean_channel,
                category_str,
                clean_summary,
                clean_details,
                status_str,
                now,
                now,
            ],
        )?;

        Ok(SwarmEscalation {
            id,
            run_id: run_id.to_owned(),
            channel: clean_channel.to_owned(),
            category,
            coordinator_summary: clean_summary.to_owned(),
            coordinator_details: clean_details,
            status,
            user_title: None,
            user_summary: None,
            options: Vec::new(),
            resolution: None,
            resolved_by: None,
            created_at_utc: now.clone(),
            updated_at_utc: now,
            design_check: None,
        })
    }

    /// The card for an open design check on a run's board, shown to the owner at once (never
    /// through Advisor triage). Idempotent: `None` when that run's post already has a card.
    pub fn create_design_check_escalation(
        &self,
        run_id: &str,
        check: &DesignCheck,
    ) -> Result<Option<SwarmEscalation>, HubError> {
        let id = format!("esc-{}", &Uuid::new_v4().to_string()[..8]);
        let now = Utc::now().to_rfc3339();
        let channel = match check.channel.trim() {
            "" => "main",
            other => other,
        };
        let title = match check.title.trim() {
            "" => "Does this look right?",
            other => other,
        };
        // The unique index on (run_id, design check post) makes a second insert a no-op.
        let inserted = self.conn.execute(
            "INSERT OR IGNORE INTO swarm_escalations
                 (id, run_id, channel, category, coordinator_summary, coordinator_details,
                  status, user_title, user_summary, options_json, resolution, resolved_by,
                  created_at_utc, updated_at_utc, design_check_json)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?5, ?6, '[]', NULL, NULL, ?8, ?8, ?9)",
            params![
                id,
                run_id,
                channel,
                serde_json::to_string(&EscalationCategory::VisualCheckpoint)?,
                title,
                check.summary.trim(),
                serde_json::to_string(&EscalationStatus::AwaitingUser)?,
                now,
                serde_json::to_string(check)?,
            ],
        )?;
        if inserted == 0 {
            return Ok(None);
        }
        self.get_escalation(&id).map(Some)
    }

    pub fn get_escalation(&self, escalation_id: &str) -> Result<SwarmEscalation, HubError> {
        let row = self
            .conn
            .query_row(
                "SELECT id, run_id, channel, category, coordinator_summary, coordinator_details,
                        status, user_title, user_summary, options_json, resolution, resolved_by,
                        created_at_utc, updated_at_utc, design_check_json
                 FROM swarm_escalations
                 WHERE id = ?1",
                params![escalation_id],
                read_escalation_row,
            )
            .optional()?
            .ok_or_else(|| HubError::EscalationNotFound(escalation_id.to_owned()))?;
        decode_escalation_row(row)
    }

    pub fn list_escalations(&self) -> Result<Vec<SwarmEscalation>, HubError> {
        let mut stmt = self.conn.prepare(
            "SELECT id, run_id, channel, category, coordinator_summary, coordinator_details,
                    status, user_title, user_summary, options_json, resolution, resolved_by,
                    created_at_utc, updated_at_utc, design_check_json
             FROM swarm_escalations
             ORDER BY rowid ASC",
        )?;
        let rows = stmt.query_map([], read_escalation_row)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(decode_escalation_row(row?)?);
        }
        Ok(out)
    }

    pub fn resolve_escalation_by_advisor(
        &self,
        escalation_id: &str,
        resolution: &str,
    ) -> Result<SwarmEscalation, HubError> {
        let clean_res = resolution.trim();
        if clean_res.is_empty() {
            return Err(HubError::Core(CoreError::InvalidConfig(
                "escalation resolution must not be empty".to_owned(),
            )));
        }
        let mut esc = self.get_escalation(escalation_id)?;
        let next = EscalationStatus::ResolvedByAdvisor;
        if !can_transition_escalation(esc.status, next) {
            return Err(HubError::Core(CoreError::InvalidConfig(format!(
                "escalation '{escalation_id}' cannot transition from {:?} to {:?}",
                esc.status, next
            ))));
        }
        let prev_str = serde_json::to_string(&esc.status)?;
        let next_str = serde_json::to_string(&next)?;
        let now = Utc::now().to_rfc3339();
        let updated = self.conn.execute(
            "UPDATE swarm_escalations
             SET status = ?1, resolution = ?2, resolved_by = 'advisor', updated_at_utc = ?3
             WHERE id = ?4 AND status = ?5",
            params![next_str, clean_res, now, escalation_id, prev_str],
        )?;
        if updated == 0 {
            let current = self.get_escalation(escalation_id)?;
            return Err(HubError::Core(CoreError::InvalidConfig(format!(
                "escalation '{escalation_id}' cannot transition from {:?} to {:?}",
                current.status, next
            ))));
        }
        esc.status = next;
        esc.resolution = Some(clean_res.to_owned());
        esc.resolved_by = Some("advisor".to_owned());
        esc.updated_at_utc = now;
        Ok(esc)
    }

    pub fn escalate_to_user(
        &self,
        escalation_id: &str,
        title: &str,
        summary: &str,
        options: &[EscalationOption],
    ) -> Result<SwarmEscalation, HubError> {
        validate_user_escalation_presentation(title, summary, options)?;
        let mut esc = self.get_escalation(escalation_id)?;
        let next = EscalationStatus::AwaitingUser;
        if !can_transition_escalation(esc.status, next) {
            return Err(HubError::Core(CoreError::InvalidConfig(format!(
                "escalation '{escalation_id}' cannot transition from {:?} to {:?}",
                esc.status, next
            ))));
        }
        let clean_title = title.trim().to_owned();
        let clean_summary = summary.trim().to_owned();
        let clean_options: Vec<EscalationOption> = options
            .iter()
            .map(|o| EscalationOption {
                label: o.label.trim().to_owned(),
                recommended: o.recommended,
            })
            .collect();
        let prev_str = serde_json::to_string(&esc.status)?;
        let next_str = serde_json::to_string(&next)?;
        let options_json = serde_json::to_string(&clean_options)?;
        let now = Utc::now().to_rfc3339();
        let updated = self.conn.execute(
            "UPDATE swarm_escalations
             SET status = ?1, user_title = ?2, user_summary = ?3, options_json = ?4, updated_at_utc = ?5
             WHERE id = ?6 AND status = ?7",
            params![
                next_str,
                clean_title,
                clean_summary,
                options_json,
                now,
                escalation_id,
                prev_str,
            ],
        )?;
        if updated == 0 {
            let current = self.get_escalation(escalation_id)?;
            return Err(HubError::Core(CoreError::InvalidConfig(format!(
                "escalation '{escalation_id}' cannot transition from {:?} to {:?}",
                current.status, next
            ))));
        }
        esc.status = next;
        esc.user_title = Some(clean_title);
        esc.user_summary = Some(clean_summary);
        esc.options = clean_options;
        esc.updated_at_utc = now;
        Ok(esc)
    }

    pub fn resolve_escalation_by_user(
        &self,
        escalation_id: &str,
        resolution: &str,
    ) -> Result<SwarmEscalation, HubError> {
        let clean_res = resolution.trim();
        if clean_res.is_empty() {
            return Err(HubError::Core(CoreError::InvalidConfig(
                "escalation resolution must not be empty".to_owned(),
            )));
        }
        let mut esc = self.get_escalation(escalation_id)?;
        let next = EscalationStatus::ResolvedByUser;
        if !can_transition_escalation(esc.status, next) {
            return Err(HubError::Core(CoreError::InvalidConfig(format!(
                "escalation '{escalation_id}' cannot transition from {:?} to {:?}",
                esc.status, next
            ))));
        }
        let prev_str = serde_json::to_string(&esc.status)?;
        let next_str = serde_json::to_string(&next)?;
        let now = Utc::now().to_rfc3339();
        let updated = self.conn.execute(
            "UPDATE swarm_escalations
             SET status = ?1, resolution = ?2, resolved_by = 'owner', updated_at_utc = ?3
             WHERE id = ?4 AND status = ?5",
            params![next_str, clean_res, now, escalation_id, prev_str],
        )?;
        if updated == 0 {
            let current = self.get_escalation(escalation_id)?;
            return Err(HubError::Core(CoreError::InvalidConfig(format!(
                "escalation '{escalation_id}' cannot transition from {:?} to {:?}",
                current.status, next
            ))));
        }
        esc.status = next;
        esc.resolution = Some(clean_res.to_owned());
        esc.resolved_by = Some("owner".to_owned());
        esc.updated_at_utc = now;
        Ok(esc)
    }

    pub fn dismiss_escalation(
        &self,
        escalation_id: &str,
        note: Option<&str>,
    ) -> Result<SwarmEscalation, HubError> {
        let mut esc = self.get_escalation(escalation_id)?;
        let next = EscalationStatus::Dismissed;
        if !can_transition_escalation(esc.status, next) {
            return Err(HubError::Core(CoreError::InvalidConfig(format!(
                "escalation '{escalation_id}' cannot transition from {:?} to {:?}",
                esc.status, next
            ))));
        }
        let resolution = note.map(str::trim).filter(|s| !s.is_empty()).map_or_else(
            || "Dismissed by user — proceed with best judgment.".to_owned(),
            ToOwned::to_owned,
        );
        let prev_str = serde_json::to_string(&esc.status)?;
        let next_str = serde_json::to_string(&next)?;
        let now = Utc::now().to_rfc3339();
        let updated = self.conn.execute(
            "UPDATE swarm_escalations
             SET status = ?1, resolution = ?2, resolved_by = 'owner', updated_at_utc = ?3
             WHERE id = ?4 AND status = ?5",
            params![next_str, resolution, now, escalation_id, prev_str],
        )?;
        if updated == 0 {
            let current = self.get_escalation(escalation_id)?;
            return Err(HubError::Core(CoreError::InvalidConfig(format!(
                "escalation '{escalation_id}' cannot transition from {:?} to {:?}",
                current.status, next
            ))));
        }
        esc.status = next;
        esc.resolution = Some(resolution);
        esc.resolved_by = Some("owner".to_owned());
        esc.updated_at_utc = now;
        Ok(esc)
    }
}

struct EscalationRow {
    id: String,
    run_id: String,
    channel: String,
    category_json: String,
    coordinator_summary: String,
    coordinator_details: Option<String>,
    status_json: String,
    user_title: Option<String>,
    user_summary: Option<String>,
    options_json: String,
    resolution: Option<String>,
    resolved_by: Option<String>,
    created_at_utc: String,
    updated_at_utc: String,
    design_check_json: Option<String>,
}

fn read_escalation_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<EscalationRow> {
    Ok(EscalationRow {
        id: r.get(0)?,
        run_id: r.get(1)?,
        channel: r.get(2)?,
        category_json: r.get(3)?,
        coordinator_summary: r.get(4)?,
        coordinator_details: r.get(5)?,
        status_json: r.get(6)?,
        user_title: r.get(7)?,
        user_summary: r.get(8)?,
        options_json: r.get(9)?,
        resolution: r.get(10)?,
        resolved_by: r.get(11)?,
        created_at_utc: r.get(12)?,
        updated_at_utc: r.get(13)?,
        design_check_json: r.get(14)?,
    })
}

fn decode_escalation_row(row: EscalationRow) -> Result<SwarmEscalation, HubError> {
    Ok(SwarmEscalation {
        id: row.id,
        run_id: row.run_id,
        channel: row.channel,
        category: serde_json::from_str(&row.category_json)?,
        coordinator_summary: row.coordinator_summary,
        coordinator_details: row.coordinator_details,
        status: serde_json::from_str(&row.status_json)?,
        user_title: row.user_title,
        user_summary: row.user_summary,
        options: serde_json::from_str(&row.options_json)?,
        resolution: row.resolution,
        resolved_by: row.resolved_by,
        created_at_utc: row.created_at_utc,
        updated_at_utc: row.updated_at_utc,
        design_check: row
            .design_check_json
            .as_deref()
            .map(serde_json::from_str)
            .transpose()?,
    })
}
