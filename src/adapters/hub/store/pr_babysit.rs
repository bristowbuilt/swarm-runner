//! Per-repository SQLite persistence for PR babysitter watcher state (`pr_babysit_state`).

use rusqlite::{Connection, OptionalExtension, Row, params};

use crate::adapters::hub::types::HubError;
use crate::core::pr_babysit::{
    CheckGateSnapshot, MergeStateStatus, PrBabysitMode, PrBabysitState, PrBabysitStatus,
    PrWatcherKey,
};

use super::AdvisorStore;

const PR_BABYSIT_SCHEMA_SQL: &str = "CREATE TABLE IF NOT EXISTS pr_babysit_state (
    owner TEXT NOT NULL,
    repo TEXT NOT NULL,
    pr_number INTEGER NOT NULL,
    run_id TEXT NOT NULL,
    branch TEXT NOT NULL,
    mode TEXT NOT NULL,
    auto_merge_enabled INTEGER NOT NULL DEFAULT 0,
    head_sha TEXT NOT NULL,
    base_oid TEXT NOT NULL DEFAULT '',
    last_snapshot_json TEXT,
    reported_keys_json TEXT NOT NULL DEFAULT '[]',
    bot_summaries_json TEXT NOT NULL DEFAULT '{}',
    merge_state TEXT NOT NULL DEFAULT '\"unknown\"',
    fix_rounds_used INTEGER NOT NULL DEFAULT 0,
    max_fix_rounds INTEGER NOT NULL DEFAULT 3,
    status TEXT NOT NULL DEFAULT '\"watching\"',
    last_poll_epoch_secs INTEGER,
    updated_at_utc TEXT NOT NULL,
    PRIMARY KEY (owner, repo, pr_number)
);
CREATE INDEX IF NOT EXISTS idx_pr_babysit_status
    ON pr_babysit_state(status);";

pub(super) fn init_pr_babysit_schema(conn: &Connection) -> Result<(), HubError> {
    conn.execute_batch(PR_BABYSIT_SCHEMA_SQL)?;
    Ok(())
}

impl AdvisorStore {
    /// Atomically inserts or updates the persisted PR babysitter state keyed by
    /// canonical `(owner, repo, pr_number)`.
    pub fn upsert_pr_babysit_state(&self, state: &PrBabysitState) -> Result<(), HubError> {
        let pr_number = i64::try_from(state.key.pr_number()).unwrap_or(i64::MAX);
        let mode_json = serde_json::to_string(&state.mode)?;
        let auto_merge_int = i64::from(state.auto_merge_enabled);
        let last_snapshot_json = state
            .last_snapshot
            .as_ref()
            .map(serde_json::to_string)
            .transpose()?;
        let reported_keys_json = serde_json::to_string(&state.reported_keys)?;
        let bot_summaries_json = serde_json::to_string(&state.bot_summaries)?;
        let merge_state_json = serde_json::to_string(&state.merge_state)?;
        let status_json = serde_json::to_string(&state.status)?;

        self.conn.execute(
            "INSERT INTO pr_babysit_state (
                owner, repo, pr_number, run_id, branch, mode, auto_merge_enabled,
                head_sha, base_oid, last_snapshot_json, reported_keys_json,
                bot_summaries_json, merge_state, fix_rounds_used, max_fix_rounds,
                status, last_poll_epoch_secs, updated_at_utc
             )
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18)
             ON CONFLICT(owner, repo, pr_number) DO UPDATE SET
                run_id = excluded.run_id,
                branch = excluded.branch,
                mode = excluded.mode,
                auto_merge_enabled = excluded.auto_merge_enabled,
                head_sha = excluded.head_sha,
                base_oid = excluded.base_oid,
                last_snapshot_json = excluded.last_snapshot_json,
                reported_keys_json = excluded.reported_keys_json,
                bot_summaries_json = excluded.bot_summaries_json,
                merge_state = excluded.merge_state,
                fix_rounds_used = excluded.fix_rounds_used,
                max_fix_rounds = excluded.max_fix_rounds,
                status = excluded.status,
                last_poll_epoch_secs = excluded.last_poll_epoch_secs,
                updated_at_utc = excluded.updated_at_utc",
            params![
                state.key.owner(),
                state.key.repo(),
                pr_number,
                state.run_id,
                state.branch,
                mode_json,
                auto_merge_int,
                state.head_sha,
                state.base_oid,
                last_snapshot_json,
                reported_keys_json,
                bot_summaries_json,
                merge_state_json,
                i64::from(state.fix_rounds_used),
                i64::from(state.max_fix_rounds),
                status_json,
                state.last_poll_epoch_secs,
                state.updated_at_utc,
            ],
        )?;
        Ok(())
    }

    /// Loads the persisted PR babysitter state for `key`, if any.
    pub fn get_pr_babysit_state(
        &self,
        key: &PrWatcherKey,
    ) -> Result<Option<PrBabysitState>, HubError> {
        let pr_number = i64::try_from(key.pr_number()).unwrap_or(i64::MAX);
        let row = self
            .conn
            .query_row(
                "SELECT owner, repo, pr_number, run_id, branch, mode, auto_merge_enabled,
                        head_sha, base_oid, last_snapshot_json, reported_keys_json,
                        bot_summaries_json, merge_state, fix_rounds_used, max_fix_rounds,
                        status, last_poll_epoch_secs, updated_at_utc
                 FROM pr_babysit_state
                 WHERE owner = ?1 AND repo = ?2 AND pr_number = ?3",
                params![key.owner(), key.repo(), pr_number],
                read_babysit_row,
            )
            .optional()?;
        row.map(decode_babysit_row).transpose()
    }

    /// Lists all persisted PR babysitter states for this repository in deterministic order.
    pub fn list_pr_babysit_states(&self) -> Result<Vec<PrBabysitState>, HubError> {
        let mut stmt = self.conn.prepare(
            "SELECT owner, repo, pr_number, run_id, branch, mode, auto_merge_enabled,
                    head_sha, base_oid, last_snapshot_json, reported_keys_json,
                    bot_summaries_json, merge_state, fix_rounds_used, max_fix_rounds,
                    status, last_poll_epoch_secs, updated_at_utc
             FROM pr_babysit_state
             ORDER BY owner ASC, repo ASC, pr_number ASC",
        )?;
        let rows = stmt.query_map([], read_babysit_row)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(decode_babysit_row(row?)?);
        }
        Ok(out)
    }

    /// Lists only resumable (`Watching` or `Fixing`) PR babysitter states for crash recovery.
    pub fn list_active_pr_babysit_states(&self) -> Result<Vec<PrBabysitState>, HubError> {
        let watching = serde_json::to_string(&PrBabysitStatus::Watching)?;
        let fixing = serde_json::to_string(&PrBabysitStatus::Fixing)?;
        let mut stmt = self.conn.prepare(
            "SELECT owner, repo, pr_number, run_id, branch, mode, auto_merge_enabled,
                    head_sha, base_oid, last_snapshot_json, reported_keys_json,
                    bot_summaries_json, merge_state, fix_rounds_used, max_fix_rounds,
                    status, last_poll_epoch_secs, updated_at_utc
             FROM pr_babysit_state
             WHERE status IN (?1, ?2)
             ORDER BY owner ASC, repo ASC, pr_number ASC",
        )?;
        let rows = stmt.query_map(params![watching, fixing], read_babysit_row)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(decode_babysit_row(row?)?);
        }
        Ok(out)
    }
}

struct BabysitRow {
    owner: String,
    repo: String,
    pr_number: i64,
    run_id: String,
    branch: String,
    mode_json: String,
    auto_merge_enabled: i64,
    head_sha: String,
    base_oid: String,
    last_snapshot_json: Option<String>,
    reported_keys_json: String,
    bot_summaries_json: String,
    merge_state_json: String,
    fix_rounds_used: i64,
    max_fix_rounds: i64,
    status_json: String,
    last_poll_epoch_secs: Option<i64>,
    updated_at_utc: String,
}

fn read_babysit_row(r: &Row<'_>) -> rusqlite::Result<BabysitRow> {
    Ok(BabysitRow {
        owner: r.get(0)?,
        repo: r.get(1)?,
        pr_number: r.get(2)?,
        run_id: r.get(3)?,
        branch: r.get(4)?,
        mode_json: r.get(5)?,
        auto_merge_enabled: r.get(6)?,
        head_sha: r.get(7)?,
        base_oid: r.get(8)?,
        last_snapshot_json: r.get(9)?,
        reported_keys_json: r.get(10)?,
        bot_summaries_json: r.get(11)?,
        merge_state_json: r.get(12)?,
        fix_rounds_used: r.get(13)?,
        max_fix_rounds: r.get(14)?,
        status_json: r.get(15)?,
        last_poll_epoch_secs: r.get(16)?,
        updated_at_utc: r.get(17)?,
    })
}

fn decode_babysit_row(row: BabysitRow) -> Result<PrBabysitState, HubError> {
    let pr_number = u64::try_from(row.pr_number).unwrap_or(0);
    let key = PrWatcherKey::new(&row.owner, &row.repo, pr_number)?;
    let mode: PrBabysitMode = serde_json::from_str(&row.mode_json)?;
    let last_snapshot: Option<CheckGateSnapshot> = row
        .last_snapshot_json
        .as_deref()
        .map(serde_json::from_str)
        .transpose()?;
    let reported_keys = serde_json::from_str(&row.reported_keys_json)?;
    let bot_summaries = serde_json::from_str(&row.bot_summaries_json)?;
    let merge_state: MergeStateStatus = serde_json::from_str(&row.merge_state_json)?;
    let status: PrBabysitStatus = serde_json::from_str(&row.status_json)?;

    Ok(PrBabysitState {
        key,
        run_id: row.run_id,
        branch: row.branch,
        mode,
        auto_merge_enabled: row.auto_merge_enabled != 0,
        head_sha: row.head_sha,
        base_oid: row.base_oid,
        last_snapshot,
        reported_keys,
        bot_summaries,
        merge_state,
        fix_rounds_used: u32::try_from(row.fix_rounds_used).unwrap_or(0),
        max_fix_rounds: u32::try_from(row.max_fix_rounds).unwrap_or(0),
        status,
        last_poll_epoch_secs: row.last_poll_epoch_secs,
        updated_at_utc: row.updated_at_utc,
    })
}
