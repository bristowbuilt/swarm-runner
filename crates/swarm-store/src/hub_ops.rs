//! `HubStore` decision cards (keyed by `(run_id, card_id)`) and PR babysitters.

use rusqlite::{OptionalExtension, Row, params};
use swarm_core::gates::{DecisionCard, DecisionStatus};
use swarm_core::ids::{DecisionCardId, RunId};

use crate::codec::{Cols, enc, int, json, query_all, query_opt};
use crate::error::StoreError;
use crate::hub::{HubStore, expect_one};
use crate::models::{HubDecisionEntry, PrBabysitterRecord};

const CARD_COLS: &str = "run_id, id, kind, gate_id, code_tree_oid, title, body, options_json, \
    status, resolution_choice, resolution_note, created_at, resolved_at, reruns_json";
const PR_COLS: &str = "id, repo_id, run_id, pr_number, head_sha, base_branch, state, \
    fix_rounds_used, max_fix_rounds, last_error, updated_at";

impl HubStore {
    /// Inserts or refreshes a card; `created_at` is kept from the first insert.
    pub async fn upsert_decision_card(
        &self,
        card: &DecisionCard,
        created_at_utc: &str,
    ) -> Result<(), StoreError> {
        let (card, created) = (card.clone(), created_at_utc.to_owned());
        self.db
            .write(move |conn| {
                conn.execute(
                    &format!(
                        "INSERT INTO decision_cards ({CARD_COLS}) VALUES \
                         (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, NULL, ?13) \
                         ON CONFLICT(run_id, id) DO UPDATE SET kind = excluded.kind, \
                         gate_id = excluded.gate_id, code_tree_oid = excluded.code_tree_oid, \
                         title = excluded.title, body = excluded.body, \
                         options_json = excluded.options_json, status = excluded.status, \
                         resolution_choice = excluded.resolution_choice, \
                         resolution_note = excluded.resolution_note, \
                         reruns_json = excluded.reruns_json"
                    ),
                    params![
                        card.run_id.as_str(),
                        card.id.as_str(),
                        enc(&card.kind)?,
                        card.gate_id,
                        card.code_tree_oid
                            .as_ref()
                            .map(swarm_core::ids::TreeOid::as_str),
                        card.title,
                        card.body,
                        json(&card.options)?,
                        enc(&card.status)?,
                        card.resolution_choice,
                        card.resolution_note,
                        created,
                        json(&card.reruns)?,
                    ],
                )?;
                Ok(())
            })
            .await
    }

    /// Resolves a `Pending` card exactly once. Resolving to `Pending`, or a card
    /// that is already resolved, is a `ConstraintViolation`.
    pub async fn resolve_decision_card(
        &self,
        run_id: &RunId,
        card_id: &DecisionCardId,
        status: DecisionStatus,
        choice: Option<&str>,
        note: Option<&str>,
        resolved_at_utc: &str,
    ) -> Result<(), StoreError> {
        if status == DecisionStatus::Pending {
            return Err(StoreError::ConstraintViolation(
                "a decision card cannot be resolved to pending".to_owned(),
            ));
        }
        let (run, card) = (run_id.as_str().to_owned(), card_id.as_str().to_owned());
        let (choice, note) = (choice.map(str::to_owned), note.map(str::to_owned));
        let (status, resolved) = (enc(&status)?, resolved_at_utc.to_owned());
        let pending = enc(&DecisionStatus::Pending)?;
        self.db
            .write(move |conn| {
                let changed = conn.execute(
                    "UPDATE decision_cards SET status = ?3, resolution_choice = ?4, \
                     resolution_note = ?5, resolved_at = ?6 \
                     WHERE run_id = ?1 AND id = ?2 AND status = ?7",
                    params![run, card, status, choice, note, resolved, pending],
                )?;
                if changed == 1 {
                    return Ok(());
                }
                let current: Option<String> = conn
                    .query_row(
                        "SELECT status FROM decision_cards WHERE run_id = ?1 AND id = ?2",
                        [&run, &card],
                        |row| row.get(0),
                    )
                    .optional()?;
                match current {
                    Some(current) => Err(StoreError::ConstraintViolation(format!(
                        "decision card '{run}/{card}' is already {current}"
                    ))),
                    None => Err(StoreError::not_found(
                        "decision_card",
                        format!("{run}/{card}"),
                    )),
                }
            })
            .await
    }

    pub async fn get_decision(
        &self,
        run_id: &RunId,
        card_id: &DecisionCardId,
    ) -> Result<Option<HubDecisionEntry>, StoreError> {
        let (run, card) = (run_id.as_str().to_owned(), card_id.as_str().to_owned());
        self.db
            .read(move |conn| {
                let sql =
                    format!("SELECT {CARD_COLS} FROM decision_cards WHERE run_id = ?1 AND id = ?2");
                query_opt(conn, &sql, [run, card], card_from_row)
            })
            .await
    }

    pub async fn list_decisions(
        &self,
        run_id: Option<&RunId>,
    ) -> Result<Vec<HubDecisionEntry>, StoreError> {
        let run = run_id.map(|r| r.as_str().to_owned());
        self.db
            .read(move |conn| {
                let sql = format!(
                    "SELECT {CARD_COLS} FROM decision_cards WHERE ?1 IS NULL OR run_id = ?1 \
                     ORDER BY created_at, rowid"
                );
                query_all(conn, &sql, [run], card_from_row)
            })
            .await
    }

    pub async fn upsert_pr_babysitter(&self, rec: &PrBabysitterRecord) -> Result<(), StoreError> {
        let rec = rec.clone();
        self.db
            .write(move |conn| {
                conn.execute(
                    &format!(
                        "INSERT INTO pr_babysitters ({PR_COLS}) VALUES \
                         (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11) \
                         ON CONFLICT(id) DO UPDATE SET repo_id = excluded.repo_id, \
                         run_id = excluded.run_id, pr_number = excluded.pr_number, \
                         head_sha = excluded.head_sha, base_branch = excluded.base_branch, \
                         state = excluded.state, fix_rounds_used = excluded.fix_rounds_used, \
                         max_fix_rounds = excluded.max_fix_rounds, \
                         last_error = excluded.last_error, updated_at = excluded.updated_at"
                    ),
                    params![
                        rec.id,
                        rec.repo_id.as_str(),
                        rec.run_id.as_ref().map(swarm_core::ids::RunId::as_str),
                        int(rec.pr_number, "pr_number")?,
                        rec.head_sha.as_str(),
                        rec.base_branch,
                        enc(&rec.state)?,
                        rec.fix_rounds_used,
                        rec.max_fix_rounds,
                        rec.last_error,
                        rec.updated_at_utc,
                    ],
                )?;
                Ok(())
            })
            .await
    }

    pub async fn get_pr_babysitter(
        &self,
        id: &str,
    ) -> Result<Option<PrBabysitterRecord>, StoreError> {
        let id = id.to_owned();
        self.db
            .read(move |conn| {
                let sql = format!("SELECT {PR_COLS} FROM pr_babysitters WHERE id = ?1");
                query_opt(conn, &sql, [id], pr_from_row)
            })
            .await
    }

    pub async fn list_pr_babysitters(&self) -> Result<Vec<PrBabysitterRecord>, StoreError> {
        self.db
            .read(|conn| {
                let sql = format!("SELECT {PR_COLS} FROM pr_babysitters ORDER BY rowid");
                query_all(conn, &sql, [], pr_from_row)
            })
            .await
    }

    pub async fn delete_pr_babysitter(&self, id: &str) -> Result<(), StoreError> {
        let id = id.to_owned();
        self.db
            .write(move |conn| {
                let changed = conn.execute("DELETE FROM pr_babysitters WHERE id = ?1", [&id])?;
                expect_one(changed, "pr_babysitter", id)
            })
            .await
    }
}

fn card_from_row(row: &Row<'_>) -> Result<HubDecisionEntry, StoreError> {
    let c = Cols::new(row, "decision_cards");
    Ok(HubDecisionEntry {
        card: DecisionCard {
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
        },
        created_at_utc: c.text("created_at")?,
        resolved_at_utc: c.opt_text("resolved_at")?,
    })
}

fn pr_from_row(row: &Row<'_>) -> Result<PrBabysitterRecord, StoreError> {
    let c = Cols::new(row, "pr_babysitters");
    Ok(PrBabysitterRecord {
        id: c.text("id")?,
        repo_id: c.id("repo_id")?,
        run_id: c.opt_id("run_id")?,
        pr_number: c.uint("pr_number")?,
        head_sha: c.id("head_sha")?,
        base_branch: c.text("base_branch")?,
        state: c.en("state")?,
        fix_rounds_used: c.uint("fix_rounds_used")?,
        max_fix_rounds: c.uint("max_fix_rounds")?,
        last_error: c.opt_text("last_error")?,
        updated_at_utc: c.text("updated_at")?,
    })
}
mod resources;
