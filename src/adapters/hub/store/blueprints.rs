//! Per-repository SQLite persistence for Blueprints (`blueprints`, `blueprint_challenges`,
//! `blueprint_brief_links`).

use chrono::Utc;
use rusqlite::{Connection, OptionalExtension, params};
use uuid::Uuid;

use crate::adapters::hub::types::HubError;
use crate::core::blueprint::{
    BlueprintBriefLink, BlueprintChallengeRound, BlueprintRecord, BlueprintSpec, BlueprintStatus,
    ChallengeFinding, ChallengeVerdict, can_dismiss_blueprint, can_edit_blueprint,
    validate_blueprint_spec,
};
use crate::core::error::CoreError;

use super::AdvisorStore;

const BLUEPRINTS_SCHEMA_SQL: &str = "
CREATE TABLE IF NOT EXISTS blueprints (
    id TEXT PRIMARY KEY,
    slug TEXT NOT NULL,
    title TEXT NOT NULL,
    kind TEXT NOT NULL,
    spec_json TEXT NOT NULL,
    status TEXT NOT NULL,
    revision INTEGER NOT NULL DEFAULT 1,
    applied_files_json TEXT NOT NULL DEFAULT '[]',
    created_at_utc TEXT NOT NULL,
    updated_at_utc TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_blueprints_status
    ON blueprints(status);
CREATE TABLE IF NOT EXISTS blueprint_challenges (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    blueprint_id TEXT NOT NULL,
    round INTEGER NOT NULL,
    model TEXT NOT NULL,
    verdict TEXT NOT NULL,
    summary TEXT NOT NULL,
    findings_json TEXT NOT NULL DEFAULT '[]',
    created_at_utc TEXT NOT NULL,
    UNIQUE(blueprint_id, round)
);
CREATE INDEX IF NOT EXISTS idx_blueprint_challenges_bp
    ON blueprint_challenges(blueprint_id, round);
CREATE TABLE IF NOT EXISTS blueprint_brief_links (
    blueprint_id TEXT NOT NULL,
    brief_id TEXT NOT NULL,
    ticket_key TEXT NOT NULL,
    wave INTEGER NOT NULL,
    depends_on_brief_ids_json TEXT NOT NULL DEFAULT '[]',
    PRIMARY KEY (blueprint_id, brief_id)
);
CREATE INDEX IF NOT EXISTS idx_blueprint_brief_links_bp
    ON blueprint_brief_links(blueprint_id, wave);
";

pub(super) fn init_blueprints_schema(conn: &Connection) -> Result<(), HubError> {
    conn.execute_batch(BLUEPRINTS_SCHEMA_SQL)?;
    Ok(())
}

type BlueprintRow = (String, String, String, i64, String, String, String);

impl AdvisorStore {
    pub fn create_blueprint(&self, spec: &BlueprintSpec) -> Result<BlueprintRecord, HubError> {
        validate_blueprint_spec(spec)?;
        let id = format!("bp-{}", &Uuid::new_v4().to_string()[..8]);
        let now = Utc::now().to_rfc3339();
        let kind_str = serde_json::to_string(&spec.kind)?;
        let spec_json = serde_json::to_string(spec)?;
        let status_str = serde_json::to_string(&BlueprintStatus::Draft)?;
        self.conn.execute(
            "INSERT INTO blueprints
                 (id, slug, title, kind, spec_json, status, revision, applied_files_json, created_at_utc, updated_at_utc)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, 1, '[]', ?7, ?8)",
            params![
                id,
                spec.slug,
                spec.title.trim(),
                kind_str,
                spec_json,
                status_str,
                now,
                now
            ],
        )?;
        Ok(BlueprintRecord {
            id,
            spec: spec.clone(),
            status: BlueprintStatus::Draft,
            revision: 1,
            challenges: Vec::new(),
            materialized_links: Vec::new(),
            applied_files: Vec::new(),
            created_at_utc: now.clone(),
            updated_at_utc: now,
        })
    }

    pub fn get_blueprint(&self, blueprint_id: &str) -> Result<BlueprintRecord, HubError> {
        load_blueprint_from_conn(&self.conn, blueprint_id)
    }

    pub fn list_blueprints(&self) -> Result<Vec<BlueprintRecord>, HubError> {
        let mut stmt = self.conn.prepare(
            "SELECT id, spec_json, status, revision, applied_files_json, created_at_utc, updated_at_utc
             FROM blueprints
             ORDER BY rowid ASC",
        )?;
        let rows: Vec<BlueprintRow> = stmt
            .query_map([], map_blueprint_row)?
            .collect::<Result<Vec<_>, _>>()?;
        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            out.push(hydrate_blueprint_row(&self.conn, row)?);
        }
        Ok(out)
    }

    pub fn update_blueprint_spec(
        &self,
        blueprint_id: &str,
        spec: &BlueprintSpec,
    ) -> Result<BlueprintRecord, HubError> {
        validate_blueprint_spec(spec)?;
        let tx = self.conn.unchecked_transaction()?;
        let current_status = fetch_blueprint_status(&tx, blueprint_id)?;
        if !can_edit_blueprint(current_status) {
            return Err(HubError::Core(CoreError::InvalidConfig(format!(
                "blueprint '{blueprint_id}' cannot be edited in status {current_status:?}"
            ))));
        }
        let now = Utc::now().to_rfc3339();
        let kind_str = serde_json::to_string(&spec.kind)?;
        let spec_json = serde_json::to_string(spec)?;
        let draft_str = serde_json::to_string(&BlueprintStatus::Draft)?;
        let updated = tx.execute(
            "UPDATE blueprints
             SET slug = ?1, title = ?2, kind = ?3, spec_json = ?4, revision = revision + 1, updated_at_utc = ?5
             WHERE id = ?6 AND status = ?7",
            params![
                spec.slug,
                spec.title.trim(),
                kind_str,
                spec_json,
                now,
                blueprint_id,
                draft_str
            ],
        )?;
        if updated == 0 {
            return Err(HubError::Core(CoreError::InvalidConfig(format!(
                "blueprint '{blueprint_id}' is no longer editable"
            ))));
        }
        tx.commit()?;
        self.get_blueprint(blueprint_id)
    }

    pub fn transition_blueprint_status(
        &self,
        blueprint_id: &str,
        from: BlueprintStatus,
        to: BlueprintStatus,
    ) -> Result<BlueprintRecord, HubError> {
        let tx = self.conn.unchecked_transaction()?;
        let current = fetch_blueprint_status(&tx, blueprint_id)?;
        if current != from {
            return Err(HubError::Core(CoreError::InvalidConfig(format!(
                "blueprint '{blueprint_id}' status is {current:?}, expected {from:?} to transition to {to:?}"
            ))));
        }
        let from_str = serde_json::to_string(&from)?;
        let to_str = serde_json::to_string(&to)?;
        let now = Utc::now().to_rfc3339();
        let updated = tx.execute(
            "UPDATE blueprints SET status = ?1, updated_at_utc = ?2 WHERE id = ?3 AND status = ?4",
            params![to_str, now, blueprint_id, from_str],
        )?;
        if updated == 0 {
            return Err(HubError::Core(CoreError::InvalidConfig(format!(
                "blueprint '{blueprint_id}' failed status transition {from:?} -> {to:?}"
            ))));
        }
        tx.commit()?;
        self.get_blueprint(blueprint_id)
    }

    pub fn record_blueprint_challenge(
        &self,
        blueprint_id: &str,
        model: &str,
        verdict: ChallengeVerdict,
        summary: &str,
        findings: &[ChallengeFinding],
    ) -> Result<BlueprintRecord, HubError> {
        let tx = self.conn.unchecked_transaction()?;
        let _ = fetch_blueprint_status(&tx, blueprint_id)?;
        let next_round: i64 = tx.query_row(
            "SELECT COALESCE(MAX(round), 0) + 1 FROM blueprint_challenges WHERE blueprint_id = ?1",
            params![blueprint_id],
            |r| r.get(0),
        )?;
        let now = Utc::now().to_rfc3339();
        let verdict_str = serde_json::to_string(&verdict)?;
        let findings_json = serde_json::to_string(findings)?;
        tx.execute(
            "INSERT INTO blueprint_challenges
                 (blueprint_id, round, model, verdict, summary, findings_json, created_at_utc)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                blueprint_id,
                next_round,
                model.trim(),
                verdict_str,
                summary.trim(),
                findings_json,
                now
            ],
        )?;
        tx.execute(
            "UPDATE blueprints SET updated_at_utc = ?1 WHERE id = ?2",
            params![now, blueprint_id],
        )?;
        tx.commit()?;
        self.get_blueprint(blueprint_id)
    }

    pub fn record_blueprint_materialization(
        &self,
        blueprint_id: &str,
        links: &[BlueprintBriefLink],
        applied_files: &[String],
    ) -> Result<BlueprintRecord, HubError> {
        let tx = self.conn.unchecked_transaction()?;
        let current = fetch_blueprint_status(&tx, blueprint_id)?;
        if current != BlueprintStatus::Locked {
            return Err(HubError::Core(CoreError::InvalidConfig(format!(
                "blueprint '{blueprint_id}' cannot be materialized in status {current:?}; must be locked"
            ))));
        }
        for link in links {
            if link.blueprint_id != blueprint_id {
                return Err(HubError::Core(CoreError::InvalidConfig(format!(
                    "materialization link references blueprint '{}', expected '{blueprint_id}'",
                    link.blueprint_id
                ))));
            }
        }
        let now = Utc::now().to_rfc3339();
        let locked_str = serde_json::to_string(&BlueprintStatus::Locked)?;
        let mat_str = serde_json::to_string(&BlueprintStatus::Materialized)?;
        let files_json = serde_json::to_string(applied_files)?;
        let updated = tx.execute(
            "UPDATE blueprints
             SET status = ?1, applied_files_json = ?2, updated_at_utc = ?3
             WHERE id = ?4 AND status = ?5",
            params![mat_str, files_json, now, blueprint_id, locked_str],
        )?;
        if updated == 0 {
            return Err(HubError::Core(CoreError::InvalidConfig(format!(
                "blueprint '{blueprint_id}' is no longer locked and cannot be materialized"
            ))));
        }
        for link in links {
            let deps_json = serde_json::to_string(&link.depends_on_brief_ids)?;
            tx.execute(
                "INSERT INTO blueprint_brief_links
                     (blueprint_id, brief_id, ticket_key, wave, depends_on_brief_ids_json)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![
                    blueprint_id,
                    link.brief_id,
                    link.ticket_key,
                    i64::from(link.wave),
                    deps_json
                ],
            )?;
        }
        tx.commit()?;
        self.get_blueprint(blueprint_id)
    }

    pub fn list_blueprint_brief_links(
        &self,
        blueprint_id: Option<&str>,
    ) -> Result<Vec<BlueprintBriefLink>, HubError> {
        load_blueprint_links(&self.conn, blueprint_id)
    }

    pub fn dismiss_blueprint(&self, blueprint_id: &str) -> Result<BlueprintRecord, HubError> {
        let tx = self.conn.unchecked_transaction()?;
        let current = fetch_blueprint_status(&tx, blueprint_id)?;
        if !can_dismiss_blueprint(current) {
            return Err(HubError::Core(CoreError::InvalidConfig(format!(
                "blueprint '{blueprint_id}' cannot be dismissed in status {current:?}"
            ))));
        }
        if current == BlueprintStatus::Dismissed {
            drop(tx);
            return self.get_blueprint(blueprint_id);
        }
        let from_str = serde_json::to_string(&current)?;
        let to_str = serde_json::to_string(&BlueprintStatus::Dismissed)?;
        let now = Utc::now().to_rfc3339();
        let updated = tx.execute(
            "UPDATE blueprints SET status = ?1, updated_at_utc = ?2 WHERE id = ?3 AND status = ?4",
            params![to_str, now, blueprint_id, from_str],
        )?;
        if updated == 0 {
            return Err(HubError::Core(CoreError::InvalidConfig(format!(
                "blueprint '{blueprint_id}' status changed concurrently during dismissal"
            ))));
        }
        tx.commit()?;
        self.get_blueprint(blueprint_id)
    }
}

fn fetch_blueprint_status(
    conn: &Connection,
    blueprint_id: &str,
) -> Result<BlueprintStatus, HubError> {
    let raw: String = conn
        .query_row(
            "SELECT status FROM blueprints WHERE id = ?1",
            params![blueprint_id],
            |r| r.get(0),
        )
        .optional()?
        .ok_or_else(|| HubError::BlueprintNotFound(blueprint_id.to_owned()))?;
    Ok(serde_json::from_str(&raw)?)
}

fn map_blueprint_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<BlueprintRow> {
    Ok((
        r.get::<_, String>(0)?,
        r.get::<_, String>(1)?,
        r.get::<_, String>(2)?,
        r.get::<_, i64>(3)?,
        r.get::<_, String>(4)?,
        r.get::<_, String>(5)?,
        r.get::<_, String>(6)?,
    ))
}

fn load_blueprint_from_conn(
    conn: &Connection,
    blueprint_id: &str,
) -> Result<BlueprintRecord, HubError> {
    let row = conn
        .query_row(
            "SELECT id, spec_json, status, revision, applied_files_json, created_at_utc, updated_at_utc
             FROM blueprints WHERE id = ?1",
            params![blueprint_id],
            map_blueprint_row,
        )
        .optional()?
        .ok_or_else(|| HubError::BlueprintNotFound(blueprint_id.to_owned()))?;
    hydrate_blueprint_row(conn, row)
}

fn hydrate_blueprint_row(
    conn: &Connection,
    row: BlueprintRow,
) -> Result<BlueprintRecord, HubError> {
    let (
        id,
        spec_json,
        status_str,
        revision_i64,
        applied_files_json,
        created_at_utc,
        updated_at_utc,
    ) = row;
    let spec: BlueprintSpec = serde_json::from_str(&spec_json)?;
    let status: BlueprintStatus = serde_json::from_str(&status_str)?;
    let applied_files: Vec<String> = serde_json::from_str(&applied_files_json)?;
    let revision = u32::try_from(revision_i64).unwrap_or(1);
    let challenges = load_blueprint_challenges(conn, &id)?;
    let materialized_links = load_blueprint_links(conn, Some(&id))?;
    Ok(BlueprintRecord {
        id,
        spec,
        status,
        revision,
        challenges,
        materialized_links,
        applied_files,
        created_at_utc,
        updated_at_utc,
    })
}

fn load_blueprint_challenges(
    conn: &Connection,
    blueprint_id: &str,
) -> Result<Vec<BlueprintChallengeRound>, HubError> {
    let mut stmt = conn.prepare(
        "SELECT round, model, verdict, summary, findings_json, created_at_utc
         FROM blueprint_challenges
         WHERE blueprint_id = ?1
         ORDER BY round ASC",
    )?;
    let rows = stmt.query_map(params![blueprint_id], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, String>(3)?,
            r.get::<_, String>(4)?,
            r.get::<_, String>(5)?,
        ))
    })?;
    let mut out = Vec::new();
    for row in rows {
        let (round_i64, model, verdict_str, summary, findings_json, created_at_utc) = row?;
        out.push(BlueprintChallengeRound {
            round: u32::try_from(round_i64).unwrap_or(1),
            model,
            verdict: serde_json::from_str(&verdict_str)?,
            summary,
            findings: serde_json::from_str(&findings_json)?,
            created_at_utc,
        });
    }
    Ok(out)
}

fn load_blueprint_links(
    conn: &Connection,
    blueprint_id: Option<&str>,
) -> Result<Vec<BlueprintBriefLink>, HubError> {
    type LinkRow = (String, String, String, i64, String);
    let raw_rows: Vec<LinkRow> = if let Some(bp_id) = blueprint_id {
        let mut stmt = conn.prepare(
            "SELECT blueprint_id, brief_id, ticket_key, wave, depends_on_brief_ids_json
             FROM blueprint_brief_links
             WHERE blueprint_id = ?1
             ORDER BY wave ASC, rowid ASC",
        )?;
        stmt.query_map(params![bp_id], map_link_row)?
            .collect::<Result<Vec<_>, _>>()?
    } else {
        let mut stmt = conn.prepare(
            "SELECT blueprint_id, brief_id, ticket_key, wave, depends_on_brief_ids_json
             FROM blueprint_brief_links
             ORDER BY blueprint_id ASC, wave ASC, rowid ASC",
        )?;
        stmt.query_map([], map_link_row)?
            .collect::<Result<Vec<_>, _>>()?
    };

    let mut out = Vec::with_capacity(raw_rows.len());
    for (bp_id, brief_id, ticket_key, wave_i64, deps_json) in raw_rows {
        out.push(BlueprintBriefLink {
            blueprint_id: bp_id,
            brief_id,
            ticket_key,
            wave: u32::try_from(wave_i64).unwrap_or(1),
            depends_on_brief_ids: serde_json::from_str(&deps_json)?,
        });
    }
    Ok(out)
}

fn map_link_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<(String, String, String, i64, String)> {
    Ok((
        r.get::<_, String>(0)?,
        r.get::<_, String>(1)?,
        r.get::<_, String>(2)?,
        r.get::<_, i64>(3)?,
        r.get::<_, String>(4)?,
    ))
}
