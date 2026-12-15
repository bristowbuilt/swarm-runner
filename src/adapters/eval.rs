//! Read-only longitudinal telemetry scanner over `<repo>/.swarm/runs/*/run.db`
//! and optional `<repo>/.swarm/advisor.db`.
//!
//! Strictly read-only (`SQLITE_OPEN_READ_ONLY` / immutable URI when no `-wal` exists):
//! never creates databases, never runs schema migrations, and gracefully tolerates
//! pre-v0.2 databases lacking newer tables or columns.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use rusqlite::{Connection, OpenFlags, OptionalExtension};
use thiserror::Error;

use crate::core::council::{
    CouncilRunSummary, FindingSeverity, SpecCouncilState, SpecCouncilStatus, TriageDisposition,
};
use crate::core::error::CoreError;
use crate::core::eval::{
    FINISHED_AT_UTC_META_KEY, PREMATURE_PARKS_META_KEY, RUN_OUTCOME_META_KEY, RunEvalSnapshot,
    SPEC_REVISIONS_META_KEY, STARTED_AT_UTC_META_KEY, SWARM_RUNNER_VERSION_META_KEY,
    is_spec_repin_id,
};
use crate::core::jev::JevDecisionReceipt;
use crate::core::mentions::ParsedPostSignals;
use crate::core::types::{ProofTier, WorkflowMode};
use crate::core::verification::{ProofKind, VerificationLedger};

const SPEC_COUNCIL_STATES_META_KEY: &str = "spec_council_states";

#[derive(Debug, Error)]
pub enum EvalError {
    #[error("invalid target path: {0}")]
    InvalidTarget(String),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("SQLite error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("domain error: {0}")]
    Core(#[from] CoreError),
}

/// Scans every `<repo_root>/.swarm/runs/*/run.db` strictly read-only and optionally left-joins
/// `<repo_root>/.swarm/advisor.db` (`run_records`, `swarm_escalations`, `pr_babysit_state`).
pub fn scan_repo_eval_snapshots(repo_root: &Path) -> Result<Vec<RunEvalSnapshot>, EvalError> {
    scan_repo_eval_snapshots_with_warnings(repo_root).map(|(snaps, _)| snaps)
}

/// Same as [`scan_repo_eval_snapshots`], also returning non-fatal diagnostic warnings
/// (for example, corrupt or unreadable `run.db` files skipped so healthy runs still roll up).
pub fn scan_repo_eval_snapshots_with_warnings(
    repo_root: &Path,
) -> Result<(Vec<RunEvalSnapshot>, Vec<String>), EvalError> {
    if !repo_root.exists() || !repo_root.is_dir() {
        return Err(EvalError::InvalidTarget(format!(
            "target path '{}' does not exist or is not a directory",
            repo_root.display()
        )));
    }

    let runs_root = repo_root.join(".swarm").join("runs");
    if !runs_root.exists() {
        return Ok((Vec::new(), Vec::new()));
    }
    if !runs_root.is_dir() {
        return Err(EvalError::InvalidTarget(format!(
            "'{}' is not a directory",
            runs_root.display()
        )));
    }

    let mut warnings = Vec::new();
    let advisor = read_advisor_overlay(repo_root, &mut warnings);

    let mut run_entries: Vec<(String, PathBuf)> = Vec::new();
    for entry in fs::read_dir(&runs_root)? {
        let entry = entry?;
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let db_path = path.join("run.db");
        if !db_path.is_file() {
            continue;
        }
        let run_id = entry.file_name().to_string_lossy().into_owned();
        run_entries.push((run_id, db_path));
    }
    run_entries.sort_by(|a, b| a.0.cmp(&b.0));

    let mut snapshots = Vec::with_capacity(run_entries.len());
    for (run_id, db_path) in run_entries {
        match read_single_run_snapshot(&run_id, &db_path, &advisor) {
            Ok(snap) => snapshots.push(snap),
            Err(err) => warnings.push(format!(
                "skipped corrupt or unreadable run.db for run '{run_id}' ({}): {err}",
                db_path.display()
            )),
        }
    }

    Ok((snapshots, warnings))
}

#[derive(Default)]
struct AdvisorRunMeta {
    status: Option<String>,
    started_at_utc: Option<String>,
    finished_at_utc: Option<String>,
}

#[derive(Default)]
struct AdvisorPrSummary {
    fix_rounds_used: u64,
    latest_outcome: Option<String>,
}

#[derive(Default)]
struct AdvisorOverlay {
    run_records: BTreeMap<String, AdvisorRunMeta>,
    has_escalations_table: bool,
    escalations_by_run: BTreeMap<String, u64>,
    pr_by_run: BTreeMap<String, AdvisorPrSummary>,
}

fn read_advisor_overlay(repo_root: &Path, warnings: &mut Vec<String>) -> AdvisorOverlay {
    let adv_path = repo_root.join(".swarm").join("advisor.db");
    if !adv_path.is_file() {
        return AdvisorOverlay::default();
    }

    let conn = match open_sqlite_readonly(&adv_path) {
        Ok(c) => c,
        Err(err) => {
            warnings.push(format!(
                "skipped unreadable advisor.db ({}): {err}",
                adv_path.display()
            ));
            return AdvisorOverlay::default();
        }
    };

    let tables = match sqlite_tables(&conn) {
        Ok(t) => t,
        Err(err) => {
            warnings.push(format!(
                "skipped corrupt advisor.db ({}): {err}",
                adv_path.display()
            ));
            return AdvisorOverlay::default();
        }
    };

    let mut overlay = AdvisorOverlay::default();

    if tables.contains("run_records")
        && let Ok(mut stmt) =
            conn.prepare("SELECT run_id, status, started_at_utc, finished_at_utc FROM run_records")
        && let Ok(rows) = stmt.query_map([], |row| {
            let run_id: String = row.get(0)?;
            let status: Option<String> = row.get(1)?;
            let started_at_utc: Option<String> = row.get(2)?;
            let finished_at_utc: Option<String> = row.get(3)?;
            Ok((run_id, status, started_at_utc, finished_at_utc))
        })
    {
        for row in rows.flatten() {
            let (run_id, status, started_at_utc, finished_at_utc) = row;
            overlay.run_records.insert(
                run_id,
                AdvisorRunMeta {
                    status: non_empty_opt(status),
                    started_at_utc: non_empty_opt(started_at_utc),
                    finished_at_utc: non_empty_opt(finished_at_utc),
                },
            );
        }
    }

    if tables.contains("swarm_escalations") {
        overlay.has_escalations_table = true;
        if let Ok(mut stmt) =
            conn.prepare("SELECT run_id, COUNT(*) FROM swarm_escalations GROUP BY run_id")
            && let Ok(rows) = stmt.query_map([], |row| {
                let run_id: String = row.get(0)?;
                let count: i64 = row.get(1)?;
                Ok((run_id, i64_to_u64(count)))
            })
        {
            for (run_id, count) in rows.flatten() {
                overlay.escalations_by_run.insert(run_id, count);
            }
        }
    }

    if tables.contains("pr_babysit_state")
        && let Ok(mut stmt) = conn.prepare(
            "SELECT run_id, fix_rounds_used, status FROM pr_babysit_state
             ORDER BY updated_at_utc DESC, pr_number DESC",
        )
        && let Ok(rows) = stmt.query_map([], |row| {
            let run_id: String = row.get(0)?;
            let fix_rounds: i64 = row.get(1)?;
            let status_raw: String = row.get(2)?;
            Ok((run_id, i64_to_u64(fix_rounds), status_raw))
        })
    {
        for (run_id, fix_rounds, status_raw) in rows.flatten() {
            let entry = overlay.pr_by_run.entry(run_id).or_default();
            entry.fix_rounds_used = entry.fix_rounds_used.saturating_add(fix_rounds);
            if entry.latest_outcome.is_none() {
                entry.latest_outcome = decode_json_or_plain_string(&status_raw);
            }
        }
    }

    overlay
}

fn read_single_run_snapshot(
    run_id: &str,
    db_path: &Path,
    advisor: &AdvisorOverlay,
) -> Result<RunEvalSnapshot, rusqlite::Error> {
    let conn = open_sqlite_readonly(db_path)?;
    let tables = sqlite_tables(&conn)?;
    if !tables.contains("meta") && !tables.contains("messages") {
        return Err(rusqlite::Error::InvalidQuery);
    }

    let meta = if tables.contains("meta") {
        load_meta_map(&conn)?
    } else {
        BTreeMap::new()
    };
    let msg_stats = if tables.contains("messages") {
        read_message_stats(&conn)?
    } else {
        MessageStats::default()
    };
    let adv_rec = advisor.run_records.get(run_id);
    let timing = extract_run_timing_and_outcome(&meta, &msg_stats, adv_rec);

    let ticket_count = parse_ticket_count(meta.get("tickets").map(String::as_str));
    let posts_per_ticket = u64_to_f64(msg_stats.total_posts) / usize_to_f64(ticket_count.max(1));
    let worker_count = read_worker_count(&conn, &tables)?;
    let (spec_count, spec_v2_repins) = if tables.contains("pdd_specs") {
        read_spec_counts(&conn)?
    } else {
        (0, 0)
    };
    let (builder_rejections, gate_override_used) =
        parse_verification_ledger_stats(meta.get("verification_ledger").map(String::as_str));
    let council_stats = if tables.contains("council_rounds") {
        read_council_stats(&conn)?
    } else {
        CouncilStats::default()
    };
    let jev_stats = if tables.contains("jev_receipts") {
        read_jev_stats(&conn)?
    } else {
        JevStats::default()
    };
    let (pr_fix_rounds, pr_babysit_outcome) = match advisor.pr_by_run.get(run_id) {
        Some(pr) => (Some(pr.fix_rounds_used), pr.latest_outcome.clone()),
        None => (None, None),
    };

    Ok(RunEvalSnapshot {
        run_id: run_id.to_owned(),
        swarm_runner_version: non_empty_meta(&meta, SWARM_RUNNER_VERSION_META_KEY),
        started_at_utc: timing.started_at_utc,
        finished_at_utc: timing.finished_at_utc,
        wall_clock_secs: timing.wall_clock_secs,
        outcome: timing.outcome,
        workflow_mode: parse_workflow_mode(meta.get("workflow_mode").map(String::as_str)),
        proof_tier: parse_proof_tier(meta.get("proof_tier").map(String::as_str)),
        ticket_count,
        total_board_posts: msg_stats.total_posts,
        posts_per_ticket,
        worker_count,
        spec_count,
        spec_revisions_total: parse_spec_revisions_total(
            meta.get(SPEC_REVISIONS_META_KEY).map(String::as_str),
        ),
        spec_v2_repins,
        spec_council_mean: parse_spec_council_mean(
            meta.get(SPEC_COUNCIL_STATES_META_KEY).map(String::as_str),
        ),
        builder_rejections,
        gate_override_used,
        human_escalations: advisor
            .has_escalations_table
            .then(|| advisor.escalations_by_run.get(run_id).copied().unwrap_or(0)),
        premature_parks: meta
            .get(PREMATURE_PARKS_META_KEY)
            .and_then(|raw| raw.trim().parse::<u64>().ok()),
        stall_nudges: msg_stats.stall_nudges,
        council_panel_mean: council_stats.panel_mean,
        council_p0_p1_total: council_stats.p0_p1_total,
        council_conceded_p0_p1: council_stats.conceded_p0_p1,
        council_fix_round_triggered: council_stats.fix_round_triggered,
        jev_receipt_count: jev_stats.receipt_count,
        jev_fallback_count: jev_stats.fallback_count,
        jev_avg_latency_ms: jev_stats.avg_latency_ms,
        pr_fix_rounds,
        pr_babysit_outcome,
    })
}

struct RunTimingAndOutcome {
    started_at_utc: Option<String>,
    finished_at_utc: Option<String>,
    wall_clock_secs: Option<u64>,
    outcome: String,
}

fn extract_run_timing_and_outcome(
    meta: &BTreeMap<String, String>,
    msg_stats: &MessageStats,
    adv_rec: Option<&AdvisorRunMeta>,
) -> RunTimingAndOutcome {
    let started_at_utc = non_empty_meta(meta, STARTED_AT_UTC_META_KEY)
        .or_else(|| adv_rec.and_then(|r| r.started_at_utc.clone()));
    let finished_at_utc = non_empty_meta(meta, FINISHED_AT_UTC_META_KEY)
        .or_else(|| adv_rec.and_then(|r| r.finished_at_utc.clone()));
    let wall_clock_secs = diff_rfc3339_secs(started_at_utc.as_deref(), finished_at_utc.as_deref())
        .or_else(|| {
            diff_rfc3339_secs(
                msg_stats.first_timestamp_utc.as_deref(),
                msg_stats.last_timestamp_utc.as_deref(),
            )
        });
    let outcome = non_empty_meta(meta, RUN_OUTCOME_META_KEY)
        .or_else(|| adv_rec.and_then(|r| r.status.clone()))
        .or_else(|| {
            msg_stats
                .has_terminal_coordinator_done
                .then(|| "completed".to_owned())
        })
        .unwrap_or_else(|| "unknown".to_owned());
    RunTimingAndOutcome {
        started_at_utc,
        finished_at_utc,
        wall_clock_secs,
        outcome,
    }
}

fn read_worker_count(
    conn: &Connection,
    tables: &BTreeSet<String>,
) -> Result<usize, rusqlite::Error> {
    if !tables.contains("members") {
        return Ok(0);
    }
    let count: i64 = conn.query_row(
        "SELECT COUNT(*) FROM members WHERE name != 'coordinator'",
        [],
        |row| row.get(0),
    )?;
    Ok(usize::try_from(count.max(0)).unwrap_or(0))
}

fn parse_spec_revisions_total(raw: Option<&str>) -> Option<u64> {
    raw.and_then(|s| serde_json::from_str::<BTreeMap<String, u64>>(s).ok())
        .map(|revs| revs.values().copied().sum())
}

fn open_sqlite_readonly(db_path: &Path) -> Result<Connection, rusqlite::Error> {
    let mut wal_os = db_path.as_os_str().to_owned();
    wal_os.push("-wal");
    if Path::new(&wal_os).exists() {
        Connection::open_with_flags(
            db_path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
    } else {
        let abs = fs::canonicalize(db_path).unwrap_or_else(|_| db_path.to_path_buf());
        let uri = build_sqlite_immutable_uri(&abs);
        Connection::open_with_flags(
            uri,
            OpenFlags::SQLITE_OPEN_READ_ONLY
                | OpenFlags::SQLITE_OPEN_URI
                | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
    }
}

fn build_sqlite_immutable_uri(abs_path: &Path) -> String {
    let raw = abs_path.to_string_lossy();
    let stripped = raw.strip_prefix(r"\\?\").unwrap_or(&raw);
    let normalized = stripped.replace('\\', "/");
    let mut encoded = String::with_capacity(normalized.len());
    for ch in normalized.chars() {
        match ch {
            '%' => encoded.push_str("%25"),
            '?' => encoded.push_str("%3F"),
            '#' => encoded.push_str("%23"),
            other => encoded.push(other),
        }
    }
    if encoded.starts_with('/') {
        format!("file:{encoded}?mode=ro&immutable=1")
    } else {
        format!("file:/{encoded}?mode=ro&immutable=1")
    }
}

fn sqlite_tables(conn: &Connection) -> Result<BTreeSet<String>, rusqlite::Error> {
    let mut stmt =
        conn.prepare("SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY name ASC")?;
    let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
    let mut tables = BTreeSet::new();
    for row in rows {
        tables.insert(row?);
    }
    Ok(tables)
}

fn load_meta_map(conn: &Connection) -> Result<BTreeMap<String, String>, rusqlite::Error> {
    let mut stmt = conn.prepare("SELECT key, value FROM meta")?;
    let rows = stmt.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })?;
    let mut out = BTreeMap::new();
    for row in rows {
        let (k, v) = row?;
        out.insert(k, v);
    }
    Ok(out)
}

#[derive(Default)]
struct MessageStats {
    total_posts: u64,
    stall_nudges: u64,
    first_timestamp_utc: Option<String>,
    last_timestamp_utc: Option<String>,
    has_terminal_coordinator_done: bool,
}

fn read_message_stats(conn: &Connection) -> Result<MessageStats, rusqlite::Error> {
    let total: i64 = conn.query_row("SELECT COUNT(*) FROM messages", [], |row| row.get(0))?;
    let nudges: i64 = conn.query_row(
        "SELECT COUNT(*) FROM messages WHERE sender = 'watchdog'",
        [],
        |row| row.get(0),
    )?;
    let first_timestamp_utc: Option<String> = conn
        .query_row(
            "SELECT timestamp_utc FROM messages ORDER BY seq ASC LIMIT 1",
            [],
            |row| row.get(0),
        )
        .optional()?;
    let last_timestamp_utc: Option<String> = conn
        .query_row(
            "SELECT timestamp_utc FROM messages ORDER BY seq DESC LIMIT 1",
            [],
            |row| row.get(0),
        )
        .optional()?;

    let mut has_terminal_coordinator_done = false;
    let mut stmt =
        conn.prepare("SELECT text, signals_json FROM messages WHERE sender = 'coordinator'")?;
    let rows = stmt.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })?;
    for row in rows {
        let (text, signals_json) = row?;
        if is_coordinator_done_post(&text, &signals_json) {
            has_terminal_coordinator_done = true;
            break;
        }
    }

    Ok(MessageStats {
        total_posts: i64_to_u64(total),
        stall_nudges: i64_to_u64(nudges),
        first_timestamp_utc,
        last_timestamp_utc,
        has_terminal_coordinator_done,
    })
}

fn is_coordinator_done_post(text: &str, signals_json: &str) -> bool {
    if let Ok(signals) = serde_json::from_str::<ParsedPostSignals>(signals_json) {
        let addressed_anyone = signals.addressed_all
            || !signals.addressed_members.is_empty()
            || !signals.addressed_channels.is_empty();
        signals.is_done() && !addressed_anyone
    } else {
        text.trim_start().starts_with("[done]")
    }
}

fn read_spec_counts(conn: &Connection) -> Result<(usize, usize), rusqlite::Error> {
    let mut stmt = conn.prepare("SELECT spec_id FROM pdd_specs")?;
    let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
    let mut total = 0usize;
    let mut repins = 0usize;
    for row in rows {
        let spec_id = row?;
        total += 1;
        if is_spec_repin_id(&spec_id) {
            repins += 1;
        }
    }
    Ok((total, repins))
}

#[derive(Default)]
struct CouncilStats {
    panel_mean: Option<f64>,
    p0_p1_total: Option<u64>,
    conceded_p0_p1: Option<u64>,
    fix_round_triggered: Option<bool>,
}

fn read_council_stats(conn: &Connection) -> Result<CouncilStats, rusqlite::Error> {
    let max_fix_round: Option<i64> = conn
        .query_row("SELECT MAX(fix_round) FROM council_rounds", [], |row| {
            row.get(0)
        })
        .optional()?
        .flatten();

    let latest_summary_json: Option<String> = conn
        .query_row(
            "SELECT summary_json FROM council_rounds
             ORDER BY fix_round DESC, created_at_utc DESC, round_id DESC
             LIMIT 1",
            [],
            |row| row.get(0),
        )
        .optional()?;

    let Some(summary_json) = latest_summary_json else {
        return Ok(CouncilStats::default());
    };
    let Ok(summary) = serde_json::from_str::<CouncilRunSummary>(&summary_json) else {
        return Ok(CouncilStats::default());
    };

    let mut p0_p1_total = 0u64;
    let mut conceded_p0_p1 = 0u64;
    for finding in &summary.findings {
        if matches!(finding.severity, FindingSeverity::P0 | FindingSeverity::P1) {
            p0_p1_total += 1;
            if finding.disposition == Some(TriageDisposition::Concede) {
                conceded_p0_p1 += 1;
            }
        }
    }

    let fix_round_triggered = max_fix_round.is_some_and(|r| r > 0)
        || summary.remediation_delta.is_some()
        || summary.rounds.iter().any(|r| r.fix_round > 0);

    Ok(CouncilStats {
        panel_mean: summary.panel_mean.is_finite().then_some(summary.panel_mean),
        p0_p1_total: Some(p0_p1_total),
        conceded_p0_p1: Some(conceded_p0_p1),
        fix_round_triggered: Some(fix_round_triggered),
    })
}

#[derive(Default)]
struct JevStats {
    receipt_count: Option<u64>,
    fallback_count: Option<u64>,
    avg_latency_ms: Option<f64>,
}

fn read_jev_stats(conn: &Connection) -> Result<JevStats, rusqlite::Error> {
    let mut stmt = conn.prepare("SELECT receipt_json FROM jev_receipts")?;
    let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
    let mut count = 0u64;
    let mut fallbacks = 0u64;
    let mut total_latency_ms = 0u128;
    for row in rows {
        let raw = row?;
        if let Ok(receipt) = serde_json::from_str::<JevDecisionReceipt>(&raw) {
            count += 1;
            if receipt.fallback_used {
                fallbacks += 1;
            }
            total_latency_ms = total_latency_ms.saturating_add(u128::from(receipt.latency_ms));
        }
    }
    if count == 0 {
        return Ok(JevStats::default());
    }
    let avg = u128_to_f64(total_latency_ms) / u64_to_f64(count);
    Ok(JevStats {
        receipt_count: Some(count),
        fallback_count: Some(fallbacks),
        avg_latency_ms: avg.is_finite().then_some(avg),
    })
}

fn parse_workflow_mode(raw: Option<&str>) -> String {
    let Some(raw) = raw else {
        return WorkflowMode::Standard.as_str().to_owned();
    };
    if let Ok(mode) = serde_json::from_str::<WorkflowMode>(raw) {
        return mode.as_str().to_owned();
    }
    let trimmed = raw.trim().trim_matches('"');
    WorkflowMode::parse(trimmed)
        .unwrap_or(WorkflowMode::Standard)
        .as_str()
        .to_owned()
}

fn parse_proof_tier(raw: Option<&str>) -> String {
    let Some(raw) = raw else {
        return ProofTier::Standard.as_str().to_owned();
    };
    if let Ok(tier) = serde_json::from_str::<ProofTier>(raw) {
        return tier.as_str().to_owned();
    }
    let trimmed = raw.trim().trim_matches('"');
    ProofTier::parse(trimmed)
        .unwrap_or(ProofTier::Standard)
        .as_str()
        .to_owned()
}

fn parse_ticket_count(raw: Option<&str>) -> usize {
    raw.and_then(|s| serde_json::from_str::<Vec<serde_json::Value>>(s).ok())
        .map_or(1, |items| items.len().max(1))
}

fn parse_spec_council_mean(raw: Option<&str>) -> Option<f64> {
    let states =
        raw.and_then(|s| serde_json::from_str::<BTreeMap<String, SpecCouncilState>>(s).ok())?;
    let mut sum = 0.0f64;
    let mut count = 0usize;
    for state in states.values() {
        if state.status == SpecCouncilStatus::Completed
            && let Some(advisory) = &state.advisory
            && advisory.mean_score.is_finite()
        {
            sum += advisory.mean_score;
            count += 1;
        }
    }
    (count > 0).then(|| sum / usize_to_f64(count))
}

fn parse_verification_ledger_stats(raw: Option<&str>) -> (u64, bool) {
    let Some(ledger) = raw.and_then(|s| serde_json::from_str::<VerificationLedger>(s).ok()) else {
        return (0, false);
    };
    let rejections = ledger
        .proofs
        .iter()
        .filter(|p| p.kind == ProofKind::ReviewSignOff && !p.passed)
        .count();
    let gate_override_used = ledger
        .gate_override_reason
        .as_deref()
        .is_some_and(|s| !s.trim().is_empty());
    (
        u64::try_from(rejections).unwrap_or(u64::MAX),
        gate_override_used,
    )
}

fn diff_rfc3339_secs(start: Option<&str>, end: Option<&str>) -> Option<u64> {
    let start_dt = DateTime::parse_from_rfc3339(start?)
        .ok()?
        .with_timezone(&Utc);
    let end_dt = DateTime::parse_from_rfc3339(end?).ok()?.with_timezone(&Utc);
    let delta = end_dt.signed_duration_since(start_dt).num_seconds();
    u64::try_from(delta.max(0)).ok()
}

fn non_empty_meta(meta: &BTreeMap<String, String>, key: &str) -> Option<String> {
    meta.get(key)
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
}

fn non_empty_opt(raw: Option<String>) -> Option<String> {
    raw.map(|s| s.trim().to_owned()).filter(|s| !s.is_empty())
}

fn decode_json_or_plain_string(raw: &str) -> Option<String> {
    if let Ok(decoded) = serde_json::from_str::<String>(raw) {
        let trimmed = decoded.trim();
        return (!trimmed.is_empty()).then(|| trimmed.to_owned());
    }
    let trimmed = raw.trim().trim_matches('"');
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

fn i64_to_u64(v: i64) -> u64 {
    u64::try_from(v.max(0)).unwrap_or(0)
}

#[allow(
    clippy::cast_precision_loss,
    reason = "telemetry counts converted to f64 for per-ticket and mean calculations"
)]
const fn usize_to_f64(value: usize) -> f64 {
    value as f64
}

#[allow(
    clippy::cast_precision_loss,
    reason = "telemetry counts converted to f64 for per-ticket and mean calculations"
)]
const fn u64_to_f64(value: u64) -> f64 {
    value as f64
}

#[allow(
    clippy::cast_precision_loss,
    reason = "telemetry latency totals converted to f64 for mean millisecond calculations"
)]
const fn u128_to_f64(value: u128) -> f64 {
    value as f64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sqlite_immutable_uri_normalizes_posix_and_windows_paths() {
        assert_eq!(
            build_sqlite_immutable_uri(Path::new("/tmp/repo/run #1%?.db")),
            "file:/tmp/repo/run %231%25%3F.db?mode=ro&immutable=1"
        );
        assert_eq!(
            build_sqlite_immutable_uri(Path::new(r"\\?\C:\Users\dev\run.db")),
            "file:/C:/Users/dev/run.db?mode=ro&immutable=1"
        );
    }
}
