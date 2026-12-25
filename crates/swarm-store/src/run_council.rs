//! Blind council rounds + findings. Rounds are kept as history: saving a snapshot
//! upserts its active round, and `run_meta.active_council_id` points at it.

use rusqlite::{Connection, Row, Transaction, params};
use swarm_core::council::{CouncilFinding, CouncilRound};

use crate::codec::{Cols, enc, enc_opt, json, query_all, query_opt};
use crate::error::StoreError;

const ROUND_COLS: &str = "id, head_sha, code_tree_oid, fix_round, max_fix_rounds, \
    degraded_single_family, status, expected_judges_json, submitted_judges_json, \
    dropped_judges_json, judge_coverage_json, scope_base_sha, scope_disposition";
const FINDING_COLS: &str = "finding_id, judge_member, judge_family, severity, file_path, \
    summary, audit_verdict, audit_note, auditor";

/// Upserts `round` (keeping its original `ord` / `created_at`) and replaces its findings.
pub(crate) fn save_round(
    tx: &Transaction<'_>,
    round: &CouncilRound,
    now: &str,
) -> Result<(), StoreError> {
    tx.execute(
        &format!(
            "INSERT INTO council_rounds ({ROUND_COLS}, ord, created_at) VALUES \
             (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, \
              (SELECT COALESCE(MAX(ord), 0) + 1 FROM council_rounds), ?14) \
             ON CONFLICT(id) DO UPDATE SET head_sha = excluded.head_sha, \
             code_tree_oid = excluded.code_tree_oid, fix_round = excluded.fix_round, \
             max_fix_rounds = excluded.max_fix_rounds, \
             degraded_single_family = excluded.degraded_single_family, \
             status = excluded.status, expected_judges_json = excluded.expected_judges_json, \
             submitted_judges_json = excluded.submitted_judges_json, \
             dropped_judges_json = excluded.dropped_judges_json, \
             judge_coverage_json = excluded.judge_coverage_json, \
             scope_base_sha = excluded.scope_base_sha, scope_disposition = excluded.scope_disposition"
        ),
        params![
            round.id,
            round.head_sha.as_str(),
            round.code_tree_oid.as_str(),
            round.fix_round,
            round.max_fix_rounds,
            round.degraded_single_family,
            enc(&round.status)?,
            json(&round.expected_judges)?,
            json(&round.submitted_judges)?,
            json(&round.dropped_judges)?,
            json(&round.judge_coverage)?,
            round
                .scope_base_sha
                .as_ref()
                .map(swarm_core::ids::CommitSha::as_str),
            enc_opt(round.scope_disposition.as_ref())?,
            now,
        ],
    )?;
    tx.execute(
        "DELETE FROM council_findings WHERE round_id = ?1",
        [&round.id],
    )?;
    let mut stmt = tx.prepare(&format!(
        "INSERT INTO council_findings (round_id, {FINDING_COLS}) VALUES \
         (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)"
    ))?;
    for f in &round.findings {
        stmt.execute(params![
            round.id,
            f.id.to_string(),
            f.judge_member.as_str(),
            enc(&f.judge_family)?,
            enc(&f.severity)?,
            f.file_path,
            f.summary,
            enc_opt(f.audit_verdict.as_ref())?,
            f.audit_note,
            f.auditor.as_ref().map(swarm_core::ids::MemberName::as_str),
        ])?;
    }
    Ok(())
}

pub(crate) fn load_round(conn: &Connection, id: &str) -> Result<Option<CouncilRound>, StoreError> {
    let sql = format!("SELECT {ROUND_COLS} FROM council_rounds WHERE id = ?1");
    let Some(mut round) = query_opt(conn, &sql, [id], round_from_row)? else {
        return Ok(None);
    };
    let sql =
        format!("SELECT {FINDING_COLS} FROM council_findings WHERE round_id = ?1 ORDER BY row_id");
    round.findings = query_all(conn, &sql, [id], finding_from_row)?;
    Ok(Some(round))
}

/// Every persisted round (active and historical) in creation order.
pub(crate) fn load_all_rounds(conn: &mut Connection) -> Result<Vec<CouncilRound>, StoreError> {
    let tx = conn.transaction()?;
    let ids: Vec<String> = query_all(
        &tx,
        "SELECT id FROM council_rounds ORDER BY ord",
        [],
        |row| Cols::new(row, "council_rounds").text("id"),
    )?;
    let mut rounds = Vec::with_capacity(ids.len());
    for id in ids {
        rounds.extend(load_round(&tx, &id)?);
    }
    Ok(rounds)
}

fn round_from_row(row: &Row<'_>) -> Result<CouncilRound, StoreError> {
    let c = Cols::new(row, "council_rounds");
    Ok(CouncilRound {
        id: c.text("id")?,
        head_sha: c.id("head_sha")?,
        code_tree_oid: c.id("code_tree_oid")?,
        fix_round: c.uint("fix_round")?,
        max_fix_rounds: c.uint("max_fix_rounds")?,
        expected_judges: c.json("expected_judges_json")?,
        submitted_judges: c.json("submitted_judges_json")?,
        degraded_single_family: c.bool("degraded_single_family")?,
        status: c.en("status")?,
        findings: Vec::new(),
        dropped_judges: c.json("dropped_judges_json")?,
        judge_coverage: c.json("judge_coverage_json")?,
        scope_base_sha: c.opt_id("scope_base_sha")?,
        scope_disposition: c.opt_en("scope_disposition")?,
    })
}

fn finding_from_row(row: &Row<'_>) -> Result<CouncilFinding, StoreError> {
    let c = Cols::new(row, "council_findings");
    let raw_id = c.text("finding_id")?;
    Ok(CouncilFinding {
        id: raw_id
            .parse()
            .map_err(|err| c.corrupt("finding_id", format!("'{raw_id}': {err}")))?,
        judge_member: c.id("judge_member")?,
        judge_family: c.en("judge_family")?,
        severity: c.en("severity")?,
        file_path: c.text("file_path")?,
        summary: c.text("summary")?,
        auditor: c.opt_id("auditor")?,
        audit_verdict: c.opt_en("audit_verdict")?,
        audit_note: c.opt_text("audit_note")?,
    })
}
