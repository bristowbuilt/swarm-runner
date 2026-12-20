//! Lossless persistence for `tickets` rows inside `run.db`.

use std::collections::BTreeSet;

use rusqlite::{Row, Transaction, params};
use swarm_core::ids::CommitSha;
use swarm_core::ticket::Ticket;

use crate::codec::{Cols, enc, int, json, query_all};
use crate::error::StoreError;

pub(crate) const TICKET_COLS: &str = "id, ord, title, goal, state, owned_paths, depends_on, \
    acceptance_scenarios_json, covers_requirements_json, must_haves_json, reference_files_json, \
    wiring_json, handoff_summary, base_sha, head_sha, merged_sha, revision_count, updated_at";

/// Upserts tickets in order (keeping `members.ticket_id` links intact) and drops
/// tickets no longer in the snapshot.
pub(crate) fn save_tickets(
    tx: &Transaction<'_>,
    tickets: &[Ticket],
    now: &str,
) -> Result<(), StoreError> {
    let sql = format!(
        "INSERT INTO tickets ({TICKET_COLS}) VALUES \
         (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18) \
         ON CONFLICT(id) DO UPDATE SET ord = excluded.ord, title = excluded.title, \
         goal = excluded.goal, state = excluded.state, owned_paths = excluded.owned_paths, \
         depends_on = excluded.depends_on, \
         acceptance_scenarios_json = excluded.acceptance_scenarios_json, \
         covers_requirements_json = excluded.covers_requirements_json, \
         must_haves_json = excluded.must_haves_json, \
         reference_files_json = excluded.reference_files_json, \
         wiring_json = excluded.wiring_json, \
         handoff_summary = excluded.handoff_summary, \
         base_sha = excluded.base_sha, \
         head_sha = excluded.head_sha, merged_sha = excluded.merged_sha, \
         revision_count = excluded.revision_count, updated_at = excluded.updated_at"
    );
    let mut stmt = tx.prepare(&sql)?;
    for (ord, t) in tickets.iter().enumerate() {
        stmt.execute(params![
            t.id.as_str(),
            int(ord, "ticket ord")?,
            t.title,
            t.goal,
            enc(&t.state)?,
            json(&t.owned_paths)?,
            json(&t.depends_on)?,
            json(&t.acceptance_scenarios)?,
            json(&t.covers_requirements)?,
            json(&t.must_haves)?,
            json(&t.reference_files)?,
            json(&t.wiring)?,
            t.handoff_summary,
            t.base_sha.as_ref().map(CommitSha::as_str),
            t.head_sha.as_ref().map(CommitSha::as_str),
            t.merged_sha.as_ref().map(CommitSha::as_str),
            t.revision_count,
            now,
        ])?;
    }
    let keep: BTreeSet<&str> = tickets.iter().map(|t| t.id.as_str()).collect();
    let stored: Vec<String> = query_all(tx, "SELECT id FROM tickets", [], |row| {
        Cols::new(row, "tickets").text("id")
    })?;
    for id in stored.iter().filter(|id| !keep.contains(id.as_str())) {
        // Proofs are append-only and cascade with their ticket: dropping one that has
        // proofs would silently lose step records.
        let proofs: i64 = tx.query_row(
            "SELECT COUNT(*) FROM proofs WHERE ticket_id = ?1",
            [id],
            |row| row.get(0),
        )?;
        if proofs > 0 {
            return Err(StoreError::ConstraintViolation(format!(
                "refusing to drop ticket '{id}': it has {proofs} proof(s), which are append-only"
            )));
        }
        tx.execute("DELETE FROM tickets WHERE id = ?1", [id])?;
    }
    Ok(())
}

pub(crate) fn ticket_from_row(row: &Row<'_>) -> Result<Ticket, StoreError> {
    let c = Cols::new(row, "tickets");
    Ok(Ticket {
        id: c.id("id")?,
        title: c.text("title")?,
        goal: c.text("goal")?,
        state: c.en("state")?,
        owned_paths: c.json("owned_paths")?,
        depends_on: c.json("depends_on")?,
        acceptance_scenarios: c.json("acceptance_scenarios_json")?,
        covers_requirements: c.json("covers_requirements_json")?,
        must_haves: c.json("must_haves_json")?,
        reference_files: c.json("reference_files_json")?,
        wiring: c.json("wiring_json")?,
        handoff_summary: c.opt_text("handoff_summary")?,
        base_sha: c.opt_id("base_sha")?,
        head_sha: c.opt_id("head_sha")?,
        merged_sha: c.opt_id("merged_sha")?,
        revision_count: c.uint("revision_count")?,
    })
}
