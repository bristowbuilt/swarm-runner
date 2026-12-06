use rusqlite::{OptionalExtension, params};

use super::AdvisorStore;
use crate::adapters::hub::types::HubError;
use crate::core::mechanic::{MechanicRun, MechanicStatus};

impl AdvisorStore {
    pub fn upsert_mechanic_run(&self, run: &MechanicRun) -> Result<(), HubError> {
        let status_str = serde_json::to_string(&run.status)?;
        let files_json = serde_json::to_string(&run.files_changed)?;
        let added_i64 = i64::try_from(run.added_lines).unwrap_or(i64::MAX);
        let removed_i64 = i64::try_from(run.removed_lines).unwrap_or(i64::MAX);
        self.conn.execute(
            "INSERT INTO mechanic_runs (
                id, title, instructions, status, base_sha, merged_sha, revert_sha,
                files_json, added_lines, removed_lines, check_passed, summary, error,
                created_at_utc, finished_at_utc
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)
             ON CONFLICT(id) DO UPDATE SET
                status = excluded.status,
                merged_sha = excluded.merged_sha,
                revert_sha = excluded.revert_sha,
                files_json = excluded.files_json,
                added_lines = excluded.added_lines,
                removed_lines = excluded.removed_lines,
                check_passed = excluded.check_passed,
                summary = excluded.summary,
                error = excluded.error,
                finished_at_utc = excluded.finished_at_utc",
            params![
                run.id,
                run.title,
                run.instructions,
                status_str,
                run.base_sha,
                run.merged_sha,
                run.revert_sha,
                files_json,
                added_i64,
                removed_i64,
                i64::from(run.check_passed),
                run.summary,
                run.error,
                run.created_at_utc,
                run.finished_at_utc,
            ],
        )?;
        Ok(())
    }

    pub fn get_mechanic_run(&self, id: &str) -> Result<MechanicRun, HubError> {
        self.conn
            .query_row(
                "SELECT id, title, instructions, status, base_sha, merged_sha, revert_sha,
                        files_json, added_lines, removed_lines, check_passed, summary, error,
                        created_at_utc, finished_at_utc
                 FROM mechanic_runs WHERE id = ?1",
                params![id],
                decode_mechanic_row,
            )
            .optional()?
            .ok_or_else(|| HubError::CardNotFound(id.to_owned()))?
    }

    pub fn list_mechanic_runs(&self, limit: usize) -> Result<Vec<MechanicRun>, HubError> {
        let cap = i64::try_from(limit.max(1)).unwrap_or(30);
        let mut stmt = self.conn.prepare(
            "SELECT id, title, instructions, status, base_sha, merged_sha, revert_sha,
                    files_json, added_lines, removed_lines, check_passed, summary, error,
                    created_at_utc, finished_at_utc
             FROM mechanic_runs
             ORDER BY created_at_utc DESC
             LIMIT ?1",
        )?;
        let rows = stmt.query_map(params![cap], decode_mechanic_row)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row??);
        }
        Ok(out)
    }
}

fn decode_mechanic_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Result<MechanicRun, HubError>> {
    let id: String = row.get(0)?;
    let title: String = row.get(1)?;
    let instructions: String = row.get(2)?;
    let status_str: String = row.get(3)?;
    let base_sha: String = row.get(4)?;
    let merged_sha: Option<String> = row.get(5)?;
    let revert_sha: Option<String> = row.get(6)?;
    let files_json: String = row.get(7)?;
    let added_i64: i64 = row.get(8)?;
    let removed_i64: i64 = row.get(9)?;
    let check_i64: i64 = row.get(10)?;
    let summary: String = row.get(11)?;
    let error: Option<String> = row.get(12)?;
    let created_at_utc: String = row.get(13)?;
    let finished_at_utc: Option<String> = row.get(14)?;

    let status: MechanicStatus =
        serde_json::from_str(&status_str).unwrap_or(MechanicStatus::Failed);
    let files_changed: Vec<String> = serde_json::from_str(&files_json).unwrap_or_default();
    Ok(Ok(MechanicRun {
        id,
        title,
        instructions,
        status,
        base_sha,
        merged_sha,
        revert_sha,
        files_changed,
        added_lines: usize::try_from(added_i64).unwrap_or(0),
        removed_lines: usize::try_from(removed_i64).unwrap_or(0),
        check_passed: check_i64 != 0,
        summary,
        error,
        created_at_utc,
        finished_at_utc,
    }))
}
