//! SQLite `PRAGMA user_version` schema setup for `hub.db` (incremental) and `run.db` (single
//! folded schema with additive upgrades from v15).

use rusqlite::Connection;

use crate::error::StoreError;

/// Schema application strategy for one SQLite database.
#[derive(Debug, Clone, Copy)]
pub(crate) enum SchemaSpec {
    /// Incremental numbered migrations (`hub.db`).
    Migrations(&'static [&'static str]),
    /// Single folded schema at `version` (`run.db`); [`RUN_UPGRADES`] bring v15+ up to it.
    Exact { version: usize, sql: &'static str },
}

/// `hub.db` migrations (current version = `HUB_MIGRATIONS.len()`).
pub(crate) const HUB_MIGRATIONS: &[&str] = &[HUB_V1, HUB_V2, HUB_V3, HUB_V4];

/// Current `run.db` schema version.
pub(crate) const RUN_SCHEMA_VERSION: usize = 21;

/// Additive `run.db` upgrades, as (the version it leads to, its SQL), oldest first.
const RUN_UPGRADES: [(usize, &str); 6] = [
    (
        16,
        "ALTER TABLE run_meta ADD COLUMN unresolved_defects_json TEXT NOT NULL DEFAULT '[]';
         ALTER TABLE council_rounds ADD COLUMN scope_disposition TEXT;",
    ),
    (
        17,
        "ALTER TABLE run_meta ADD COLUMN minimum_rigour TEXT;
         ALTER TABLE run_meta ADD COLUMN approval_ref TEXT;
         ALTER TABLE run_meta ADD COLUMN formal_proof_json TEXT;",
    ),
    (
        18,
        "ALTER TABLE run_meta ADD COLUMN delivery_scope_json TEXT;",
    ),
    (
        19,
        "ALTER TABLE run_meta ADD COLUMN spec_exceptions_json TEXT NOT NULL DEFAULT '[]';
         ALTER TABLE run_meta ADD COLUMN repair_attempts_json TEXT NOT NULL DEFAULT '[]';
         ALTER TABLE run_meta ADD COLUMN carried_findings_json TEXT NOT NULL DEFAULT '[]';",
    ),
    (
        20,
        "ALTER TABLE run_meta ADD COLUMN rigour_upgrade_pending INTEGER NOT NULL DEFAULT 0;",
    ),
    (21, RUN_APPROVED_DESIGN),
];

/// Single folded schema spec for `run.db`.
pub(crate) const RUN_SCHEMA_SPEC: SchemaSpec = SchemaSpec::Exact {
    version: RUN_SCHEMA_VERSION,
    sql: RUN_SCHEMA,
};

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

/// Per-repo PR automation toggles (auto-land and auto-babysit).
const HUB_V3: &str = "
ALTER TABLE repos ADD COLUMN auto_land_pr INTEGER NOT NULL DEFAULT 0;
ALTER TABLE repos ADD COLUMN auto_babysit_pr INTEGER NOT NULL DEFAULT 0;
";

/// Cumulative turns with unreported provider cost (`HubRunEntry::unreported_cost_turns`).
const HUB_V4: &str = "
ALTER TABLE runs ADD COLUMN unreported_cost_turns INTEGER NOT NULL DEFAULT 0;
";

const RUN_SCHEMA: &str = "
CREATE TABLE run_meta (
    singleton_id INTEGER PRIMARY KEY CHECK (singleton_id = 1),
    run_id TEXT NOT NULL,
    repo_id TEXT NOT NULL,
    rigour TEXT NOT NULL,
    minimum_rigour TEXT,
    rigour_upgrade_pending INTEGER NOT NULL DEFAULT 0,
    approval_ref TEXT,
    formal_proof_json TEXT,
    delivery_scope_json TEXT,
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
    active_council_id TEXT,
    verify_sandbox_override TEXT,
    held_json TEXT NOT NULL DEFAULT '[]',
    step_reruns_json TEXT NOT NULL DEFAULT '{}',
    model_reassignments_json TEXT NOT NULL DEFAULT '[]',
    models_override_json TEXT,
    reduced_councils_json TEXT NOT NULL DEFAULT '[]',
    baseline_json TEXT NOT NULL DEFAULT '{\"status\":\"pending\"}',
    pre_split_tickets_json TEXT,
    initial_max_turns_per_worker INTEGER,
    peak_member_turns INTEGER NOT NULL DEFAULT 0,
    unreported_cost_turns INTEGER NOT NULL DEFAULT 0,
    spec_brief_json TEXT,
    prev_council_head TEXT,
    prev_council_findings_json TEXT NOT NULL DEFAULT '[]',
    unresolved_defects_json TEXT NOT NULL DEFAULT '[]',
    spec_exceptions_json TEXT NOT NULL DEFAULT '[]',
    repair_attempts_json TEXT NOT NULL DEFAULT '[]',
    carried_findings_json TEXT NOT NULL DEFAULT '[]'
);
CREATE TABLE tickets (
    id TEXT PRIMARY KEY,
    ord INTEGER NOT NULL,
    title TEXT NOT NULL,
    goal TEXT NOT NULL,
    state TEXT NOT NULL,
    owned_paths TEXT NOT NULL,
    depends_on TEXT NOT NULL,
    acceptance_scenarios_json TEXT NOT NULL DEFAULT '[]',
    covers_requirements_json TEXT NOT NULL DEFAULT '[]',
    must_haves_json TEXT NOT NULL DEFAULT '[]',
    reference_files_json TEXT NOT NULL DEFAULT '[]',
    wiring_json TEXT NOT NULL DEFAULT '[]',
    handoff_summary TEXT,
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
    session_cost_usd REAL NOT NULL DEFAULT 0.0,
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
    status TEXT NOT NULL DEFAULT 'failed',
    summary TEXT NOT NULL,
    output TEXT,
    duration_ms INTEGER NOT NULL DEFAULT 0,
    env_keys_json TEXT NOT NULL DEFAULT '[]',
    inherited_from_baseline INTEGER NOT NULL DEFAULT 0,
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
    resolution_note TEXT,
    reruns_json TEXT NOT NULL DEFAULT '[]'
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
    dropped_judges_json TEXT NOT NULL DEFAULT '[]',
    judge_coverage_json TEXT NOT NULL DEFAULT '{}',
    scope_base_sha TEXT,
    scope_disposition TEXT,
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
    role TEXT,
    input_tokens INTEGER NOT NULL DEFAULT 0,
    output_tokens INTEGER NOT NULL DEFAULT 0,
    cache_read_tokens INTEGER NOT NULL DEFAULT 0,
    cost_usd REAL,
    duration_ms INTEGER NOT NULL,
    outcome TEXT NOT NULL,
    final_text TEXT NOT NULL DEFAULT '',
    error_message TEXT,
    review_coverage_json TEXT,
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

/// The v17 design preview may have provisioned this table. Keep it intact,
/// otherwise create it atomically with the rest of the upgrades.
const RUN_APPROVED_DESIGN: &str = "
CREATE TABLE IF NOT EXISTS approved_design (
    singleton_id INTEGER PRIMARY KEY CHECK (singleton_id = 1),
    record_json TEXT NOT NULL
);
";

/// Applies `spec` to `conn`; refuses databases written by a newer build, and for `Exact`
/// schemas refuses unsupported pre-release databases with instructions to delete the run directory.
pub(crate) fn migrate(conn: &mut Connection, spec: SchemaSpec) -> Result<(), StoreError> {
    let current: i64 = conn.pragma_query_value(None, "user_version", |row| row.get(0))?;
    match spec {
        SchemaSpec::Migrations(steps) => {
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
                apply_step(conn, idx + 1, sql)?;
            }
            migrate_execution(conn)
        }
        SchemaSpec::Exact { version, sql } => {
            let target = i64::try_from(version).unwrap_or(i64::MAX);
            if current == target {
                return Ok(());
            }
            if current == 0 {
                return apply_step(conn, version, &format!("{sql}{RUN_APPROVED_DESIGN}"));
            }
            let from = usize::try_from(current).unwrap_or(0);
            if from < version && from + RUN_UPGRADES.len() >= version {
                upgrade_run(conn, from, version)?;
                return Ok(());
            }
            if current > 0 && current < target {
                return Err(StoreError::MigrationFailed(format!(
                    "run database schema version {current} is older than {target}; pre-release \
                     run databases are not upgraded — delete that run's directory to continue"
                )));
            }
            Err(StoreError::MigrationFailed(format!(
                "database user_version {current} is newer than {target}; refusing to open"
            )))
        }
    }
}

/// Collect all pending DDL before advancing the version so a failed upgrade is atomic.
/// The separate, unpublished repair branch used 17 for the three repair columns.
/// Recognize that exact layout without dropping either approvals or old repairs.
fn upgrade_run(conn: &mut Connection, from: usize, version: usize) -> Result<(), StoreError> {
    let mut repair_preview = false;
    if from == 17 {
        let (rigour, repairs): (i64, i64) = conn.query_row(
            "SELECT count(*) FILTER (WHERE name IN ('minimum_rigour','approval_ref','formal_proof_json')),
                    count(*) FILTER (WHERE name IN ('spec_exceptions_json','repair_attempts_json','carried_findings_json'))
             FROM pragma_table_info('run_meta')",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        ).map_err(|e| StoreError::MigrationFailed(e.to_string()))?;
        repair_preview = match (rigour, repairs) {
            (0, 3) => true,
            (3, 0) => false,
            _ => {
                return Err(StoreError::MigrationFailed(
                    "ambiguous run schema v17".into(),
                ));
            }
        };
    }
    let mut changes = String::new();
    for (to, sql) in RUN_UPGRADES {
        if (to > from || (repair_preview && to == 17)) && !(repair_preview && to == 19) {
            changes.push_str(sql);
        }
    }
    // Mark only layouts which provably predate persisted rigour. A missing
    // field in an already bound run must never make it eligible for recovery.
    if from < 17 || repair_preview {
        changes.push_str("UPDATE run_meta SET rigour_upgrade_pending=1;");
    }
    apply_step(conn, version, &changes)
}

fn apply_step(conn: &mut Connection, version: usize, sql: &str) -> Result<(), StoreError> {
    let fail = |err: rusqlite::Error| {
        StoreError::MigrationFailed(format!("migration to v{version} failed: {err}"))
    };
    let tx = conn.transaction().map_err(fail)?;
    tx.execute_batch(sql).map_err(fail)?;
    tx.pragma_update(None, "user_version", version)
        .map_err(fail)?;
    tx.commit().map_err(fail)
}

/// Independently version the additive execution extension. Existing Hub
/// binaries can still open the same v4 repos and runs during a rolling upgrade.
fn migrate_execution(conn: &mut Connection) -> Result<(), StoreError> {
    let fail = |e: rusqlite::Error| StoreError::MigrationFailed(format!("execution schema: {e}"));
    let tx = conn
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(fail)?;
    tx.execute_batch(
        "CREATE TABLE IF NOT EXISTS execution_schema(
        singleton INTEGER PRIMARY KEY CHECK(singleton=1), version INTEGER NOT NULL
    ) STRICT; INSERT OR IGNORE INTO execution_schema VALUES(1,0);",
    )
    .map_err(fail)?;
    let version: i64 = tx
        .query_row(
            "SELECT version FROM execution_schema WHERE singleton=1",
            [],
            |r| r.get(0),
        )
        .map_err(fail)?;
    match version {
        0 => tx
            .execute_batch(include_str!("execution/v1.sql"))
            .map_err(fail)?,
        1 => {}
        _ => {
            return Err(StoreError::MigrationFailed(format!(
                "unsupported execution schema {version}"
            )));
        }
    }
    tx.commit().map_err(fail)
}
