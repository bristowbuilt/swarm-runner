//! `HubStore`: the global `hub.db` (repos, runs, decision cards, PR babysitters).

mod admission;

use std::path::Path;

use rusqlite::{Connection, Row, params};
use swarm_core::ids::{RepoId, RunId};
use swarm_core::scheduler::RunState;
use swarm_core::types::UsageMetrics;

use crate::codec::{Cols, enc, int, query_all, query_opt, real};
use crate::db::{DEFAULT_READ_POOL_SIZE, Db};
use crate::error::StoreError;
use crate::migrations::{HUB_MIGRATIONS, SchemaSpec};
use crate::models::{HubRepoEntry, HubRunEntry};

/// Async handle to `hub.db`; clones share one writer thread and read pool.
#[derive(Debug, Clone)]
pub struct HubStore {
    pub(crate) db: Db,
}

const REPO_COLS: &str = "id, name, path, default_base_branch, github_enabled, \
    auto_land_pr, auto_babysit_pr, created_at";
const RUN_COLS: &str = "id, repo_id, title, goal, rigour, state, base_branch, base_sha, \
    run_branch, run_root_path, max_cost_usd, max_turns_per_worker, total_input_tokens, \
    total_output_tokens, total_cost_usd, unreported_cost_turns, created_at, updated_at, \
    finished_at, applied_at";

impl HubStore {
    /// Opens (creating parent dirs and the file if needed) and migrates `hub.db`.
    pub async fn open(path: impl AsRef<Path>) -> Result<Self, StoreError> {
        Self::open_with_readers(path, DEFAULT_READ_POOL_SIZE).await
    }

    /// Like `open`, with an explicit read-only WAL pool size (minimum 1).
    pub async fn open_with_readers(
        path: impl AsRef<Path>,
        read_pool_size: usize,
    ) -> Result<Self, StoreError> {
        let db = Db::open(
            path.as_ref(),
            SchemaSpec::Migrations(HUB_MIGRATIONS),
            read_pool_size,
        )
        .await?;
        Ok(Self { db })
    }

    pub async fn register_repo(&self, repo: &HubRepoEntry) -> Result<(), StoreError> {
        let repo = repo.clone();
        self.db
            .write(move |conn| {
                conn.execute(
                    &format!(
                        "INSERT INTO repos ({REPO_COLS}) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)"
                    ),
                    params![
                        repo.id.as_str(),
                        repo.name,
                        repo.path,
                        repo.default_base_branch,
                        repo.github_enabled,
                        repo.auto_land_pr,
                        repo.auto_babysit_pr,
                        repo.created_at_utc,
                    ],
                )?;
                Ok(())
            })
            .await
    }

    pub async fn get_repo(&self, id: &RepoId) -> Result<Option<HubRepoEntry>, StoreError> {
        let id = id.as_str().to_owned();
        self.db
            .read(move |conn| {
                let sql = format!("SELECT {REPO_COLS} FROM repos WHERE id = ?1");
                query_opt(conn, &sql, [id], repo_from_row)
            })
            .await
    }

    pub async fn get_repo_by_path(&self, path: &str) -> Result<Option<HubRepoEntry>, StoreError> {
        let path = path.to_owned();
        self.db
            .read(move |conn| {
                let sql = format!("SELECT {REPO_COLS} FROM repos WHERE path = ?1");
                query_opt(conn, &sql, [path], repo_from_row)
            })
            .await
    }

    pub async fn list_repos(&self) -> Result<Vec<HubRepoEntry>, StoreError> {
        self.db
            .read(|conn| {
                let sql = format!("SELECT {REPO_COLS} FROM repos ORDER BY created_at, rowid");
                query_all(conn, &sql, [], repo_from_row)
            })
            .await
    }

    pub async fn update_repo_settings(
        &self,
        id: &RepoId,
        default_base_branch: &str,
        github_enabled: bool,
    ) -> Result<(), StoreError> {
        let (id, branch) = (id.as_str().to_owned(), default_base_branch.to_owned());
        self.db
            .write(move |conn| {
                let changed = conn.execute(
                    "UPDATE repos SET default_base_branch = ?2, github_enabled = ?3 WHERE id = ?1",
                    params![id, branch, github_enabled],
                )?;
                expect_one(changed, "repo", id)
            })
            .await
    }

    pub async fn update_repo(
        &self,
        id: &RepoId,
        default_base_branch: &str,
        github_enabled: bool,
        auto_land_pr: bool,
        auto_babysit_pr: bool,
    ) -> Result<(), StoreError> {
        let (id, branch) = (id.as_str().to_owned(), default_base_branch.to_owned());
        self.db
            .write(move |conn| {
                let changed = conn.execute(
                    "UPDATE repos SET default_base_branch = ?2, github_enabled = ?3, \
                     auto_land_pr = ?4, auto_babysit_pr = ?5 WHERE id = ?1",
                    params![id, branch, github_enabled, auto_land_pr, auto_babysit_pr],
                )?;
                expect_one(changed, "repo", id)
            })
            .await
    }

    /// Deletes a repo and (via `ON DELETE CASCADE`) its runs, cards, and babysitters.
    pub async fn delete_repo(&self, id: &RepoId) -> Result<(), StoreError> {
        let id = id.as_str().to_owned();
        self.db
            .write(move |conn| {
                let changed = conn.execute("DELETE FROM repos WHERE id = ?1", [&id])?;
                expect_one(changed, "repo", id)
            })
            .await
    }

    pub async fn create_run(&self, run: &HubRunEntry) -> Result<(), StoreError> {
        let run = run.clone();
        self.db.write(move |conn| insert_run(conn, &run)).await
    }

    pub async fn get_run(&self, id: &RunId) -> Result<Option<HubRunEntry>, StoreError> {
        let id = id.as_str().to_owned();
        self.db
            .read(move |conn| {
                let sql = format!("SELECT {RUN_COLS} FROM runs WHERE id = ?1");
                query_opt(conn, &sql, [id], run_from_row)
            })
            .await
    }

    pub async fn list_runs(
        &self,
        repo_id: Option<&RepoId>,
    ) -> Result<Vec<HubRunEntry>, StoreError> {
        let repo_id = repo_id.map(|r| r.as_str().to_owned());
        self.db
            .read(move |conn| {
                let sql = format!(
                    "SELECT {RUN_COLS} FROM runs WHERE ?1 IS NULL OR repo_id = ?1 \
                     ORDER BY created_at, rowid"
                );
                query_all(conn, &sql, [repo_id], run_from_row)
            })
            .await
    }

    /// Number of non-terminal runs (`state` not `Completed` or `Cancelled`).
    pub async fn count_active_runs(&self) -> Result<usize, StoreError> {
        let completed = enc(&RunState::Completed)?;
        let cancelled = enc(&RunState::Cancelled)?;
        self.db
            .read(move |conn| {
                let count: i64 = conn.query_row(
                    "SELECT COUNT(*) FROM runs WHERE state NOT IN (?1, ?2)",
                    params![completed, cancelled],
                    |row| row.get(0),
                )?;
                usize::try_from(count).map_err(|err| StoreError::CorruptRow {
                    table: "runs",
                    column: "count",
                    detail: format!("{count}: {err}"),
                })
            })
            .await
    }

    /// Sets the run state; entering a terminal state stamps `finished_at`.
    pub async fn update_run_state(
        &self,
        id: &RunId,
        state: RunState,
        updated_at_utc: &str,
    ) -> Result<(), StoreError> {
        let (id, updated) = (id.as_str().to_owned(), updated_at_utc.to_owned());
        let finished = state.is_terminal().then(|| updated.clone());
        let state = enc(&state)?;
        self.db
            .write(move |conn| {
                let changed = conn.execute(
                    "UPDATE runs SET state = ?2, updated_at = ?3, finished_at = ?4 WHERE id = ?1",
                    params![id, state, updated, finished],
                )?;
                expect_one(changed, "run", id)
            })
            .await
    }

    /// Records the run's cumulative token and cost totals.
    pub async fn update_run_usage(
        &self,
        id: &RunId,
        usage: &UsageMetrics,
        updated_at_utc: &str,
    ) -> Result<(), StoreError> {
        let (id, updated) = (id.as_str().to_owned(), updated_at_utc.to_owned());
        let input = int(usage.input_tokens, "total_input_tokens")?;
        let output = int(usage.output_tokens, "total_output_tokens")?;
        let cost = real(usage.cost_usd, "total_cost_usd")?;
        self.db
            .write(move |conn| {
                let changed = conn.execute(
                    "UPDATE runs SET total_input_tokens = ?2, total_output_tokens = ?3, \
                     total_cost_usd = ?4, updated_at = ?5 WHERE id = ?1",
                    params![id, input, output, cost, updated],
                )?;
                expect_one(changed, "run", id)
            })
            .await
    }

    /// Records how many turns in the run completed without a provider-reported USD cost.
    pub async fn update_run_unreported_cost_turns(
        &self,
        id: &RunId,
        unreported_cost_turns: u32,
        updated_at_utc: &str,
    ) -> Result<(), StoreError> {
        let (id, updated) = (id.as_str().to_owned(), updated_at_utc.to_owned());
        self.db
            .write(move |conn| {
                let changed = conn.execute(
                    "UPDATE runs SET unreported_cost_turns = ?2, updated_at = ?3 WHERE id = ?1",
                    params![id, unreported_cost_turns, updated],
                )?;
                expect_one(changed, "run", id)
            })
            .await
    }

    /// Stamps `applied_at` once the run branch has landed on the repo's base branch.
    pub async fn mark_run_applied(
        &self,
        id: &RunId,
        applied_at_utc: &str,
    ) -> Result<(), StoreError> {
        let (id, applied) = (id.as_str().to_owned(), applied_at_utc.to_owned());
        self.db
            .write(move |conn| {
                let changed = conn.execute(
                    "UPDATE runs SET applied_at = COALESCE(applied_at, ?2),
                        updated_at = CASE WHEN applied_at IS NULL THEN ?2 ELSE updated_at END
                     WHERE id = ?1",
                    params![id, applied],
                )?;
                expect_one(changed, "run", id)
            })
            .await
    }

    pub async fn update_run_budget(
        &self,
        id: &RunId,
        max_cost_usd: Option<f64>,
        max_turns_per_worker: u32,
        updated_at_utc: &str,
    ) -> Result<(), StoreError> {
        let (id, updated) = (id.as_str().to_owned(), updated_at_utc.to_owned());
        let cap = valid_cap(max_cost_usd)?;
        self.db
            .write(move |conn| {
                let changed = conn.execute(
                    "UPDATE runs SET max_cost_usd = ?2, max_turns_per_worker = ?3, \
                     updated_at = ?4 WHERE id = ?1",
                    params![id, cap, max_turns_per_worker, updated],
                )?;
                expect_one(changed, "run", id)
            })
            .await
    }
}

fn valid_cap(cap: Option<f64>) -> Result<Option<f64>, StoreError> {
    swarm_core::config::validate_cost_cap(cap)
        .map_err(|err| StoreError::ConstraintViolation(err.to_string()))
}

pub(crate) fn expect_one(
    changed: usize,
    entity: &'static str,
    id: impl Into<String>,
) -> Result<(), StoreError> {
    if changed == 0 {
        return Err(StoreError::not_found(entity, id));
    }
    Ok(())
}

fn insert_run(conn: &Connection, run: &HubRunEntry) -> Result<(), StoreError> {
    conn.execute(
        &format!(
            "INSERT INTO runs ({RUN_COLS}) VALUES \
             (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20)"
        ),
        params![
            run.id.as_str(),
            run.repo_id.as_str(),
            run.title,
            run.goal,
            enc(&run.rigour)?,
            enc(&run.state)?,
            run.base_branch,
            run.base_sha.as_str(),
            run.run_branch,
            run.run_root_path,
            valid_cap(run.max_cost_usd)?,
            run.max_turns_per_worker,
            int(run.total_input_tokens, "total_input_tokens")?,
            int(run.total_output_tokens, "total_output_tokens")?,
            real(run.total_cost_usd, "total_cost_usd")?,
            run.unreported_cost_turns,
            run.created_at_utc,
            run.updated_at_utc,
            run.finished_at_utc,
            run.applied_at_utc,
        ],
    )?;
    Ok(())
}

fn repo_from_row(row: &Row<'_>) -> Result<HubRepoEntry, StoreError> {
    let c = Cols::new(row, "repos");
    Ok(HubRepoEntry {
        id: c.id("id")?,
        name: c.text("name")?,
        path: c.text("path")?,
        default_base_branch: c.text("default_base_branch")?,
        github_enabled: c.bool("github_enabled")?,
        auto_land_pr: c.bool("auto_land_pr")?,
        auto_babysit_pr: c.bool("auto_babysit_pr")?,
        created_at_utc: c.text("created_at")?,
    })
}

fn run_from_row(row: &Row<'_>) -> Result<HubRunEntry, StoreError> {
    let c = Cols::new(row, "runs");
    Ok(HubRunEntry {
        id: c.id("id")?,
        repo_id: c.id("repo_id")?,
        title: c.text("title")?,
        goal: c.text("goal")?,
        rigour: c.en("rigour")?,
        state: c.en("state")?,
        base_branch: c.text("base_branch")?,
        base_sha: c.id("base_sha")?,
        run_branch: c.text("run_branch")?,
        run_root_path: c.text("run_root_path")?,
        max_cost_usd: c.opt_real("max_cost_usd")?,
        max_turns_per_worker: c.uint("max_turns_per_worker")?,
        total_input_tokens: c.uint("total_input_tokens")?,
        total_output_tokens: c.uint("total_output_tokens")?,
        total_cost_usd: c.opt_real("total_cost_usd")?,
        unreported_cost_turns: c.uint("unreported_cost_turns")?,
        created_at_utc: c.text("created_at")?,
        updated_at_utc: c.text("updated_at")?,
        finished_at_utc: c.opt_text("finished_at")?,
        applied_at_utc: c.opt_text("applied_at")?,
    })
}
