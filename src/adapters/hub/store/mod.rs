mod blueprints;
mod cards;
mod escalations;
mod integrations;
mod mechanic;
mod pr_babysit;
mod runs;

use std::collections::HashMap;
use std::fs;
use std::path::Path;

use chrono::Utc;
use rusqlite::{Connection, OptionalExtension, params};

use crate::adapters::hub::types::{
    ChatAttachment, ChatMessage, HubError, StoredAttachment, attachment_url,
};
use crate::core::advisor::derive_repo_id;

pub(super) use runs::merge_discovered_disk_runs;

/// Persistent SQLite backing store for a single repository's Advisor (`<repo>/.swarm/advisor.db`).
pub struct AdvisorStore {
    conn: Connection,
    repo_id: String,
}

impl std::fmt::Debug for AdvisorStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AdvisorStore")
            .field("repo_id", &self.repo_id)
            .finish_non_exhaustive()
    }
}

impl AdvisorStore {
    pub fn open(repo_root: &Path) -> Result<Self, HubError> {
        let swarm_dir = repo_root.join(".swarm");
        fs::create_dir_all(&swarm_dir)?;
        let canonical_root = crate::adapters::platform::canonicalize(repo_root)
            .unwrap_or_else(|_| repo_root.to_path_buf());
        let repo_id = derive_repo_id(&canonical_root.to_string_lossy());
        let db_path = swarm_dir.join("advisor.db");
        let conn = Connection::open(db_path)?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        init_advisor_schema(&conn)?;
        let now = Utc::now().to_rfc3339();
        conn.execute(
            "INSERT OR IGNORE INTO advisor_state (id, session_id, model, updated_at_utc)
             VALUES (1, NULL, 'neon', ?1)",
            params![now],
        )?;
        Ok(Self { conn, repo_id })
    }

    pub fn get_session_id(&self) -> Result<Option<String>, HubError> {
        let sid: Option<Option<String>> = self
            .conn
            .query_row(
                "SELECT session_id FROM advisor_state WHERE id = 1",
                [],
                |row| row.get(0),
            )
            .optional()?;
        Ok(sid.flatten())
    }

    pub fn set_session_id(&self, session_id: Option<&str>) -> Result<(), HubError> {
        let now = Utc::now().to_rfc3339();
        self.conn.execute(
            "UPDATE advisor_state SET session_id = ?1, updated_at_utc = ?2 WHERE id = 1",
            params![session_id, now],
        )?;
        Ok(())
    }

    pub fn append_message(
        &self,
        role: &str,
        content: &str,
        card_type: Option<&str>,
        card_id: Option<&str>,
    ) -> Result<ChatMessage, HubError> {
        self.append_message_with_attachments(role, content, card_type, card_id, &[])
    }

    pub fn append_message_with_attachments(
        &self,
        role: &str,
        content: &str,
        card_type: Option<&str>,
        card_id: Option<&str>,
        attachments: &[StoredAttachment],
    ) -> Result<ChatMessage, HubError> {
        let now = Utc::now().to_rfc3339();
        let tx = self.conn.unchecked_transaction()?;
        tx.execute(
            "INSERT INTO chat_messages (role, content, card_type, card_id, created_at_utc)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![role, content, card_type, card_id, now],
        )?;
        let id = tx.last_insert_rowid();
        let mut out_attachments = Vec::with_capacity(attachments.len());
        for att in attachments {
            let size_i64 = i64::try_from(att.size_bytes).unwrap_or(i64::MAX);
            tx.execute(
                "INSERT INTO chat_attachments
                     (id, message_id, filename, mime_type, size_bytes, storage_rel_path, created_at_utc)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![
                    att.id,
                    id,
                    att.filename,
                    att.mime_type,
                    size_i64,
                    att.storage_rel_path,
                    now,
                ],
            )?;
            out_attachments.push(ChatAttachment {
                id: att.id.clone(),
                filename: att.filename.clone(),
                mime_type: att.mime_type.clone(),
                size_bytes: att.size_bytes,
                url: attachment_url(&self.repo_id, &att.id),
            });
        }
        tx.commit()?;
        Ok(ChatMessage {
            id,
            role: role.to_owned(),
            content: content.to_owned(),
            card_type: card_type.map(ToOwned::to_owned),
            card_id: card_id.map(ToOwned::to_owned),
            attachments: out_attachments,
            created_at_utc: now,
        })
    }

    pub fn get_attachment(
        &self,
        attachment_id: &str,
    ) -> Result<Option<StoredAttachment>, HubError> {
        let row = self
            .conn
            .query_row(
                "SELECT id, filename, mime_type, size_bytes, storage_rel_path
                 FROM chat_attachments
                 WHERE id = ?1",
                params![attachment_id],
                |r| {
                    let size_i64: i64 = r.get(3)?;
                    Ok(StoredAttachment {
                        id: r.get(0)?,
                        filename: r.get(1)?,
                        mime_type: r.get(2)?,
                        size_bytes: usize::try_from(size_i64).unwrap_or(0),
                        storage_rel_path: r.get(4)?,
                    })
                },
            )
            .optional()?;
        Ok(row)
    }

    pub fn list_messages(&self, limit: usize) -> Result<Vec<ChatMessage>, HubError> {
        let cap = i64::try_from(limit.max(1)).unwrap_or(200);
        let mut stmt = self.conn.prepare(
            "SELECT id, role, content, card_type, card_id, created_at_utc
             FROM (
                 SELECT id, role, content, card_type, card_id, created_at_utc
                 FROM chat_messages
                 ORDER BY id DESC
                 LIMIT ?1
             )
             ORDER BY id ASC",
        )?;
        let rows = stmt.query_map(params![cap], |row| {
            Ok(ChatMessage {
                id: row.get(0)?,
                role: row.get(1)?,
                content: row.get(2)?,
                card_type: row.get(3)?,
                card_id: row.get(4)?,
                attachments: Vec::new(),
                created_at_utc: row.get(5)?,
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        if let (Some(first), Some(last)) = (out.first(), out.last()) {
            let mut att_stmt = self.conn.prepare(
                "SELECT id, message_id, filename, mime_type, size_bytes
                 FROM chat_attachments
                 WHERE message_id >= ?1 AND message_id <= ?2
                 ORDER BY rowid ASC",
            )?;
            let att_rows = att_stmt.query_map(params![first.id, last.id], |row| {
                let id: String = row.get(0)?;
                let message_id: i64 = row.get(1)?;
                let filename: String = row.get(2)?;
                let mime_type: String = row.get(3)?;
                let size_i64: i64 = row.get(4)?;
                Ok((
                    message_id,
                    ChatAttachment {
                        url: attachment_url(&self.repo_id, &id),
                        id,
                        filename,
                        mime_type,
                        size_bytes: usize::try_from(size_i64).unwrap_or(0),
                    },
                ))
            })?;
            let mut by_msg: HashMap<i64, Vec<ChatAttachment>> = HashMap::new();
            for row in att_rows {
                let (message_id, att) = row?;
                by_msg.entry(message_id).or_default().push(att);
            }
            for msg in &mut out {
                if let Some(atts) = by_msg.remove(&msg.id) {
                    msg.attachments = atts;
                }
            }
        }
        Ok(out)
    }
}

const ADVISOR_SCHEMA_SQL: &str = "CREATE TABLE IF NOT EXISTS advisor_state (
             id INTEGER PRIMARY KEY CHECK (id = 1),
             session_id TEXT,
             model TEXT NOT NULL DEFAULT 'neon',
             updated_at_utc TEXT NOT NULL
         );
         CREATE TABLE IF NOT EXISTS chat_messages (
             id INTEGER PRIMARY KEY AUTOINCREMENT,
             role TEXT NOT NULL,
             content TEXT NOT NULL,
             card_type TEXT,
             card_id TEXT,
             created_at_utc TEXT NOT NULL
         );
         CREATE TABLE IF NOT EXISTS chat_attachments (
             id TEXT PRIMARY KEY,
             message_id INTEGER NOT NULL,
             filename TEXT NOT NULL,
             mime_type TEXT NOT NULL,
             size_bytes INTEGER NOT NULL,
             storage_rel_path TEXT NOT NULL,
             created_at_utc TEXT NOT NULL
         );
         CREATE INDEX IF NOT EXISTS idx_chat_attachments_message_id
             ON chat_attachments(message_id);
         CREATE TABLE IF NOT EXISTS interview_cards (
             id TEXT PRIMARY KEY,
             title TEXT NOT NULL,
             questions_json TEXT NOT NULL,
             status TEXT NOT NULL,
             answers_json TEXT NOT NULL DEFAULT '[]',
             created_at_utc TEXT NOT NULL
         );
         CREATE TABLE IF NOT EXISTS brief_proposals (
             id TEXT PRIMARY KEY,
             title TEXT NOT NULL,
             goal TEXT NOT NULL,
             locked_decisions_json TEXT NOT NULL DEFAULT '[]',
             proof_tier TEXT NOT NULL,
             status TEXT NOT NULL,
             launched_run_id TEXT,
             created_at_utc TEXT NOT NULL
         );
         CREATE TABLE IF NOT EXISTS run_records (
             run_id TEXT PRIMARY KEY,
             title TEXT NOT NULL,
             goal TEXT NOT NULL,
             run_dir TEXT NOT NULL,
             proof_tier TEXT NOT NULL,
             status TEXT NOT NULL,
             started_at_utc TEXT NOT NULL,
             finished_at_utc TEXT,
             summary TEXT NOT NULL DEFAULT ''
         );
         CREATE TABLE IF NOT EXISTS swarm_escalations (
             id TEXT PRIMARY KEY,
             run_id TEXT NOT NULL,
             channel TEXT NOT NULL,
             category TEXT NOT NULL,
             coordinator_summary TEXT NOT NULL,
             coordinator_details TEXT,
             status TEXT NOT NULL,
             user_title TEXT,
             user_summary TEXT,
             options_json TEXT NOT NULL DEFAULT '[]',
             resolution TEXT,
             resolved_by TEXT,
             created_at_utc TEXT NOT NULL,
             updated_at_utc TEXT NOT NULL
         );
         CREATE INDEX IF NOT EXISTS idx_swarm_escalations_status
             ON swarm_escalations(status);
         CREATE TABLE IF NOT EXISTS mechanic_runs (
             id TEXT PRIMARY KEY,
             title TEXT NOT NULL,
             instructions TEXT NOT NULL,
             status TEXT NOT NULL,
             base_sha TEXT NOT NULL,
             merged_sha TEXT,
             revert_sha TEXT,
             files_json TEXT NOT NULL DEFAULT '[]',
             added_lines INTEGER NOT NULL DEFAULT 0,
             removed_lines INTEGER NOT NULL DEFAULT 0,
             check_passed INTEGER NOT NULL DEFAULT 0,
             summary TEXT NOT NULL DEFAULT '',
             error TEXT,
             created_at_utc TEXT NOT NULL,
             finished_at_utc TEXT
         );";

fn init_advisor_schema(conn: &Connection) -> Result<(), HubError> {
    conn.execute_batch(ADVISOR_SCHEMA_SQL)?;
    ensure_column_exists(
        conn,
        "brief_proposals",
        "workflow_mode",
        "TEXT NOT NULL DEFAULT '\"standard\"'",
    )?;
    ensure_column_exists(
        conn,
        "brief_proposals",
        "benchmark_required",
        "INTEGER NOT NULL DEFAULT 0",
    )?;
    ensure_column_exists(
        conn,
        "run_records",
        "workflow_mode",
        "TEXT NOT NULL DEFAULT '\"standard\"'",
    )?;
    ensure_column_exists(conn, "swarm_escalations", "design_check_json", "TEXT")?;
    // One card per design check: a run's board post never gets two.
    conn.execute_batch(
        "CREATE UNIQUE INDEX IF NOT EXISTS idx_swarm_escalations_design_check
             ON swarm_escalations(run_id, json_extract(design_check_json, '$.post_seq'))
             WHERE design_check_json IS NOT NULL;",
    )?;
    integrations::init_integrations_schema(conn)?;
    pr_babysit::init_pr_babysit_schema(conn)?;
    blueprints::init_blueprints_schema(conn)?;
    Ok(())
}

fn ensure_column_exists(
    conn: &Connection,
    table: &str,
    col: &str,
    col_def: &str,
) -> Result<(), HubError> {
    let mut stmt = conn.prepare(&format!("PRAGMA table_info({table})"))?;
    let cols: Vec<String> = stmt
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<Result<Vec<_>, _>>()?;
    if !cols.iter().any(|c| c == col) {
        conn.execute(
            &format!("ALTER TABLE {table} ADD COLUMN {col} {col_def}"),
            [],
        )?;
    }
    Ok(())
}
