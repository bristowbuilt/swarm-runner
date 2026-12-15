use std::fs;
use std::path::Path;

use chrono::Utc;
use rusqlite::{Connection, OptionalExtension, params};
use thiserror::Error;
use uuid::Uuid;

use crate::core::board::{BoardPost, MemberRecord};
use crate::core::error::CoreError;
use crate::core::jev::JevDecisionReceipt;
use crate::core::mentions::parse_post_signals;
use crate::core::pdd::PddSpec;
use crate::core::types::{
    ChannelName, MemberName, MemberState, ProofTier, RoleId, Seq, WakeMode, WorkspaceMode,
};

#[derive(Debug, Error)]
pub enum StoreError {
    #[error("SQLite error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("JSON serialization error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("domain error: {0}")]
    Core(#[from] CoreError),
}

#[derive(Debug, Clone)]
pub struct ChannelInfo {
    pub name: ChannelName,
    pub topic: String,
    pub creator: MemberName,
    pub archived: bool,
}

/// Persistent SQLite WAL store for a single swarm run (`run.db`).
#[derive(Debug)]
pub struct BoardStore {
    conn: Connection,
}

impl BoardStore {
    pub fn open(db_path: &Path) -> Result<Self, StoreError> {
        if let Some(parent) = db_path.parent() {
            fs::create_dir_all(parent)?;
        }
        let conn = Connection::open(db_path)?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        let store = Self { conn };
        store.init_schema()?;
        Ok(store)
    }

    pub fn open_in_memory() -> Result<Self, StoreError> {
        let conn = Connection::open_in_memory()?;
        let store = Self { conn };
        store.init_schema()?;
        Ok(store)
    }

    fn init_schema(&self) -> Result<(), StoreError> {
        self.conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS meta (
                key TEXT PRIMARY KEY,
                value TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS channels (
                name TEXT PRIMARY KEY,
                topic TEXT NOT NULL,
                creator TEXT NOT NULL,
                archived INTEGER NOT NULL DEFAULT 0
            );
            CREATE TABLE IF NOT EXISTS messages (
                seq INTEGER PRIMARY KEY AUTOINCREMENT,
                timestamp_utc TEXT NOT NULL,
                channel TEXT NOT NULL,
                sender TEXT NOT NULL,
                text TEXT NOT NULL,
                signals_json TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS members (
                name TEXT PRIMARY KEY,
                role TEXT NOT NULL,
                parent TEXT,
                model TEXT NOT NULL,
                workspace_mode TEXT NOT NULL,
                workspace_path TEXT NOT NULL,
                channels_json TEXT NOT NULL,
                state TEXT NOT NULL,
                wake_mode TEXT NOT NULL,
                wait_since INTEGER NOT NULL DEFAULT 0,
                last_read_seq INTEGER NOT NULL DEFAULT 0,
                last_post_seq INTEGER NOT NULL DEFAULT 0,
                last_error TEXT,
                auth_token TEXT NOT NULL UNIQUE,
                owned_paths_json TEXT NOT NULL DEFAULT '[]'
            );
            CREATE TABLE IF NOT EXISTS pdd_specs (
                spec_id TEXT PRIMARY KEY,
                spec_json TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS jev_receipts (
                seq INTEGER PRIMARY KEY AUTOINCREMENT,
                receipt_id TEXT NOT NULL,
                phase TEXT NOT NULL,
                receipt_json TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS council_rounds (
                round_id TEXT PRIMARY KEY,
                head_sha TEXT NOT NULL,
                fix_round INTEGER NOT NULL,
                hard_gates_passed INTEGER NOT NULL,
                status TEXT NOT NULL,
                created_at_utc TEXT NOT NULL,
                summary_json TEXT NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_council_rounds_order
                ON council_rounds (fix_round ASC, created_at_utc ASC, round_id ASC);
            CREATE TABLE IF NOT EXISTS council_judges (
                seq INTEGER PRIMARY KEY AUTOINCREMENT,
                round_id TEXT NOT NULL,
                stage TEXT NOT NULL,
                head_sha TEXT NOT NULL,
                judge_id TEXT NOT NULL,
                payload_json TEXT NOT NULL,
                recorded_at_utc TEXT NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_council_judges_round
                ON council_judges (round_id, seq ASC);
            CREATE INDEX IF NOT EXISTS idx_council_judges_lookup
                ON council_judges (round_id, stage, head_sha, judge_id);
            CREATE TABLE IF NOT EXISTS council_triage (
                seq INTEGER PRIMARY KEY AUTOINCREMENT,
                round_id TEXT NOT NULL,
                head_sha TEXT NOT NULL,
                finding_id TEXT NOT NULL,
                judge_id TEXT NOT NULL,
                disposition TEXT NOT NULL,
                entry_json TEXT NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_council_triage_round
                ON council_triage (round_id, seq ASC);",
        )?;

        self.ensure_members_owned_paths_column()?;

        self.conn.execute(
            "INSERT OR IGNORE INTO channels (name, topic, creator, archived) VALUES (?1, ?2, ?3, 0)",
            params!["main", "Cross-area decisions and final deliverables", "coordinator"],
        )?;
        Ok(())
    }

    fn ensure_members_owned_paths_column(&self) -> Result<(), StoreError> {
        let mut stmt = self.conn.prepare("PRAGMA table_info(members)")?;
        let cols: Vec<String> = stmt
            .query_map([], |row| row.get::<_, String>(1))?
            .collect::<Result<Vec<_>, _>>()?;
        if !cols.iter().any(|c| c == "owned_paths_json") {
            self.conn.execute(
                "ALTER TABLE members ADD COLUMN owned_paths_json TEXT NOT NULL DEFAULT '[]'",
                [],
            )?;
        }
        Ok(())
    }

    /// Runs `f` as one SQLite transaction: every write in it lands, or none does.
    pub fn atomically<T, E: From<StoreError>>(
        &self,
        f: impl FnOnce(&Self) -> Result<T, E>,
    ) -> Result<T, E> {
        let tx = self
            .conn
            .unchecked_transaction()
            .map_err(StoreError::from)?;
        let out = f(self)?;
        tx.commit().map_err(StoreError::from)?;
        Ok(out)
    }

    pub fn set_meta(&self, key: &str, value: &str) -> Result<(), StoreError> {
        self.conn.execute(
            "INSERT INTO meta (key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![key, value],
        )?;
        Ok(())
    }

    pub fn get_meta(&self, key: &str) -> Result<Option<String>, StoreError> {
        let val = self
            .conn
            .query_row(
                "SELECT value FROM meta WHERE key = ?1",
                params![key],
                |row| row.get::<_, String>(0),
            )
            .optional()?;
        Ok(val)
    }

    pub fn delete_meta(&self, key: &str) -> Result<(), StoreError> {
        self.conn
            .execute("DELETE FROM meta WHERE key = ?1", params![key])?;
        Ok(())
    }

    pub fn set_proof_tier(&self, tier: ProofTier) -> Result<(), StoreError> {
        let json = serde_json::to_string(&tier)?;
        self.set_meta("proof_tier", &json)
    }

    pub fn get_proof_tier(&self) -> Result<ProofTier, StoreError> {
        match self.get_meta("proof_tier")? {
            Some(raw) => Ok(serde_json::from_str(&raw)?),
            None => Ok(ProofTier::Standard),
        }
    }

    pub fn create_channel(
        &self,
        name: &ChannelName,
        topic: &str,
        creator: &MemberName,
    ) -> Result<(), StoreError> {
        self.conn.execute(
            "INSERT OR IGNORE INTO channels (name, topic, creator, archived) VALUES (?1, ?2, ?3, 0)",
            params![name.as_str(), topic, creator.as_str()],
        )?;
        Ok(())
    }

    pub fn archive_channel(&self, name: &ChannelName) -> Result<(), StoreError> {
        self.conn.execute(
            "UPDATE channels SET archived = 1 WHERE name = ?1",
            params![name.as_str()],
        )?;
        Ok(())
    }

    pub fn list_channels(&self) -> Result<Vec<ChannelInfo>, StoreError> {
        let mut stmt = self
            .conn
            .prepare("SELECT name, topic, creator, archived FROM channels ORDER BY name ASC")?;
        let rows = stmt.query_map([], |row| {
            let name_s: String = row.get(0)?;
            let topic: String = row.get(1)?;
            let creator_s: String = row.get(2)?;
            let archived: i64 = row.get(3)?;
            Ok((name_s, topic, creator_s, archived != 0))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (name_s, topic, creator_s, archived) = row?;
            out.push(ChannelInfo {
                name: ChannelName::parse(&name_s)?,
                topic,
                creator: MemberName::parse_any(&creator_s)?,
                archived,
            });
        }
        Ok(out)
    }

    pub fn is_channel_archived(&self, name: &ChannelName) -> Result<bool, StoreError> {
        let archived = self
            .conn
            .query_row(
                "SELECT archived FROM channels WHERE name = ?1",
                params![name.as_str()],
                |row| row.get::<_, i64>(0),
            )
            .optional()?;
        Ok(archived == Some(1))
    }

    /// Insert a new member and return its scoped bearer token for MCP identity binding.
    pub fn insert_member(&self, member: &MemberRecord) -> Result<String, StoreError> {
        if self.get_member(&member.name)?.is_some() {
            return Err(StoreError::Core(CoreError::MemberAlreadyExists {
                name: member.name.clone(),
            }));
        }
        let token = Uuid::new_v4().to_string();
        let channels_json = serde_json::to_string(&member.channels)?;
        let role_json = serde_json::to_string(&member.role)?;
        let ws_json = serde_json::to_string(&member.workspace_mode)?;
        let state_json = serde_json::to_string(&member.state)?;
        let wake_json = serde_json::to_string(&member.wake_mode)?;
        let owned_paths_json = serde_json::to_string(&member.owned_paths)?;

        self.conn.execute(
            "INSERT INTO members (
                name, role, parent, model, workspace_mode, workspace_path,
                channels_json, state, wake_mode, wait_since, last_read_seq,
                last_post_seq, last_error, auth_token, owned_paths_json
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)",
            params![
                member.name.as_str(),
                role_json,
                member.parent.as_ref().map(MemberName::as_str),
                &member.model,
                ws_json,
                &member.workspace_path,
                channels_json,
                state_json,
                wake_json,
                i64::try_from(member.wait_since.as_u64()).unwrap_or(0),
                i64::try_from(member.last_read_seq.as_u64()).unwrap_or(0),
                i64::try_from(member.last_post_seq.as_u64()).unwrap_or(0),
                &member.last_error,
                &token,
                owned_paths_json,
            ],
        )?;
        Ok(token)
    }

    pub fn update_member(&self, member: &MemberRecord) -> Result<(), StoreError> {
        let channels_json = serde_json::to_string(&member.channels)?;
        let state_json = serde_json::to_string(&member.state)?;
        let wake_json = serde_json::to_string(&member.wake_mode)?;
        let owned_paths_json = serde_json::to_string(&member.owned_paths)?;
        self.conn.execute(
            "UPDATE members SET
                model = ?2,
                workspace_path = ?3,
                channels_json = ?4,
                state = ?5,
                wake_mode = ?6,
                wait_since = ?7,
                last_read_seq = ?8,
                last_post_seq = ?9,
                last_error = ?10,
                owned_paths_json = ?11
             WHERE name = ?1",
            params![
                member.name.as_str(),
                &member.model,
                &member.workspace_path,
                channels_json,
                state_json,
                wake_json,
                i64::try_from(member.wait_since.as_u64()).unwrap_or(0),
                i64::try_from(member.last_read_seq.as_u64()).unwrap_or(0),
                i64::try_from(member.last_post_seq.as_u64()).unwrap_or(0),
                &member.last_error,
                owned_paths_json,
            ],
        )?;
        Ok(())
    }

    pub fn get_member(&self, name: &MemberName) -> Result<Option<MemberRecord>, StoreError> {
        let row = self
            .conn
            .query_row(
                "SELECT name, role, parent, model, workspace_mode, workspace_path,
                        channels_json, state, wake_mode, wait_since, last_read_seq,
                        last_post_seq, last_error, owned_paths_json
                 FROM members WHERE name = ?1",
                params![name.as_str()],
                Self::decode_member_row,
            )
            .optional()?;
        match row {
            Some(parsed) => Ok(Some(parsed?)),
            None => Ok(None),
        }
    }

    pub fn resolve_member_by_token(&self, token: &str) -> Result<Option<MemberRecord>, StoreError> {
        let row = self
            .conn
            .query_row(
                "SELECT name, role, parent, model, workspace_mode, workspace_path,
                        channels_json, state, wake_mode, wait_since, last_read_seq,
                        last_post_seq, last_error, owned_paths_json
                 FROM members WHERE auth_token = ?1",
                params![token],
                Self::decode_member_row,
            )
            .optional()?;
        match row {
            Some(parsed) => Ok(Some(parsed?)),
            None => Ok(None),
        }
    }

    pub fn list_members(&self) -> Result<Vec<MemberRecord>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT name, role, parent, model, workspace_mode, workspace_path,
                    channels_json, state, wake_mode, wait_since, last_read_seq,
                    last_post_seq, last_error, owned_paths_json
             FROM members ORDER BY name ASC",
        )?;
        let rows = stmt.query_map([], Self::decode_member_row)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row??);
        }
        Ok(out)
    }

    pub fn get_member_auth_token(&self, name: &MemberName) -> Result<Option<String>, StoreError> {
        let tok = self
            .conn
            .query_row(
                "SELECT auth_token FROM members WHERE name = ?1",
                params![name.as_str()],
                |row| row.get::<_, String>(0),
            )
            .optional()?;
        Ok(tok)
    }

    pub fn list_members_with_tokens(&self) -> Result<Vec<(MemberRecord, String)>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT name, role, parent, model, workspace_mode, workspace_path,
                    channels_json, state, wake_mode, wait_since, last_read_seq,
                    last_post_seq, last_error, owned_paths_json, auth_token
             FROM members ORDER BY name ASC",
        )?;
        let rows = stmt.query_map([], |row| {
            let member = Self::decode_member_row(row)?;
            let token: String = row.get(14)?;
            Ok(member.map(|m| (m, token)))
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row??);
        }
        Ok(out)
    }

    pub fn latest_seq(&self) -> Result<Seq, StoreError> {
        let raw: Option<i64> = self
            .conn
            .query_row("SELECT MAX(seq) FROM messages", [], |row| row.get(0))?;
        Ok(Seq(raw.and_then(|v| u64::try_from(v).ok()).unwrap_or(0)))
    }

    fn decode_member_row(
        row: &rusqlite::Row<'_>,
    ) -> rusqlite::Result<Result<MemberRecord, StoreError>> {
        let name_s: String = row.get(0)?;
        let role_json: String = row.get(1)?;
        let parent_s: Option<String> = row.get(2)?;
        let model: String = row.get(3)?;
        let ws_json: String = row.get(4)?;
        let workspace_path: String = row.get(5)?;
        let channels_json: String = row.get(6)?;
        let state_json: String = row.get(7)?;
        let wake_json: String = row.get(8)?;
        let wait_since: i64 = row.get(9)?;
        let last_read_seq: i64 = row.get(10)?;
        let last_post_seq: i64 = row.get(11)?;
        let last_error: Option<String> = row.get(12)?;
        let owned_paths_json: String = row.get(13)?;

        Ok((|| -> Result<MemberRecord, StoreError> {
            let name = MemberName::parse_any(&name_s)?;
            let role: RoleId = serde_json::from_str(&role_json)?;
            let parent = match parent_s {
                Some(p) => Some(MemberName::parse_any(&p)?),
                None => None,
            };
            let workspace_mode: WorkspaceMode = serde_json::from_str(&ws_json)?;
            let channels: Vec<ChannelName> = serde_json::from_str(&channels_json)?;
            let state: MemberState = serde_json::from_str(&state_json)?;
            let wake_mode: WakeMode = serde_json::from_str(&wake_json)?;
            let owned_paths: Vec<String> = serde_json::from_str(&owned_paths_json)?;
            Ok(MemberRecord {
                name,
                role,
                parent,
                model,
                workspace_mode,
                workspace_path,
                channels,
                state,
                wake_mode,
                wait_since: Seq(u64::try_from(wait_since).unwrap_or(0)),
                last_read_seq: Seq(u64::try_from(last_read_seq).unwrap_or(0)),
                last_post_seq: Seq(u64::try_from(last_post_seq).unwrap_or(0)),
                last_error,
                owned_paths,
            })
        })())
    }

    pub fn append_post(
        &self,
        channel: &ChannelName,
        sender: &MemberName,
        text: &str,
    ) -> Result<BoardPost, StoreError> {
        if self.is_channel_archived(channel)? {
            return Err(StoreError::Core(CoreError::ChannelArchived {
                name: channel.clone(),
            }));
        }
        let timestamp_utc = Utc::now().to_rfc3339();
        let signals = parse_post_signals(text);
        let signals_json = serde_json::to_string(&signals)?;

        self.conn.execute(
            "INSERT INTO messages (timestamp_utc, channel, sender, text, signals_json)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                &timestamp_utc,
                channel.as_str(),
                sender.as_str(),
                text,
                &signals_json,
            ],
        )?;
        let seq = Seq(u64::try_from(self.conn.last_insert_rowid()).unwrap_or(0));

        self.conn.execute(
            "UPDATE members SET last_post_seq = ?2 WHERE name = ?1",
            params![sender.as_str(), i64::try_from(seq.as_u64()).unwrap_or(0)],
        )?;

        Ok(BoardPost {
            seq,
            timestamp_utc,
            channel: channel.clone(),
            sender: sender.clone(),
            text: text.to_owned(),
            signals,
        })
    }

    pub fn read_posts(
        &self,
        since: Seq,
        channel: Option<&str>,
        limit: usize,
    ) -> Result<Vec<BoardPost>, StoreError> {
        let since_i64 = i64::try_from(since.as_u64()).unwrap_or(0);
        let limit_i64 = i64::try_from(limit.min(500)).unwrap_or(200);

        let mut out = Vec::new();
        match channel {
            Some(ch) if ch != "*" => {
                let mut stmt = self.conn.prepare(
                    "SELECT seq, timestamp_utc, channel, sender, text, signals_json
                     FROM messages
                     WHERE seq > ?1 AND channel = ?2
                     ORDER BY seq ASC LIMIT ?3",
                )?;
                let rows =
                    stmt.query_map(params![since_i64, ch, limit_i64], Self::decode_post_row)?;
                for row in rows {
                    out.push(row??);
                }
            }
            _ => {
                let mut stmt = self.conn.prepare(
                    "SELECT seq, timestamp_utc, channel, sender, text, signals_json
                     FROM messages
                     WHERE seq > ?1
                     ORDER BY seq ASC LIMIT ?2",
                )?;
                let rows = stmt.query_map(params![since_i64, limit_i64], Self::decode_post_row)?;
                for row in rows {
                    out.push(row??);
                }
            }
        }
        Ok(out)
    }

    pub fn head_seq(&self) -> Result<Seq, StoreError> {
        let max_seq: Option<i64> =
            self.conn
                .query_row("SELECT MAX(seq) FROM messages", [], |row| row.get(0))?;
        Ok(Seq(max_seq
            .and_then(|v| u64::try_from(v).ok())
            .unwrap_or(0)))
    }

    fn decode_post_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Result<BoardPost, StoreError>> {
        let seq_i64: i64 = row.get(0)?;
        let timestamp_utc: String = row.get(1)?;
        let channel_s: String = row.get(2)?;
        let sender_s: String = row.get(3)?;
        let text: String = row.get(4)?;
        let signals_json: String = row.get(5)?;

        Ok((|| -> Result<BoardPost, StoreError> {
            Ok(BoardPost {
                seq: Seq(u64::try_from(seq_i64).unwrap_or(0)),
                timestamp_utc,
                channel: ChannelName::parse(&channel_s)?,
                sender: MemberName::parse_any(&sender_s)?,
                text,
                signals: serde_json::from_str(&signals_json)?,
            })
        })())
    }

    pub fn save_pdd_spec(&self, spec: &PddSpec) -> Result<(), StoreError> {
        let json = serde_json::to_string(spec)?;
        self.conn.execute(
            "INSERT INTO pdd_specs (spec_id, spec_json) VALUES (?1, ?2)
             ON CONFLICT(spec_id) DO UPDATE SET spec_json = excluded.spec_json",
            params![&spec.spec_id, json],
        )?;
        Ok(())
    }

    pub fn get_pdd_spec(&self, spec_id: &str) -> Result<Option<PddSpec>, StoreError> {
        let raw = self
            .conn
            .query_row(
                "SELECT spec_json FROM pdd_specs WHERE spec_id = ?1",
                params![spec_id],
                |row| row.get::<_, String>(0),
            )
            .optional()?;
        match raw {
            Some(s) => Ok(Some(serde_json::from_str(&s)?)),
            None => Ok(None),
        }
    }

    pub fn list_pdd_specs(&self) -> Result<Vec<PddSpec>, StoreError> {
        let mut stmt = self
            .conn
            .prepare("SELECT spec_json FROM pdd_specs ORDER BY spec_id ASC")?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(serde_json::from_str(&row?)?);
        }
        Ok(out)
    }

    pub fn delete_pdd_spec(&self, spec_id: &str) -> Result<bool, StoreError> {
        let rows = self
            .conn
            .execute("DELETE FROM pdd_specs WHERE spec_id = ?1", params![spec_id])?;
        Ok(rows > 0)
    }

    pub fn append_jev_receipt(&self, receipt: &JevDecisionReceipt) -> Result<(), StoreError> {
        self.insert_jev_receipt(receipt, receipt)
    }

    /// Appends a `t=spec` receipt with the spec it classified; the row's JSON is the receipt's
    /// own fields plus `spec_id`, so [`Self::list_jev_receipts`] still reads it as a receipt.
    pub fn append_jev_spec_receipt(
        &self,
        receipt: &crate::core::jev::JevSpecReceipt,
    ) -> Result<(), StoreError> {
        self.insert_jev_receipt(&receipt.receipt, receipt)
    }

    /// Every `t=spec` receipt, oldest first; one stored without a spec has `spec_id: None`.
    pub fn list_jev_spec_receipts(
        &self,
    ) -> Result<Vec<crate::core::jev::JevSpecReceipt>, StoreError> {
        let phase = serde_json::to_string(&crate::core::jev::JevPhase::Spec)?;
        let mut stmt = self
            .conn
            .prepare("SELECT receipt_json FROM jev_receipts WHERE phase = ?1 ORDER BY seq ASC")?;
        let rows = stmt.query_map(params![phase], |row| row.get::<_, String>(0))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(serde_json::from_str(&row?)?);
        }
        Ok(out)
    }

    fn insert_jev_receipt(
        &self,
        receipt: &JevDecisionReceipt,
        row: &impl serde::Serialize,
    ) -> Result<(), StoreError> {
        let json = serde_json::to_string(row)?;
        let phase = serde_json::to_string(&receipt.phase)?;
        self.conn.execute(
            "INSERT INTO jev_receipts (receipt_id, phase, receipt_json) VALUES (?1, ?2, ?3)",
            params![&receipt.id, phase, json],
        )?;
        Ok(())
    }

    pub fn list_jev_receipts(&self) -> Result<Vec<JevDecisionReceipt>, StoreError> {
        let mut stmt = self
            .conn
            .prepare("SELECT receipt_json FROM jev_receipts ORDER BY seq ASC")?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(serde_json::from_str(&row?)?);
        }
        Ok(out)
    }

    /// Persists a council round summary row into `run.db` (`council_rounds`).
    pub fn record_council_round(
        &self,
        round: &crate::core::council::CouncilRoundRecord,
    ) -> Result<(), StoreError> {
        let summary_json = serde_json::to_string(&round.summary)?;
        self.conn.execute(
            "INSERT INTO council_rounds (
                round_id, head_sha, fix_round, hard_gates_passed, status, created_at_utc, summary_json
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(round_id) DO UPDATE SET
                head_sha = excluded.head_sha,
                fix_round = excluded.fix_round,
                hard_gates_passed = excluded.hard_gates_passed,
                status = excluded.status,
                created_at_utc = excluded.created_at_utc,
                summary_json = excluded.summary_json",
            params![
                &round.round_id,
                &round.head_sha,
                i64::try_from(round.fix_round).unwrap_or(0),
                i64::from(round.hard_gates_passed),
                &round.status,
                &round.created_at_utc,
                summary_json,
            ],
        )?;
        Ok(())
    }

    /// Persists a council judge/stage submission event into `run.db` (`council_judges`).
    pub fn record_council_judge_event(
        &self,
        event: &crate::core::council::CouncilJudgeEvent,
    ) -> Result<(), StoreError> {
        let payload_json = serde_json::to_string(&event.payload)?;
        self.conn.execute(
            "INSERT INTO council_judges (
                round_id, stage, head_sha, judge_id, payload_json, recorded_at_utc
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                &event.round_id,
                &event.stage,
                &event.head_sha,
                &event.judge_id,
                payload_json,
                &event.recorded_at_utc,
            ],
        )?;
        Ok(())
    }

    /// Clears persisted council round history, judge events, and triage dispositions so a
    /// restarted council attempt never serves retired rows.
    pub fn clear_council_tables(&self) -> Result<(), StoreError> {
        self.conn.execute("DELETE FROM council_rounds", [])?;
        self.conn.execute("DELETE FROM council_judges", [])?;
        self.conn.execute("DELETE FROM council_triage", [])?;
        Ok(())
    }

    /// Persists Stage 2 trace-audit triage dispositions into `run.db` (`council_triage`).
    pub fn record_council_triage(
        &self,
        round_id: &str,
        head_sha: &str,
        entries: &[crate::core::council::TriageEntry],
    ) -> Result<(), StoreError> {
        self.atomically(|store| store.record_council_triage_in_tx(round_id, head_sha, entries))
    }

    /// Executes [`Self::record_council_triage`] inside a caller-managed SQLite transaction.
    pub(crate) fn record_council_triage_in_tx(
        &self,
        round_id: &str,
        head_sha: &str,
        entries: &[crate::core::council::TriageEntry],
    ) -> Result<(), StoreError> {
        self.conn.execute(
            "DELETE FROM council_triage WHERE round_id = ?1",
            params![round_id],
        )?;
        for entry in entries {
            let disposition = serde_json::to_string(&entry.disposition)?;
            let entry_json = serde_json::to_string(entry)?;
            self.conn.execute(
                "INSERT INTO council_triage (
                    round_id, head_sha, finding_id, judge_id, disposition, entry_json
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![
                    round_id,
                    head_sha,
                    &entry.finding_id,
                    &entry.judge_id,
                    disposition,
                    entry_json,
                ],
            )?;
        }
        Ok(())
    }

    /// Reconstructs the persisted [`crate::core::council::CouncilRunSummary`] from `run.db`,
    /// or `Ok(None)` when no council evaluation was recorded for this run.
    pub fn load_council_summary(
        &self,
    ) -> Result<Option<crate::core::council::CouncilRunSummary>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT round_id, head_sha, fix_round, hard_gates_passed, status, summary_json
             FROM council_rounds
             ORDER BY fix_round ASC, created_at_utc ASC, round_id ASC",
        )?;
        let rows = stmt.query_map([], |row| {
            let round_id: String = row.get(0)?;
            let head_sha: String = row.get(1)?;
            let fix_round: i64 = row.get(2)?;
            let hard_gates_passed: i64 = row.get(3)?;
            let status: String = row.get(4)?;
            let summary_json: String = row.get(5)?;
            Ok((
                round_id,
                head_sha,
                fix_round,
                hard_gates_passed != 0,
                status,
                summary_json,
            ))
        })?;

        let mut parsed_rows: Vec<(
            crate::core::council::CouncilRoundSummary,
            crate::core::council::CouncilRunSummary,
        )> = Vec::new();
        for row in rows {
            let (round_id, head_sha, fix_round, hard_gates_passed, status, summary_json) = row?;
            let summary: crate::core::council::CouncilRunSummary =
                serde_json::from_str(&summary_json)?;
            let round_summary = crate::core::council::CouncilRoundSummary {
                round_id,
                head_sha,
                fix_round: usize::try_from(fix_round).unwrap_or(0),
                panel_mean: summary.panel_mean,
                hard_gates_passed,
                status,
            };
            parsed_rows.push((round_summary, summary));
        }

        if let Some((_, mut latest)) = parsed_rows.last().cloned() {
            if latest.rounds.len() < parsed_rows.len() {
                latest.rounds = parsed_rows.into_iter().map(|(r, _)| r).collect();
            }
            return Ok(Some(latest));
        }

        if let Some(state) = self.load_council_state()? {
            return Ok(Some(state.to_run_summary(false)));
        }

        Ok(None)
    }

    /// Lists all persisted judge/stage submission events for `round_id` from `council_judges`.
    pub fn list_council_judge_events(
        &self,
        round_id: &str,
    ) -> Result<Vec<crate::core::council::CouncilJudgeEvent>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT round_id, stage, head_sha, judge_id, payload_json, recorded_at_utc
             FROM council_judges
             WHERE round_id = ?1
             ORDER BY seq ASC",
        )?;
        let rows = stmt.query_map(params![round_id], |row| {
            let rid: String = row.get(0)?;
            let stage: String = row.get(1)?;
            let head_sha: String = row.get(2)?;
            let judge_id: String = row.get(3)?;
            let payload_json: String = row.get(4)?;
            let recorded_at_utc: String = row.get(5)?;
            Ok((
                rid,
                stage,
                head_sha,
                judge_id,
                payload_json,
                recorded_at_utc,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (rid, stage, head_sha, judge_id, payload_json, recorded_at_utc) = row?;
            let payload = serde_json::from_str(&payload_json)?;
            out.push(crate::core::council::CouncilJudgeEvent {
                round_id: rid,
                stage,
                head_sha,
                judge_id,
                payload,
                recorded_at_utc,
            });
        }
        Ok(out)
    }

    /// Lists all persisted Stage 2 trace-audit triage entries for `round_id` from `council_triage`.
    pub fn list_council_triage(
        &self,
        round_id: &str,
    ) -> Result<Vec<crate::core::council::TriageEntry>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT entry_json
             FROM council_triage
             WHERE round_id = ?1
             ORDER BY seq ASC",
        )?;
        let rows = stmt.query_map(params![round_id], |row| row.get::<_, String>(0))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(serde_json::from_str(&row?)?);
        }
        Ok(out)
    }

    /// Persists the active [`crate::core::council::CouncilState`] in `run.db` so broker restarts
    /// mid-council fail closed and retain Stage 1–3 submissions.
    pub fn save_council_state(
        &self,
        state: &crate::core::council::CouncilState,
    ) -> Result<(), StoreError> {
        let encoded = serde_json::to_string(state)?;
        self.set_meta("council_state", &encoded)
    }

    /// Loads the persisted [`crate::core::council::CouncilState`] from `run.db`, if active.
    pub fn load_council_state(
        &self,
    ) -> Result<Option<crate::core::council::CouncilState>, StoreError> {
        match self.get_meta("council_state")? {
            Some(raw) => Ok(Some(serde_json::from_str(&raw)?)),
            None => Ok(None),
        }
    }
}
