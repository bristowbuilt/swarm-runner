//! Pure zero-I/O longitudinal swarm telemetry rollup engine (`swarm-runner eval`).
//!
//! Strictly pure core module: zero `std::fs`, `std::process`, `std::net`, `tokio`, `axum`,
//! or `rusqlite` imports.
//!
//! Guiding truthfulness invariant: unrecorded or un-run gates MUST remain `None` (`null` in JSON)
//! and MUST NEVER be coerced to `0` or `0.0` when computing cohort medians/p90s or rendering tables.

use serde::{Deserialize, Serialize};

use crate::core::error::CoreError;

/// `run.db` `meta` key storing the `swarm-runner` crate version stamped on initial run creation.
pub const SWARM_RUNNER_VERSION_META_KEY: &str = "swarm_runner_version";
/// `run.db` `meta` key storing the RFC3339 UTC timestamp stamped on initial run creation.
pub const STARTED_AT_UTC_META_KEY: &str = "started_at_utc";
/// `run.db` `meta` key storing the RFC3339 UTC timestamp stamped when the run finishes/stops.
pub const FINISHED_AT_UTC_META_KEY: &str = "finished_at_utc";
/// `run.db` `meta` key storing the terminal run outcome (`completed`, `interrupted`, `stopped`, `failed`).
pub const RUN_OUTCOME_META_KEY: &str = "run_outcome";
/// `run.db` `meta` key storing a JSON `BTreeMap<String, u64>` of in-place PDD spec revisions per `spec_id`.
pub const SPEC_REVISIONS_META_KEY: &str = "spec_revisions";
/// `run.db` `meta` key storing an integer count of premature-park auto-continuations.
pub const PREMATURE_PARKS_META_KEY: &str = "premature_parks";

/// Canonical terminal run outcome strings accepted by `SwarmBroker::record_run_finished`.
pub const VALID_RUN_OUTCOMES: [&str; 4] = ["completed", "interrupted", "stopped", "failed"];

/// Validates and canonicalizes a terminal run outcome (`completed`, `interrupted`, `stopped`, `failed`).
pub fn validate_run_outcome(_raw: &str) -> Result<&'static str, CoreError> {
    Err(CoreError::InvalidConfig(
        "validate_run_outcome outline pending implementation".to_owned(),
    ))
}

/// Validates and normalizes a `--workflow-mode` CLI filter (`standard`, `quick_fix`, `design_iteration`,
/// accepting hyphen aliases `quick-fix` and `design-iteration`).
pub fn normalize_workflow_mode_filter(_raw: &str) -> Result<&'static str, CoreError> {
    Err(CoreError::InvalidConfig(
        "normalize_workflow_mode_filter outline pending implementation".to_owned(),
    ))
}

/// Returns `true` when `spec_id` represents a `-v2` (or higher `-v<N>` with `N >= 2`) descendant
/// repin spec identifier (e.g. `pdd_auth-v2`, `pdd_auth-v3`), and `false` otherwise.
pub fn is_spec_repin_id(_spec_id: &str) -> bool {
    false
}

/// Deterministic median/p90 summary over recorded (non-`None`, finite) metric observations.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct MetricStats {
    pub count: usize,
    pub median: f64,
    pub p90: f64,
}

/// Strictly truthful per-run telemetry snapshot extracted read-only from `<repo>/.swarm/runs/<run_id>/run.db`
/// and optionally left-joined with `<repo>/.swarm/advisor.db`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RunEvalSnapshot {
    pub run_id: String,
    pub swarm_runner_version: Option<String>,
    pub started_at_utc: Option<String>,
    pub finished_at_utc: Option<String>,
    pub wall_clock_secs: Option<u64>,
    pub outcome: String,
    pub workflow_mode: String,
    pub proof_tier: String,
    pub ticket_count: usize,
    pub total_board_posts: u64,
    pub posts_per_ticket: f64,
    pub worker_count: usize,
    pub spec_count: usize,
    pub spec_revisions_total: Option<u64>,
    pub spec_v2_repins: usize,
    pub spec_council_mean: Option<f64>,
    pub builder_rejections: u64,
    pub gate_override_used: bool,
    pub human_escalations: Option<u64>,
    pub premature_parks: Option<u64>,
    pub stall_nudges: u64,
    pub council_panel_mean: Option<f64>,
    pub council_p0_p1_total: Option<u64>,
    pub council_conceded_p0_p1: Option<u64>,
    pub council_fix_round_triggered: Option<bool>,
    pub jev_receipt_count: Option<u64>,
    pub jev_fallback_count: Option<u64>,
    pub jev_avg_latency_ms: Option<f64>,
    pub pr_fix_rounds: Option<u64>,
    pub pr_babysit_outcome: Option<String>,
}

/// Options controlling cohort grouping and filtering for [`build_eval_report`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EvalReportOptions {
    /// Group cohorts by `swarm_runner_version` (defaulting unversioned legacy runs to `"unknown"`).
    /// When `false`, aggregates all matching runs into a single `"all"` cohort.
    pub by_version: bool,
    /// Optional workflow mode filter (`standard`, `quick_fix`, `design_iteration`).
    pub workflow_mode: Option<String>,
    /// Optional rolling lookback window in days relative to `now_utc`.
    pub since_days: Option<u64>,
    /// Optional cap keeping only the N most recent matching runs.
    pub last: Option<usize>,
    /// Optional deterministic RFC3339 UTC reference clock for `since_days` filtering.
    pub now_utc: Option<String>,
}

/// Aggregated cohort statistics for a group of swarm runs.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EvalCohortSummary {
    pub cohort: String,
    pub n: usize,
    pub completed_count: usize,
    pub completion_rate: Option<f64>,
    pub wall_clock_secs: Option<MetricStats>,
    pub total_board_posts: Option<MetricStats>,
    pub posts_per_ticket: Option<MetricStats>,
    pub spec_council_mean: Option<MetricStats>,
    pub council_panel_mean: Option<MetricStats>,
    pub spec_revisions_total: Option<MetricStats>,
    pub spec_v2_repins_total: usize,
    pub builder_rejections_total: u64,
    pub gate_override_count: usize,
    pub premature_parks: Option<MetricStats>,
    pub stall_nudges_total: u64,
    pub human_escalations: Option<MetricStats>,
    pub jev_avg_latency_ms: Option<MetricStats>,
    pub pr_fix_rounds: Option<MetricStats>,
}

/// Complete longitudinal rollup report produced by [`build_eval_report`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EvalReport {
    pub total_scanned: usize,
    pub total_matched: usize,
    pub options: EvalReportOptions,
    pub cohorts: Vec<EvalCohortSummary>,
    pub runs: Vec<RunEvalSnapshot>,
}

/// Pure, deterministic linear-interpolation quantile helper (`q` clamped to `[0.0, 1.0]`).
/// Ignores non-finite values and returns `None` if no finite values are present.
pub fn quantile(_values: &[f64], _q: f64) -> Option<f64> {
    None
}

/// Computes median and p90 over `Option<f64>` observations, strictly omitting `None` and non-finite
/// values so unrecorded runs NEVER pull medians toward `0.0`.
pub fn summarize_optional_f64(_values: &[Option<f64>]) -> Option<MetricStats> {
    None
}

/// Filters `snapshots` according to `options`, groups into deterministic cohorts (by
/// `swarm_runner_version` with `"unknown"` fallback when `options.by_version` is true, or a single
/// `"all"` cohort otherwise), and computes median/p90 summaries without fabricating zeros for `None`.
pub fn build_eval_report(_snapshots: &[RunEvalSnapshot], options: EvalReportOptions) -> EvalReport {
    EvalReport {
        total_scanned: 0,
        total_matched: 0,
        options,
        cohorts: Vec::new(),
        runs: Vec::new(),
    }
}

/// Formats an [`EvalReport`] as a deterministic Markdown/CLI summary table, rendering `None`
/// metrics as `"-"` (never fabricating `0.0`).
pub fn format_eval_report_table(_report: &EvalReport) -> String {
    String::new()
}
