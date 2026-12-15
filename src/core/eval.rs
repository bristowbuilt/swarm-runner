//! Pure zero-I/O longitudinal swarm telemetry rollup engine (`swarm-runner eval`).
//!
//! Strictly pure core module: zero `std::fs`, `std::process`, `std::net`, `tokio`, `axum`,
//! or `rusqlite` imports.
//!
//! Guiding truthfulness invariant: unrecorded or un-run gates MUST remain `None` (`null` in JSON)
//! and MUST NEVER be coerced to `0` or `0.0` when computing cohort medians/p90s or rendering tables.

use std::collections::BTreeMap;
use std::fmt::Write as _;

use chrono::{DateTime, Duration, Utc};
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
pub fn validate_run_outcome(raw: &str) -> Result<&'static str, CoreError> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "completed" => Ok("completed"),
        "interrupted" => Ok("interrupted"),
        "stopped" => Ok("stopped"),
        "failed" => Ok("failed"),
        _ => Err(CoreError::InvalidConfig(format!(
            "invalid run outcome '{raw}'; expected one of: {}",
            VALID_RUN_OUTCOMES.join(", ")
        ))),
    }
}

/// Validates and normalizes a `--workflow-mode` CLI filter (`standard`, `quick_fix`, `design_iteration`,
/// accepting hyphen aliases `quick-fix` and `design-iteration`).
pub fn normalize_workflow_mode_filter(raw: &str) -> Result<&'static str, CoreError> {
    match raw.trim().to_ascii_lowercase().replace('-', "_").as_str() {
        "standard" => Ok("standard"),
        "quick_fix" => Ok("quick_fix"),
        "design_iteration" => Ok("design_iteration"),
        _ => Err(CoreError::InvalidConfig(format!(
            "invalid workflow mode '{raw}'; expected one of: standard, quick_fix, design_iteration"
        ))),
    }
}

/// Returns `true` when `spec_id` represents a `-v2` (or higher `-v<N>` with `N >= 2`) descendant
/// repin spec identifier (e.g. `pdd_auth-v2`, `pdd_auth-v3`), and `false` otherwise.
pub fn is_spec_repin_id(spec_id: &str) -> bool {
    let Some((prefix, suffix)) = spec_id.rsplit_once("-v") else {
        return false;
    };
    if prefix.is_empty() || suffix.is_empty() || !suffix.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    suffix.parse::<u64>().is_ok_and(|n| n >= 2)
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

#[allow(
    clippy::cast_precision_loss,
    reason = "telemetry counts and durations converted to f64 for quantile aggregation"
)]
const fn usize_to_f64(value: usize) -> f64 {
    value as f64
}

#[allow(
    clippy::cast_precision_loss,
    reason = "telemetry counts and durations converted to f64 for quantile aggregation"
)]
const fn u64_to_f64(value: u64) -> f64 {
    value as f64
}

#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "value is clamped non-negative and bounded by slice length minus one before casting"
)]
fn clamped_index(pos: f64, max_idx: usize) -> usize {
    if pos <= 0.0 {
        0
    } else {
        (pos as usize).min(max_idx)
    }
}

/// Pure, deterministic linear-interpolation quantile helper (`q` clamped to `[0.0, 1.0]`).
/// Ignores non-finite values and returns `None` if no finite values are present.
pub fn quantile(values: &[f64], q: f64) -> Option<f64> {
    if q.is_nan() {
        return None;
    }
    let mut sorted: Vec<f64> = values.iter().copied().filter(|v| v.is_finite()).collect();
    if sorted.is_empty() {
        return None;
    }
    sorted.sort_by(f64::total_cmp);
    if sorted.len() == 1 {
        return Some(sorted[0]);
    }
    let q = q.clamp(0.0, 1.0);
    let max_idx = sorted.len() - 1;
    let pos = q * usize_to_f64(max_idx);
    let lo = clamped_index(pos.floor(), max_idx);
    let hi = clamped_index(pos.ceil(), max_idx);
    if lo == hi {
        return Some(sorted[lo]);
    }
    let frac = pos - usize_to_f64(lo);
    let interp = sorted[lo] + frac * (sorted[hi] - sorted[lo]);
    Some(interp.clamp(sorted[lo], sorted[hi]))
}

/// Computes median and p90 over `Option<f64>` observations, strictly omitting `None` and non-finite
/// values so unrecorded runs NEVER pull medians toward `0.0`.
pub fn summarize_optional_f64(values: &[Option<f64>]) -> Option<MetricStats> {
    let finite: Vec<f64> = values
        .iter()
        .copied()
        .flatten()
        .filter(|v| v.is_finite())
        .collect();
    if finite.is_empty() {
        return None;
    }
    let median = quantile(&finite, 0.5)?;
    let p90 = quantile(&finite, 0.9)?;
    Some(MetricStats {
        count: finite.len(),
        median,
        p90,
    })
}

/// Filters `snapshots` according to `options`, groups into deterministic cohorts (by
/// `swarm_runner_version` with `"unknown"` fallback when `options.by_version` is true, or a single
/// `"all"` cohort otherwise), and computes median/p90 summaries without fabricating zeros for `None`.
pub fn build_eval_report(snapshots: &[RunEvalSnapshot], options: EvalReportOptions) -> EvalReport {
    let total_scanned = snapshots.len();

    let mode_filter = match options.workflow_mode.as_deref() {
        Some(raw) => match normalize_workflow_mode_filter(raw) {
            Ok(norm) => Some(norm),
            Err(_) => {
                return EvalReport {
                    total_scanned,
                    total_matched: 0,
                    options,
                    cohorts: Vec::new(),
                    runs: Vec::new(),
                };
            }
        },
        None => None,
    };

    let cutoff = options.since_days.and_then(|days| {
        let reference = options
            .now_utc
            .as_deref()
            .and_then(|ts| DateTime::parse_from_rfc3339(ts).ok())
            .map(|dt| dt.with_timezone(&Utc))
            .or_else(|| snapshots.iter().filter_map(snapshot_sort_timestamp).max())?;
        let clamped_days = i64::try_from(days.min(365_000)).unwrap_or(365_000);
        Some(reference - Duration::days(clamped_days))
    });

    let mut matched: Vec<RunEvalSnapshot> = snapshots
        .iter()
        .filter(|snap| {
            if let Some(expected_mode) = mode_filter {
                let actual = normalize_workflow_mode_filter(&snap.workflow_mode).ok();
                if actual != Some(expected_mode) {
                    return false;
                }
            }
            if let Some(cutoff_dt) = cutoff {
                let started_ok = snap
                    .started_at_utc
                    .as_deref()
                    .and_then(|ts| DateTime::parse_from_rfc3339(ts).ok())
                    .is_some_and(|dt| dt.with_timezone(&Utc) >= cutoff_dt);
                if !started_ok {
                    return false;
                }
            }
            true
        })
        .cloned()
        .collect();

    matched.sort_by(|a, b| {
        let ta = snapshot_sort_timestamp(a);
        let tb = snapshot_sort_timestamp(b);
        tb.cmp(&ta).then_with(|| b.run_id.cmp(&a.run_id))
    });

    if let Some(limit) = options.last {
        matched.truncate(limit);
    }

    let cohorts = if matched.is_empty() {
        Vec::new()
    } else if !options.by_version {
        let refs: Vec<&RunEvalSnapshot> = matched.iter().collect();
        vec![summarize_cohort("all".to_owned(), &refs)]
    } else {
        let mut buckets: BTreeMap<CohortSortKey, (String, Vec<&RunEvalSnapshot>)> = BTreeMap::new();
        for snap in &matched {
            let label = version_cohort_label(snap);
            let key = CohortSortKey::from_label(label);
            buckets
                .entry(key)
                .or_insert_with(|| (label.to_owned(), Vec::new()))
                .1
                .push(snap);
        }
        buckets
            .into_values()
            .map(|(label, bucket)| summarize_cohort(label, &bucket))
            .collect()
    };

    EvalReport {
        total_scanned,
        total_matched: matched.len(),
        options,
        cohorts,
        runs: matched,
    }
}

/// Formats an [`EvalReport`] as a deterministic Markdown/CLI summary table, rendering `None`
/// metrics as `"-"` (never fabricating `0.0`).
pub fn format_eval_report_table(report: &EvalReport) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "Swarm Eval Summary (matched {}/{} runs)",
        report.total_matched, report.total_scanned
    );
    if report.cohorts.is_empty() {
        out.push_str("No matching swarm runs found.\n");
        return out;
    }

    out.push_str(
        "| Cohort | N | Done | Wall s (med/p90) | Posts/Tkt (med/p90) | SpecC (med/p90) | Council (med/p90) | SpecRev (med/p90) | Repins | Rej | Overrides | Parks (med/p90) | Nudges | Escal (med/p90) | Jev ms (med/p90) | PR Fix (med/p90) |\n",
    );
    out.push_str(
        "| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |\n",
    );

    for c in &report.cohorts {
        let done = c.completion_rate.map_or_else(
            || "-".to_owned(),
            |rate| format!("{}/{} ({:.0}%)", c.completed_count, c.n, rate * 100.0),
        );
        let _ = writeln!(
            out,
            "| {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} |",
            c.cohort,
            c.n,
            done,
            format_metric_stats(c.wall_clock_secs, 0),
            format_metric_stats(c.posts_per_ticket, 1),
            format_metric_stats(c.spec_council_mean, 1),
            format_metric_stats(c.council_panel_mean, 1),
            format_metric_stats(c.spec_revisions_total, 1),
            c.spec_v2_repins_total,
            c.builder_rejections_total,
            c.gate_override_count,
            format_metric_stats(c.premature_parks, 1),
            c.stall_nudges_total,
            format_metric_stats(c.human_escalations, 1),
            format_metric_stats(c.jev_avg_latency_ms, 0),
            format_metric_stats(c.pr_fix_rounds, 1),
        );
    }

    out
}

fn format_metric_stats(stats: Option<MetricStats>, decimals: usize) -> String {
    match stats {
        None => "-".to_owned(),
        Some(s) => format!("{:.prec$}/{:.prec$}", s.median, s.p90, prec = decimals),
    }
}

fn snapshot_sort_timestamp(snap: &RunEvalSnapshot) -> Option<DateTime<Utc>> {
    snap.started_at_utc
        .as_deref()
        .or(snap.finished_at_utc.as_deref())
        .and_then(|ts| DateTime::parse_from_rfc3339(ts).ok())
        .map(|dt| dt.with_timezone(&Utc))
}

fn version_cohort_label(snap: &RunEvalSnapshot) -> &str {
    snap.swarm_runner_version
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("unknown")
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct CohortSortKey {
    bucket_rank: u8,
    semver: Option<(u64, u64, u64, bool, String)>,
    label: String,
}

impl CohortSortKey {
    fn from_label(label: &str) -> Self {
        if label == "unknown" {
            return Self {
                bucket_rank: 2,
                semver: None,
                label: label.to_owned(),
            };
        }
        if let Some(parsed) = parse_semver_key(label) {
            Self {
                bucket_rank: 0,
                semver: Some(parsed),
                label: label.to_owned(),
            }
        } else {
            Self {
                bucket_rank: 1,
                semver: None,
                label: label.to_owned(),
            }
        }
    }
}

fn parse_semver_key(raw: &str) -> Option<(u64, u64, u64, bool, String)> {
    let trimmed = raw.strip_prefix('v').unwrap_or(raw);
    let (core, rest) = match trimmed.split_once('-') {
        Some((c, r)) => (c, r),
        None => (trimmed, ""),
    };
    let mut parts = core.split('.');
    let major = parts.next()?.parse::<u64>().ok()?;
    let minor = parts.next()?.parse::<u64>().ok()?;
    let patch = parts.next()?.parse::<u64>().ok()?;
    if parts.next().is_some() {
        return None;
    }
    // Semver: pre-release identifiers (`is_release = false`) sort before final release (`true`).
    Some((major, minor, patch, rest.is_empty(), rest.to_owned()))
}

fn summarize_cohort(cohort: String, bucket: &[&RunEvalSnapshot]) -> EvalCohortSummary {
    let n = bucket.len();
    let completed_count = bucket.iter().filter(|s| s.outcome == "completed").count();
    let completion_rate = (n > 0).then(|| {
        let raw = usize_to_f64(completed_count) / usize_to_f64(n);
        (raw * 10_000.0).round() / 10_000.0
    });

    let wall_clock_vals: Vec<Option<f64>> = bucket
        .iter()
        .map(|s| s.wall_clock_secs.map(u64_to_f64))
        .collect();
    let board_post_vals: Vec<Option<f64>> = bucket
        .iter()
        .map(|s| Some(u64_to_f64(s.total_board_posts)))
        .collect();
    let posts_per_ticket_vals: Vec<Option<f64>> =
        bucket.iter().map(|s| Some(s.posts_per_ticket)).collect();
    let spec_council_vals: Vec<Option<f64>> = bucket.iter().map(|s| s.spec_council_mean).collect();
    let council_panel_vals: Vec<Option<f64>> =
        bucket.iter().map(|s| s.council_panel_mean).collect();
    let spec_rev_vals: Vec<Option<f64>> = bucket
        .iter()
        .map(|s| s.spec_revisions_total.map(u64_to_f64))
        .collect();
    let premature_park_vals: Vec<Option<f64>> = bucket
        .iter()
        .map(|s| s.premature_parks.map(u64_to_f64))
        .collect();
    let human_escalation_vals: Vec<Option<f64>> = bucket
        .iter()
        .map(|s| s.human_escalations.map(u64_to_f64))
        .collect();
    let jev_latency_vals: Vec<Option<f64>> = bucket.iter().map(|s| s.jev_avg_latency_ms).collect();
    let pr_fix_vals: Vec<Option<f64>> = bucket
        .iter()
        .map(|s| s.pr_fix_rounds.map(u64_to_f64))
        .collect();

    EvalCohortSummary {
        cohort,
        n,
        completed_count,
        completion_rate,
        wall_clock_secs: summarize_optional_f64(&wall_clock_vals),
        total_board_posts: summarize_optional_f64(&board_post_vals),
        posts_per_ticket: summarize_optional_f64(&posts_per_ticket_vals),
        spec_council_mean: summarize_optional_f64(&spec_council_vals),
        council_panel_mean: summarize_optional_f64(&council_panel_vals),
        spec_revisions_total: summarize_optional_f64(&spec_rev_vals),
        spec_v2_repins_total: bucket.iter().map(|s| s.spec_v2_repins).sum(),
        builder_rejections_total: bucket.iter().map(|s| s.builder_rejections).sum(),
        gate_override_count: bucket.iter().filter(|s| s.gate_override_used).count(),
        premature_parks: summarize_optional_f64(&premature_park_vals),
        stall_nudges_total: bucket.iter().map(|s| s.stall_nudges).sum(),
        human_escalations: summarize_optional_f64(&human_escalation_vals),
        jev_avg_latency_ms: summarize_optional_f64(&jev_latency_vals),
        pr_fix_rounds: summarize_optional_f64(&pr_fix_vals),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quantile_handles_boundary_and_nan_q() {
        assert_eq!(quantile(&[5.0, 15.0], f64::NAN), None);
        assert_eq!(quantile(&[5.0, 15.0], -0.5), Some(5.0));
        assert_eq!(quantile(&[5.0, 15.0], 1.5), Some(15.0));
        assert_eq!(quantile(&[42.0], 0.9), Some(42.0));
    }

    #[test]
    fn cohort_sort_orders_semver_numerically_with_unknown_last() {
        let mut keys = [
            CohortSortKey::from_label("unknown"),
            CohortSortKey::from_label("0.2.10"),
            CohortSortKey::from_label("0.2.2"),
            CohortSortKey::from_label("0.2.2-rc1"),
            CohortSortKey::from_label("0.2.9"),
            CohortSortKey::from_label("custom-dev"),
        ];
        keys.sort();
        let labels: Vec<&str> = keys.iter().map(|k| k.label.as_str()).collect();
        assert_eq!(
            labels,
            vec![
                "0.2.2-rc1",
                "0.2.2",
                "0.2.9",
                "0.2.10",
                "custom-dev",
                "unknown"
            ]
        );
    }
}
