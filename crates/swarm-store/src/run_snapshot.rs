//! Lossless `RunSnapshot` <-> normalized `run.db` tables.
//!
//! `save` rewrites the snapshot tables in one transaction (proofs are append-only:
//! only rows not yet stored are inserted); `load` reads them in
//! one read transaction so a concurrent save can never produce a torn snapshot.
//! `members`, `turn_usage`, `messages`, and `events` are not part of the
//! snapshot and are never touched here.

use std::collections::BTreeSet;

use rusqlite::{Connection, Row, Transaction, params};
use swarm_core::gates::{DecisionCard, ProofRecord};
use swarm_core::ports::DETAIL_OUTPUT_BYTES;
use swarm_core::scheduler::RunSnapshot;
use swarm_core::spec::{SpecRecord, SpecVerdict};
use swarm_core::ticket::Ticket;

use crate::codec::{Cols, enc, enc_opt, int, json, query_all, query_opt};
use crate::error::StoreError;
use crate::run_council::{load_round, save_round};

const META_COLS: &str = "run_id, repo_id, rigour, state, paused_from, pause_reason, \
    required_project_checks_json, healthy_families_json, budget_json, usage_json, \
    run_root_head, code_tree_oid, unreviewed_commits, changed_file_count, cli_override_reason, \
    verify_sandbox_override, current_spec_file_hashes_json, ticket_builders_json, \
    completed_council_fix_rounds, next_decision_seq, next_council_seq, active_council_id, \
    held_json, step_reruns_json, model_reassignments_json, models_override_json, \
    reduced_councils_json, baseline_json, pre_split_tickets_json, initial_max_turns_per_worker, \
    peak_member_turns, unreported_cost_turns";
const TICKET_COLS: &str = "id, ord, title, goal, state, owned_paths, depends_on, \
    acceptance_scenarios_json, base_sha, head_sha, merged_sha, revision_count, updated_at";
const SPEC_COLS: &str = "id, ord, ticket_id, version, author, commit_sha, test_paths, \
    non_goals, red_test_json, locked_hashes, state, correctness, simplicity, scope_fit, \
    reviewer, reviewed_at, updated_at";
const PROOF_COLS: &str = "ticket_id, kind, commit_sha, code_tree_oid, actor, passed, summary, \
    output, duration_ms, created_at, status, env_keys_json, inherited_from_baseline";
const CARD_COLS: &str = "id, ord, run_id, kind, gate_id, code_tree_oid, title, body, \
    options_json, status, resolution_choice, resolution_note, reruns_json";

pub(crate) fn save(conn: &mut Connection, snap: &RunSnapshot) -> Result<(), StoreError> {
    let now = chrono::Utc::now().to_rfc3339();
    let tx = conn.transaction()?;
    let stored_run: Option<String> = query_opt(
        &tx,
        "SELECT run_id FROM run_meta WHERE singleton_id = 1",
        [],
        |row| Cols::new(row, "run_meta").text("run_id"),
    )?;
    if let Some(stored) = stored_run.filter(|id| id != snap.run_id.as_str()) {
        return Err(StoreError::ConstraintViolation(format!(
            "run.db belongs to run '{stored}', refusing to save run '{}'",
            snap.run_id
        )));
    }
    // The scheduler only ever pushes proofs, so the stored rows are a prefix of
    // `snap.proofs`; rewriting them (with up to 8 KB of output each) on every
    // transition would cost O(proofs) per save. Counted before any other write:
    // `save_tickets` refuses to drop a ticket that has proofs, so none can vanish.
    let stored: i64 = tx.query_row("SELECT COUNT(*) FROM proofs", [], |row| row.get(0))?;
    tx.execute_batch("DELETE FROM specs; DELETE FROM decision_cards;")?;
    save_tickets(&tx, &snap.tickets, &now)?;
    for (ord, spec) in snap.specs.iter().enumerate() {
        insert_spec(&tx, int(ord, "spec ord")?, spec, &now)?;
    }
    let stored = usize::try_from(stored).unwrap_or(usize::MAX);
    let new_proofs = snap.proofs.get(stored..).ok_or_else(|| {
        StoreError::ConstraintViolation(format!(
            "run.db holds {stored} proofs but the snapshot has only {}; proofs are append-only",
            snap.proofs.len()
        ))
    })?;
    for proof in new_proofs {
        insert_proof(&tx, proof)?;
    }
    for (ord, card) in snap.decisions.iter().enumerate() {
        insert_card(&tx, int(ord, "decision ord")?, card)?;
    }
    if let Some(round) = &snap.council {
        save_round(&tx, round, &now)?;
    }
    save_meta(&tx, snap)?;
    tx.commit()?;
    Ok(())
}

pub(crate) fn load(conn: &mut Connection) -> Result<Option<RunSnapshot>, StoreError> {
    let tx = conn.transaction()?;
    let sql = format!("SELECT {META_COLS} FROM run_meta WHERE singleton_id = 1");
    let Some((mut snap, active_council)) = query_opt(&tx, &sql, [], meta_from_row)? else {
        return Ok(None);
    };
    let sql = format!("SELECT {TICKET_COLS} FROM tickets ORDER BY ord");
    snap.tickets = query_all(&tx, &sql, [], ticket_from_row)?;
    let sql = format!("SELECT {SPEC_COLS} FROM specs ORDER BY ord");
    snap.specs = query_all(&tx, &sql, [], spec_from_row)?;
    // A passed proof's output is never quoted and a failed one only by its tail, so the
    // snapshot reads only that (`steps` reads the full record).
    let sql = format!(
        "SELECT {} FROM proofs ORDER BY id",
        PROOF_COLS.replace(
            "output,",
            &format!(
                "CASE WHEN passed THEN NULL ELSE substr(output, -{DETAIL_OUTPUT_BYTES}) END \
                 AS output,"
            )
        )
    );
    snap.proofs = query_all(&tx, &sql, [], proof_from_row)?;
    snap.compact_proof_outputs();
    let sql = format!("SELECT {CARD_COLS} FROM decision_cards ORDER BY ord");
    snap.decisions = query_all(&tx, &sql, [], card_from_row)?;
    snap.council = match active_council {
        None => None,
        Some(id) => Some(load_round(&tx, &id)?.ok_or_else(|| StoreError::CorruptRow {
            table: "run_meta",
            column: "active_council_id",
            detail: format!("council round '{id}' does not exist"),
        })?),
    };
    Ok(Some(snap))
}

/// Proofs with their row ids, all or the one `only`; outputs only `with_output`.
pub(crate) fn list_proofs(
    conn: &mut Connection,
    with_output: bool,
    only: Option<i64>,
) -> Result<Vec<(i64, ProofRecord)>, StoreError> {
    let cols = if with_output {
        PROOF_COLS.to_owned()
    } else {
        PROOF_COLS.replace("output,", "NULL AS output,")
    };
    let sql = format!("SELECT id, {cols} FROM proofs WHERE ?1 IS NULL OR id = ?1 ORDER BY id");
    query_all(conn, &sql, [only], |row| {
        Ok((Cols::new(row, "proofs").get("id")?, proof_from_row(row)?))
    })
}

/// Upserts tickets in order (keeping `members.ticket_id` links intact) and drops
/// tickets no longer in the snapshot.
fn save_tickets(tx: &Transaction<'_>, tickets: &[Ticket], now: &str) -> Result<(), StoreError> {
    let sql = format!(
        "INSERT INTO tickets ({TICKET_COLS}) VALUES \
         (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13) \
         ON CONFLICT(id) DO UPDATE SET ord = excluded.ord, title = excluded.title, \
         goal = excluded.goal, state = excluded.state, owned_paths = excluded.owned_paths, \
         depends_on = excluded.depends_on, \
         acceptance_scenarios_json = excluded.acceptance_scenarios_json, \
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
            t.base_sha.as_ref().map(swarm_core::ids::CommitSha::as_str),
            t.head_sha.as_ref().map(swarm_core::ids::CommitSha::as_str),
            t.merged_sha
                .as_ref()
                .map(swarm_core::ids::CommitSha::as_str),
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

fn insert_spec(
    tx: &Transaction<'_>,
    ord: i64,
    s: &SpecRecord,
    now: &str,
) -> Result<(), StoreError> {
    let v = s.verdict.as_ref();
    tx.execute(
        &format!(
            "INSERT INTO specs ({SPEC_COLS}) VALUES \
             (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17)"
        ),
        params![
            s.id.as_str(),
            ord,
            s.ticket_id.as_str(),
            s.version,
            s.author.as_str(),
            s.commit_sha.as_str(),
            json(&s.test_paths)?,
            json(&s.non_goals)?,
            s.red_test.as_ref().map(json).transpose()?,
            json(&s.locked_hashes)?,
            enc(&s.state)?,
            enc_opt(v.map(|v| &v.correctness))?,
            enc_opt(v.map(|v| &v.simplicity))?,
            enc_opt(v.map(|v| &v.scope_fit))?,
            v.map(|v| v.reviewer.as_str()),
            v.map(|v| v.reviewed_at_utc.as_str()),
            now,
        ],
    )?;
    Ok(())
}

fn insert_proof(tx: &Transaction<'_>, p: &ProofRecord) -> Result<(), StoreError> {
    tx.execute(
        &format!(
            "INSERT INTO proofs ({PROOF_COLS}) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)"
        ),
        params![
            p.ticket_id.as_ref().map(swarm_core::ids::TicketId::as_str),
            enc(&p.kind)?,
            p.commit_sha.as_str(),
            p.code_tree_oid.as_str(),
            p.actor.as_str(),
            p.passed,
            p.summary,
            p.output,
            int(p.duration_ms, "duration_ms")?,
            p.created_at_utc,
            enc(&p.status)?,
            json(&p.env_keys)?,
            p.inherited_from_baseline,
        ],
    )?;
    Ok(())
}

fn insert_card(tx: &Transaction<'_>, ord: i64, d: &DecisionCard) -> Result<(), StoreError> {
    tx.execute(
        &format!(
            "INSERT INTO decision_cards ({CARD_COLS}) VALUES \
             (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)"
        ),
        params![
            d.id.as_str(),
            ord,
            d.run_id.as_str(),
            enc(&d.kind)?,
            d.gate_id,
            d.code_tree_oid
                .as_ref()
                .map(swarm_core::ids::TreeOid::as_str),
            d.title,
            d.body,
            json(&d.options)?,
            enc(&d.status)?,
            d.resolution_choice,
            d.resolution_note,
            json(&d.reruns)?,
        ],
    )?;
    Ok(())
}

fn save_meta(tx: &Transaction<'_>, s: &RunSnapshot) -> Result<(), StoreError> {
    if s.usage.cost_usd.is_some_and(|c| !c.is_finite())
        || s.budget.max_cost_usd.is_some_and(|c| !c.is_finite())
    {
        return Err(StoreError::ConstraintViolation(
            "snapshot budget/usage cost must be finite".to_owned(),
        ));
    }
    tx.execute(
        &format!(
            "INSERT OR REPLACE INTO run_meta (singleton_id, {META_COLS}) VALUES (1, ?1, ?2, ?3, \
             ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20, \
             ?21, ?22, ?23, ?24, ?25, ?26, ?27, ?28, ?29, ?30, ?31, ?32)"
        ),
        params![
            s.run_id.as_str(),
            s.repo_id.as_str(),
            enc(&s.rigour)?,
            enc(&s.state)?,
            enc_opt(s.paused_from.as_ref())?,
            enc_opt(s.pause_reason.as_ref())?,
            json(&s.required_project_checks)?,
            json(&s.healthy_families)?,
            json(&s.budget)?,
            json(&s.usage)?,
            s.run_root_head
                .as_ref()
                .map(swarm_core::ids::CommitSha::as_str),
            s.code_tree_oid
                .as_ref()
                .map(swarm_core::ids::TreeOid::as_str),
            s.unreviewed_commits,
            int(s.changed_file_count, "changed_file_count")?,
            s.cli_override_reason,
            enc_opt(s.verify_sandbox_override.as_ref())?,
            json(&s.current_spec_file_hashes)?,
            json(&s.ticket_builders)?,
            s.completed_council_fix_rounds,
            int(s.next_decision_seq, "next_decision_seq")?,
            int(s.next_council_seq, "next_council_seq")?,
            s.council.as_ref().map(|c| c.id.as_str()),
            json(&s.held)?,
            json(&s.step_reruns)?,
            json(&s.model_reassignments)?,
            s.models_override.as_ref().map(json).transpose()?,
            json(&s.reduced_councils)?,
            json(&s.baseline)?,
            s.pre_split_tickets.as_ref().map(json).transpose()?,
            s.initial_max_turns_per_worker,
            s.peak_member_turns,
            s.unreported_cost_turns,
        ],
    )?;
    Ok(())
}

fn meta_from_row(row: &Row<'_>) -> Result<(RunSnapshot, Option<String>), StoreError> {
    let c = Cols::new(row, "run_meta");
    let snap = RunSnapshot {
        repo_id: c.id("repo_id")?,
        run_id: c.id("run_id")?,
        rigour: c.en("rigour")?,
        state: c.en("state")?,
        pause_reason: c.opt_en("pause_reason")?,
        paused_from: c.opt_en("paused_from")?,
        tickets: Vec::new(),
        specs: Vec::new(),
        proofs: Vec::new(),
        council: None,
        decisions: Vec::new(),
        required_project_checks: c.json("required_project_checks_json")?,
        healthy_families: c.json("healthy_families_json")?,
        budget: c.json("budget_json")?,
        usage: c.json("usage_json")?,
        run_root_head: c.opt_id("run_root_head")?,
        code_tree_oid: c.opt_id("code_tree_oid")?,
        current_spec_file_hashes: c.json("current_spec_file_hashes_json")?,
        ticket_builders: c.json("ticket_builders_json")?,
        unreviewed_commits: c.uint("unreviewed_commits")?,
        changed_file_count: c.uint("changed_file_count")?,
        completed_council_fix_rounds: c.uint("completed_council_fix_rounds")?,
        cli_override_reason: c.opt_text("cli_override_reason")?,
        verify_sandbox_override: c.opt_en("verify_sandbox_override")?,
        next_decision_seq: c.uint("next_decision_seq")?,
        next_council_seq: c.uint("next_council_seq")?,
        held: c.json("held_json")?,
        step_reruns: c.json("step_reruns_json")?,
        model_reassignments: c.json("model_reassignments_json")?,
        models_override: c.opt_json("models_override_json")?,
        reduced_councils: c.json("reduced_councils_json")?,
        baseline: c.json("baseline_json")?,
        pre_split_tickets: c.opt_json("pre_split_tickets_json")?,
        initial_max_turns_per_worker: c.opt_uint("initial_max_turns_per_worker")?,
        peak_member_turns: c.uint("peak_member_turns")?,
        unreported_cost_turns: c.uint("unreported_cost_turns")?,
    };
    Ok((snap, c.opt_text("active_council_id")?))
}

fn ticket_from_row(row: &Row<'_>) -> Result<Ticket, StoreError> {
    let c = Cols::new(row, "tickets");
    Ok(Ticket {
        id: c.id("id")?,
        title: c.text("title")?,
        goal: c.text("goal")?,
        state: c.en("state")?,
        owned_paths: c.json("owned_paths")?,
        depends_on: c.json("depends_on")?,
        acceptance_scenarios: c.json("acceptance_scenarios_json")?,
        base_sha: c.opt_id("base_sha")?,
        head_sha: c.opt_id("head_sha")?,
        merged_sha: c.opt_id("merged_sha")?,
        revision_count: c.uint("revision_count")?,
    })
}

fn spec_from_row(row: &Row<'_>) -> Result<SpecRecord, StoreError> {
    let c = Cols::new(row, "specs");
    let verdict = match (
        c.opt_en("correctness")?,
        c.opt_en("simplicity")?,
        c.opt_en("scope_fit")?,
        c.opt_id("reviewer")?,
        c.opt_text("reviewed_at")?,
    ) {
        (None, None, None, None, None) => None,
        (Some(correctness), Some(simplicity), Some(scope_fit), Some(reviewer), Some(at)) => {
            Some(SpecVerdict {
                correctness,
                simplicity,
                scope_fit,
                reviewer,
                reviewed_at_utc: at,
            })
        }
        _ => return Err(c.corrupt("correctness", "spec verdict columns are partially NULL")),
    };
    Ok(SpecRecord {
        id: c.id("id")?,
        ticket_id: c.id("ticket_id")?,
        version: c.uint("version")?,
        author: c.id("author")?,
        commit_sha: c.id("commit_sha")?,
        test_paths: c.json("test_paths")?,
        non_goals: c.json("non_goals")?,
        locked_hashes: c.json("locked_hashes")?,
        state: c.en("state")?,
        red_test: c.opt_json("red_test_json")?,
        verdict,
    })
}

fn proof_from_row(row: &Row<'_>) -> Result<ProofRecord, StoreError> {
    let c = Cols::new(row, "proofs");
    Ok(ProofRecord {
        ticket_id: c.opt_id("ticket_id")?,
        kind: c.en("kind")?,
        commit_sha: c.id("commit_sha")?,
        code_tree_oid: c.id("code_tree_oid")?,
        actor: c.id("actor")?,
        passed: c.bool("passed")?,
        status: c.en("status")?,
        summary: c.text("summary")?,
        output: c.opt_text("output")?,
        duration_ms: c.uint("duration_ms")?,
        env_keys: c.json("env_keys_json")?,
        inherited_from_baseline: c.bool("inherited_from_baseline")?,
        created_at_utc: c.text("created_at")?,
    })
}

fn card_from_row(row: &Row<'_>) -> Result<DecisionCard, StoreError> {
    let c = Cols::new(row, "decision_cards");
    Ok(DecisionCard {
        id: c.id("id")?,
        run_id: c.id("run_id")?,
        kind: c.en("kind")?,
        gate_id: c.opt_text("gate_id")?,
        code_tree_oid: c.opt_id("code_tree_oid")?,
        title: c.text("title")?,
        body: c.text("body")?,
        options: c.json("options_json")?,
        status: c.en("status")?,
        resolution_choice: c.opt_text("resolution_choice")?,
        resolution_note: c.opt_text("resolution_note")?,
        reruns: c.json("reruns_json")?,
    })
}
