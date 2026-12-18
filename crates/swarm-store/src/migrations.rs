//! Explicit numbered `PRAGMA user_version` migrations for `hub.db` and `run.db`.
//!
//! Each slice entry is one migration step; entry `i` upgrades `user_version`
//! from `i` to `i + 1`. Append new steps, never edit shipped ones.

use rusqlite::Connection;

use crate::error::StoreError;

/// `hub.db` migrations (current version = `HUB_MIGRATIONS.len()`).
pub(crate) const HUB_MIGRATIONS: &[&str] = &[HUB_V1, HUB_V2];

/// `run.db` migrations (current version = `RUN_MIGRATIONS.len()`).
pub(crate) const RUN_MIGRATIONS: &[&str] = &[
    RUN_V1, RUN_V2, RUN_V3, RUN_V4, RUN_V5, RUN_V6, RUN_V7, RUN_V8, RUN_V9, RUN_V10, RUN_V11,
    RUN_V12,
];

const HUB_V1: &str = "
CREATE TABLE repos (
    id TEXT PRIMARY KEY,
    name TEXT NOT NULL,
    path TEXT NOT NULL UNIQUE,
    default_base_branch TEXT NOT NULL,
    github_enabled INTEGER NOT NULL DEFAULT 0,
    created_at TEXT NOT NULL
);
CREATE TABLE runs (
    id TEXT PRIMARY KEY,
    repo_id TEXT NOT NULL REFERENCES repos(id) ON DELETE CASCADE,
    title TEXT NOT NULL,
    goal TEXT NOT NULL,
    rigour TEXT NOT NULL,
    state TEXT NOT NULL,
    base_branch TEXT NOT NULL,
    base_sha TEXT NOT NULL,
    run_branch TEXT NOT NULL,
    run_root_path TEXT NOT NULL,
    max_cost_usd REAL,
    max_turns_per_worker INTEGER NOT NULL,
    total_input_tokens INTEGER NOT NULL DEFAULT 0,
    total_output_tokens INTEGER NOT NULL DEFAULT 0,
    total_cost_usd REAL,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    finished_at TEXT,
    applied_at TEXT
);
CREATE INDEX idx_runs_repo ON runs(repo_id);
CREATE TABLE decision_cards (
    run_id TEXT NOT NULL REFERENCES runs(id) ON DELETE CASCADE,
    id TEXT NOT NULL,
    kind TEXT NOT NULL,
    gate_id TEXT,
    code_tree_oid TEXT,
    title TEXT NOT NULL,
    body TEXT NOT NULL,
    options_json TEXT NOT NULL,
    status TEXT NOT NULL,
    resolution_choice TEXT,
    resolution_note TEXT,
    created_at TEXT NOT NULL,
    resolved_at TEXT,
    PRIMARY KEY (run_id, id)
);
CREATE TABLE pr_babysitters (
    id TEXT PRIMARY KEY,
    repo_id TEXT NOT NULL REFERENCES repos(id) ON DELETE CASCADE,
    run_id TEXT REFERENCES runs(id) ON DELETE SET NULL,
    pr_number INTEGER NOT NULL,
    head_sha TEXT NOT NULL,
    base_branch TEXT NOT NULL,
    state TEXT NOT NULL,
    fix_rounds_used INTEGER NOT NULL DEFAULT 0,
    max_fix_rounds INTEGER NOT NULL,
    last_error TEXT,
    updated_at TEXT NOT NULL
);
";

/// The steps an environment-fault card re-runs on approval.
const HUB_V2: &str = "
ALTER TABLE decision_cards ADD COLUMN reruns_json TEXT NOT NULL DEFAULT '[]';
";

const RUN_V1: &str = "
CREATE TABLE run_meta (
    singleton_id INTEGER PRIMARY KEY CHECK (singleton_id = 1),
    run_id TEXT NOT NULL,
    repo_id TEXT NOT NULL,
    rigour TEXT NOT NULL,
    state TEXT NOT NULL,
    paused_from TEXT,
    pause_reason TEXT,
    required_project_checks_json TEXT NOT NULL,
    healthy_families_json TEXT NOT NULL,
    budget_json TEXT NOT NULL,
    usage_json TEXT NOT NULL,
    run_root_head TEXT,
    code_tree_oid TEXT,
    unreviewed_commits INTEGER NOT NULL DEFAULT 0,
    changed_file_count INTEGER NOT NULL DEFAULT 0,
    cli_override_reason TEXT,
    current_spec_file_hashes_json TEXT NOT NULL,
    ticket_builders_json TEXT NOT NULL,
    completed_council_fix_rounds INTEGER NOT NULL DEFAULT 0,
    next_decision_seq INTEGER NOT NULL DEFAULT 1,
    next_council_seq INTEGER NOT NULL DEFAULT 1,
    active_council_id TEXT
);
CREATE TABLE tickets (
    id TEXT PRIMARY KEY,
    ord INTEGER NOT NULL,
    title TEXT NOT NULL,
    goal TEXT NOT NULL,
    state TEXT NOT NULL,
    owned_paths TEXT NOT NULL,
    depends_on TEXT NOT NULL,
    base_sha TEXT,
    head_sha TEXT,
    merged_sha TEXT,
    revision_count INTEGER NOT NULL DEFAULT 0,
    updated_at TEXT NOT NULL
);
CREATE TABLE members (
    name TEXT PRIMARY KEY,
    role TEXT NOT NULL,
    verifier_lens TEXT,
    blinded INTEGER NOT NULL DEFAULT 0,
    ticket_id TEXT REFERENCES tickets(id) ON DELETE SET NULL,
    provider TEXT NOT NULL,
    model TEXT NOT NULL,
    worktree_path TEXT,
    state TEXT NOT NULL,
    session_id TEXT,
    turns_used INTEGER NOT NULL DEFAULT 0,
    auth_token TEXT NOT NULL UNIQUE
);
CREATE TABLE specs (
    id TEXT PRIMARY KEY,
    ord INTEGER NOT NULL,
    ticket_id TEXT NOT NULL REFERENCES tickets(id) ON DELETE CASCADE,
    version INTEGER NOT NULL DEFAULT 1,
    author TEXT NOT NULL,
    commit_sha TEXT NOT NULL,
    test_paths TEXT NOT NULL,
    non_goals TEXT NOT NULL,
    red_test_json TEXT,
    locked_hashes TEXT NOT NULL,
    state TEXT NOT NULL,
    correctness TEXT,
    simplicity TEXT,
    scope_fit TEXT,
    reviewer TEXT,
    reviewed_at TEXT,
    updated_at TEXT NOT NULL
);
CREATE TABLE proofs (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    ticket_id TEXT REFERENCES tickets(id) ON DELETE CASCADE,
    kind TEXT NOT NULL,
    commit_sha TEXT NOT NULL,
    code_tree_oid TEXT NOT NULL,
    actor TEXT NOT NULL,
    passed INTEGER NOT NULL,
    summary TEXT NOT NULL,
    created_at TEXT NOT NULL
);
CREATE TABLE decision_cards (
    id TEXT PRIMARY KEY,
    ord INTEGER NOT NULL,
    run_id TEXT NOT NULL,
    kind TEXT NOT NULL,
    gate_id TEXT,
    code_tree_oid TEXT,
    title TEXT NOT NULL,
    body TEXT NOT NULL,
    options_json TEXT NOT NULL,
    status TEXT NOT NULL,
    resolution_choice TEXT,
    resolution_note TEXT
);
CREATE TABLE council_rounds (
    id TEXT PRIMARY KEY,
    ord INTEGER NOT NULL,
    head_sha TEXT NOT NULL,
    code_tree_oid TEXT NOT NULL,
    fix_round INTEGER NOT NULL DEFAULT 0,
    max_fix_rounds INTEGER NOT NULL DEFAULT 1,
    degraded_single_family INTEGER NOT NULL DEFAULT 0,
    status TEXT NOT NULL,
    expected_judges_json TEXT NOT NULL,
    submitted_judges_json TEXT NOT NULL,
    created_at TEXT NOT NULL
);
CREATE TABLE council_findings (
    row_id INTEGER PRIMARY KEY AUTOINCREMENT,
    round_id TEXT NOT NULL REFERENCES council_rounds(id) ON DELETE CASCADE,
    finding_id TEXT NOT NULL,
    judge_member TEXT NOT NULL,
    judge_family TEXT NOT NULL,
    severity TEXT NOT NULL,
    file_path TEXT NOT NULL,
    summary TEXT NOT NULL,
    audit_verdict TEXT,
    audit_note TEXT,
    auditor TEXT
);
CREATE INDEX idx_council_findings_round ON council_findings(round_id);
CREATE TABLE turn_usage (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    member_name TEXT NOT NULL,
    ticket_id TEXT,
    provider TEXT NOT NULL,
    model TEXT NOT NULL,
    input_tokens INTEGER NOT NULL DEFAULT 0,
    output_tokens INTEGER NOT NULL DEFAULT 0,
    cache_read_tokens INTEGER NOT NULL DEFAULT 0,
    cost_usd REAL,
    duration_ms INTEGER NOT NULL,
    outcome TEXT NOT NULL,
    created_at TEXT NOT NULL
);
CREATE TABLE messages (
    seq INTEGER PRIMARY KEY AUTOINCREMENT,
    channel TEXT NOT NULL,
    sender TEXT NOT NULL,
    body TEXT NOT NULL,
    created_at TEXT NOT NULL
);
CREATE INDEX idx_messages_channel ON messages(channel, seq);
CREATE TABLE events (
    seq INTEGER PRIMARY KEY AUTOINCREMENT,
    kind TEXT NOT NULL,
    payload_json TEXT NOT NULL,
    created_at TEXT NOT NULL
);
";

const RUN_V2: &str = "
ALTER TABLE members ADD COLUMN session_cost_usd REAL NOT NULL DEFAULT 0.0;
";

const RUN_V3: &str = "
ALTER TABLE tickets ADD COLUMN acceptance_scenarios_json TEXT NOT NULL DEFAULT '[]';
";

const RUN_V4: &str = "
ALTER TABLE run_meta ADD COLUMN verify_sandbox_override TEXT;
";

/// Step records: a check's output and duration, a turn's role and final text.
const RUN_V5: &str = "
ALTER TABLE proofs ADD COLUMN output TEXT;
ALTER TABLE proofs ADD COLUMN duration_ms INTEGER NOT NULL DEFAULT 0;
ALTER TABLE turn_usage ADD COLUMN role TEXT;
ALTER TABLE turn_usage ADD COLUMN final_text TEXT NOT NULL DEFAULT '';
";

/// A proof's status (its failure kind): older rows only knew passed or failed.
const RUN_V6: &str = "
ALTER TABLE proofs ADD COLUMN status TEXT NOT NULL DEFAULT 'failed';
UPDATE proofs SET status = 'passed' WHERE passed = 1;
";

/// What a pause holds: the work results produced while paused, and the steps each
/// environment-fault card re-runs, so both survive a Hub restart.
const RUN_V7: &str = "
ALTER TABLE run_meta ADD COLUMN held_json TEXT NOT NULL DEFAULT '[]';
ALTER TABLE decision_cards ADD COLUMN reruns_json TEXT NOT NULL DEFAULT '[]';
";

/// Handler controls: per-step re-run records, runtime model reassignments, and reduced
/// council records / dropped judges, so all adjustments survive a Hub restart.
const RUN_V8: &str = "
ALTER TABLE run_meta ADD COLUMN step_reruns_json TEXT NOT NULL DEFAULT '{}';
ALTER TABLE run_meta ADD COLUMN model_reassignments_json TEXT NOT NULL DEFAULT '[]';
ALTER TABLE run_meta ADD COLUMN reduced_councils_json TEXT NOT NULL DEFAULT '[]';
ALTER TABLE council_rounds ADD COLUMN dropped_judges_json TEXT NOT NULL DEFAULT '[]';
";

/// Declared-environment variable names and baseline inheritance on proofs, plus baseline state
/// and held pre-split tickets on `run_meta`.
const RUN_V9: &str = "
ALTER TABLE proofs ADD COLUMN env_keys_json TEXT NOT NULL DEFAULT '[]';
ALTER TABLE proofs ADD COLUMN inherited_from_baseline INTEGER NOT NULL DEFAULT 0;
ALTER TABLE run_meta ADD COLUMN baseline_json TEXT NOT NULL DEFAULT '{\"status\":\"pending\"}';
ALTER TABLE run_meta ADD COLUMN pre_split_tickets_json TEXT;
";

/// Per-judge council review coverage, per-turn review coverage, and bounded provider error text.
const RUN_V10: &str = "
ALTER TABLE council_rounds ADD COLUMN judge_coverage_json TEXT NOT NULL DEFAULT '{}';
ALTER TABLE turn_usage ADD COLUMN error_message TEXT;
ALTER TABLE turn_usage ADD COLUMN review_coverage_json TEXT;
";

/// Initial per-worker turn cap (for the 3x agent ceiling), peak recorded worker turns, and
/// unreported-cost turn count so all three survive a Hub restart.
const RUN_V11: &str = "
ALTER TABLE run_meta ADD COLUMN initial_max_turns_per_worker INTEGER;
ALTER TABLE run_meta ADD COLUMN peak_member_turns INTEGER NOT NULL DEFAULT 0;
ALTER TABLE run_meta ADD COLUMN unreported_cost_turns INTEGER NOT NULL DEFAULT 0;
";

/// Backfills `peak_member_turns` and `unreported_cost_turns` from existing `members` and
/// `turn_usage` rows for runs migrated from pre-v11 databases (never lowering recorded values).
const RUN_V12: &str = "
UPDATE run_meta SET
    peak_member_turns = MAX(
        peak_member_turns,
        COALESCE((SELECT MAX(turns_used) FROM members), 0)
    ),
    unreported_cost_turns = MAX(
        unreported_cost_turns,
        (SELECT COUNT(*) FROM turn_usage
         WHERE (cost_usd IS NULL OR cost_usd < 0)
           AND (outcome = 'completed' OR input_tokens > 0 OR output_tokens > 0 OR duration_ms > 0))
    );
";

/// Applies every pending step in its own transaction; refuses databases written
/// by a newer build (`user_version` above the known step count).
pub(crate) fn migrate(conn: &mut Connection, steps: &[&str]) -> Result<(), StoreError> {
    let current: i64 = conn.pragma_query_value(None, "user_version", |row| row.get(0))?;
    let target = steps.len();
    let applied = usize::try_from(current)
        .ok()
        .filter(|v| *v <= target)
        .ok_or_else(|| {
            StoreError::MigrationFailed(format!(
                "database user_version {current} is not in 0..={target}; refusing to open"
            ))
        })?;
    for (idx, sql) in steps.iter().enumerate().skip(applied) {
        let version = idx + 1;
        let fail = |err: rusqlite::Error| {
            StoreError::MigrationFailed(format!("migration to v{version} failed: {err}"))
        };
        let tx = conn.transaction().map_err(fail)?;
        tx.execute_batch(sql).map_err(fail)?;
        tx.pragma_update(None, "user_version", version)
            .map_err(fail)?;
        tx.commit().map_err(fail)?;
    }
    Ok(())
}
