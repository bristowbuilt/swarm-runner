//! Pure benchmark proof models, multi-trial statistics, JSON parsing, and gate evaluation.
//! Strictly 100% pure: zero filesystem, subprocess, network, async runtime, or adapter imports.

use std::collections::BTreeMap;

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::{Map, Value};

use crate::core::error::CoreError;

/// Minimum repeated trials required for a benchmark proof to satisfy the gate.
pub const MIN_BENCHMARK_TRIALS: u32 = 5;

/// Finite floating-point benchmark number with `-0.0` normalized to `0.0`.
#[derive(Debug, Clone, Copy)]
pub struct BenchNumber(f64);

impl BenchNumber {
    pub fn new(value: f64) -> Result<Self, CoreError> {
        if !value.is_finite() {
            return Err(CoreError::InvalidConfig(format!(
                "benchmark number must be finite (got {value})"
            )));
        }
        Ok(Self(if value == 0.0 { 0.0 } else { value }))
    }
    pub const fn get(self) -> f64 {
        self.0
    }
}

impl PartialEq for BenchNumber {
    fn eq(&self, other: &Self) -> bool {
        self.0.to_bits() == other.0.to_bits()
    }
}
impl Eq for BenchNumber {}

impl Serialize for BenchNumber {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_f64(self.0)
    }
}
impl<'de> Deserialize<'de> for BenchNumber {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        Self::new(f64::deserialize(d)?).map_err(serde::de::Error::custom)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BenchmarkDescriptor {
    pub name: String,
    pub rel_dir: String,
    pub exec_rel_path: String,
    pub skill_rel_path: Option<String>,
    pub baseline_rel_path: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExplainTheNumber {
    pub workload: String,
    pub dominant_limiter: String,
    pub measurement_hygiene: String,
}

pub fn validate_explain_the_number(explain: &ExplainTheNumber) -> Result<(), CoreError> {
    for (field, val) in [
        ("workload", explain.workload.as_str()),
        ("dominant_limiter", explain.dominant_limiter.as_str()),
        ("measurement_hygiene", explain.measurement_hygiene.as_str()),
    ] {
        if val.trim().is_empty() {
            return Err(CoreError::InvalidConfig(format!(
                "explain.{field} must not be empty"
            )));
        }
    }
    Ok(())
}

const fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BenchmarkMetric {
    pub name: String,
    pub unit: String,
    #[serde(default = "default_true")]
    pub lower_is_better: bool,
    pub trials: u32,
    pub median: BenchNumber,
    pub min: BenchNumber,
    pub max: BenchNumber,
    pub p95: BenchNumber,
    pub cv_pct: BenchNumber,
    #[serde(default)]
    pub errors: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub baseline_median: Option<BenchNumber>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delta_pct: Option<BenchNumber>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_regression_pct: Option<BenchNumber>,
    #[serde(default)]
    pub regressed: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub samples: Vec<BenchNumber>,
}

impl BenchmarkMetric {
    fn satisfies_gate(&self) -> bool {
        self.trials >= MIN_BENCHMARK_TRIALS
            && self.errors == 0
            && !self.regressed
            && self.min.get() <= self.median.get()
            && self.median.get() <= self.p95.get()
            && self.p95.get() <= self.max.get()
            && self.cv_pct.get() >= 0.0
    }
}

#[allow(
    clippy::struct_excessive_bools,
    reason = "persisted JSON record stores four independent benchmark outcome flags"
)]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BenchmarkRun {
    pub bench_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head_sha: Option<String>,
    pub passed: bool,
    pub teardown_clean: bool,
    pub git_clean: bool,
    pub leaked_processes: u32,
    pub trials: u32,
    pub errors: u32,
    pub regressed: bool,
    pub evidence_dir: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub metrics: Vec<BenchmarkMetric>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub explain: Option<ExplainTheNumber>,
    pub summary: String,
    pub recorded_at_utc: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runner: Option<String>,
}

impl BenchmarkRun {
    pub fn satisfies_gate(&self, current_head_sha: Option<&str>) -> bool {
        self.passed
            && self.teardown_clean
            && self.git_clean
            && self.leaked_processes == 0
            && self.trials >= MIN_BENCHMARK_TRIALS
            && self.errors == 0
            && !self.regressed
            && !self.metrics.is_empty()
            && self.metrics.iter().all(BenchmarkMetric::satisfies_gate)
            && self
                .explain
                .as_ref()
                .is_some_and(|e| validate_explain_the_number(e).is_ok())
            && current_head_sha.is_none_or(|h| self.head_sha.as_deref() == Some(h))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BenchmarkStats {
    pub trials: u32,
    pub median: BenchNumber,
    pub min: BenchNumber,
    pub max: BenchNumber,
    pub p95: BenchNumber,
    pub cv_pct: BenchNumber,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedBenchmarkResult {
    pub metrics: Vec<BenchmarkMetric>,
    pub explain: Option<ExplainTheNumber>,
    pub trials: u32,
    pub errors: u32,
    pub regressed: bool,
    pub summary: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BenchmarkGateStatus {
    pub passed: bool,
    pub missing_benchmarks: Vec<String>,
    pub detail: String,
}

pub fn validate_bench_name(name: &str) -> Result<(), CoreError> {
    let b = name.as_bytes();
    let ok = (1..=64).contains(&b.len())
        && !name.contains("..")
        && b[0].is_ascii_alphanumeric()
        && b.iter()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b'-'));
    ok.then_some(())
        .ok_or_else(|| CoreError::InvalidConfig(format!("invalid benchmark name '{name}'")))
}

pub fn compute_stats_from_samples(samples: &[f64]) -> Result<BenchmarkStats, CoreError> {
    if samples.is_empty() {
        return Err(CoreError::InvalidConfig(
            "benchmark samples must not be empty".into(),
        ));
    }
    let mut s: Vec<f64> = samples
        .iter()
        .map(|&v| BenchNumber::new(v).map(BenchNumber::get))
        .collect::<Result<_, _>>()?;
    s.sort_by(f64::total_cmp);
    let n = s.len();
    let trials = u32::try_from(n)
        .ok()
        .ok_or_else(|| CoreError::InvalidConfig("too many samples".into()))?;
    let (min, max) = (BenchNumber::new(s[0])?, BenchNumber::new(s[n - 1])?);
    let median = BenchNumber::new(if n % 2 == 1 {
        s[n / 2]
    } else {
        f64::midpoint(s[n / 2 - 1], s[n / 2])
    })?;
    let p95 = BenchNumber::new(
        s[(n.saturating_mul(95).saturating_add(99) / 100)
            .saturating_sub(1)
            .min(n - 1)],
    )?;
    let mean = s.iter().sum::<f64>() / f64::from(trials);
    let cv_raw = if n <= 1 || mean.abs() <= f64::EPSILON {
        0.0
    } else {
        let var = s.iter().map(|v| (v - mean).powi(2)).sum::<f64>() / f64::from(trials - 1);
        (var.sqrt() / mean.abs()) * 100.0
    };
    Ok(BenchmarkStats {
        trials,
        median,
        min,
        max,
        p95,
        cv_pct: BenchNumber::new(cv_raw)?,
    })
}

pub fn compute_baseline_delta(
    current: BenchNumber,
    baseline: BenchNumber,
    lower_is_better: bool,
    max_regression_pct: Option<BenchNumber>,
) -> (Option<BenchNumber>, bool) {
    let base = baseline.get();
    if base.abs() <= f64::EPSILON {
        return (None, false);
    }
    let Ok(delta) = BenchNumber::new(((current.get() - base) / base.abs()) * 100.0) else {
        return (None, false);
    };
    let regression = if lower_is_better {
        delta.get()
    } else {
        -delta.get()
    };
    (
        Some(delta),
        max_regression_pct.is_some_and(|lim| regression > lim.get()),
    )
}

pub fn parse_benchmark_result_json(
    raw: &str,
    baseline_raw: Option<&str>,
    max_regression_override: Option<f64>,
) -> Result<ParsedBenchmarkResult, CoreError> {
    let override_lim = max_regression_override
        .map(|v| {
            BenchNumber::new(v).and_then(|n| {
                (n.get() >= 0.0).then_some(n).ok_or_else(|| {
                    CoreError::InvalidConfig("max_regression_pct must be >= 0".into())
                })
            })
        })
        .transpose()?;
    let root_val = extract_json_object(raw)?;
    let root = root_val
        .as_object()
        .ok_or_else(|| CoreError::InvalidConfig("result must be JSON object".into()))?;
    let (base_map, base_lim) = baseline_raw
        .map(parse_baseline_json)
        .transpose()?
        .unwrap_or_default();
    let fallback_lim = opt_non_neg_num(root, "max_regression_pct")?.or(base_lim);
    let top_trials = opt_u32(root, "trials");
    let raw_m = root
        .get("metrics")
        .ok_or_else(|| CoreError::InvalidConfig("result missing 'metrics'".into()))?;
    let metrics =
        parse_metrics_collection(raw_m, top_trials, &base_map, override_lim, fallback_lim)?;
    let explain = root
        .get("explain")
        .or_else(|| root.get("explain_the_number"))
        .and_then(Value::as_object)
        .map(|o| ExplainTheNumber {
            workload: str_or_empty(o, "workload"),
            dominant_limiter: str_or_empty(o, "dominant_limiter"),
            measurement_hygiene: str_or_empty(o, "measurement_hygiene"),
        });
    let trials = top_trials.unwrap_or_else(|| metrics.iter().map(|m| m.trials).min().unwrap_or(0));
    let m_errs = metrics.iter().fold(0u32, |a, m| a.saturating_add(m.errors));
    let errors = opt_u32(root, "errors").unwrap_or(0).max(m_errs);
    let regressed = root
        .get("regressed")
        .and_then(Value::as_bool)
        .unwrap_or(false)
        || metrics.iter().any(|m| m.regressed);
    Ok(ParsedBenchmarkResult {
        metrics,
        explain,
        trials,
        errors,
        regressed,
        summary: first_str(root, &["summary"]),
    })
}

pub fn evaluate_benchmark_runs(
    discovered: &[String],
    runs: &[BenchmarkRun],
    current_head_sha: Option<&str>,
) -> BenchmarkGateStatus {
    if discovered.is_empty() {
        if let Some(latest) = runs.last()
            && latest.satisfies_gate(current_head_sha)
        {
            return BenchmarkGateStatus {
                passed: true,
                missing_benchmarks: Vec::new(),
                detail: format!("Benchmark '{}' passed cleanly on HEAD.", latest.bench_name),
            };
        }
        return BenchmarkGateStatus {
            passed: false,
            missing_benchmarks: Vec::new(),
            detail: "No executable `.swarm/bench/<name>/bench` lever discovered and no passing benchmark run recorded on HEAD.".into(),
        };
    }
    let missing_benchmarks: Vec<String> = discovered
        .iter()
        .filter(|b| {
            !runs
                .iter()
                .rev()
                .find(|r| r.bench_name == **b)
                .is_some_and(|r| r.satisfies_gate(current_head_sha))
        })
        .cloned()
        .collect();
    let passed = missing_benchmarks.is_empty();
    let detail = if passed {
        format!(
            "All {} benchmark(s) passed cleanly on HEAD (>= {MIN_BENCHMARK_TRIALS} trials, 0 errors, no regression).",
            discovered.len()
        )
    } else {
        format!(
            "Benchmark(s) missing a clean passing run on HEAD: {}.",
            missing_benchmarks.join(", ")
        )
    };
    BenchmarkGateStatus {
        passed,
        missing_benchmarks,
        detail,
    }
}

type BaselineMap = BTreeMap<String, (BenchNumber, Option<BenchNumber>)>;

fn parse_baseline_json(raw: &str) -> Result<(BaselineMap, Option<BenchNumber>), CoreError> {
    let val: Value = serde_json::from_str(raw.trim())
        .map_err(|e| CoreError::InvalidConfig(format!("invalid baseline JSON: {e}")))?;
    let obj = val
        .as_object()
        .ok_or_else(|| CoreError::InvalidConfig("baseline JSON must be object".into()))?;
    let mut map = BaselineMap::new();
    match obj.get("metrics") {
        Some(Value::Array(items)) => {
            for o in items.iter().filter_map(Value::as_object) {
                if let (Some(n), Some(m)) = (first_str(o, &["name", "id"]), opt_num(o, "median")?) {
                    map.insert(n, (m, opt_non_neg_num(o, "max_regression_pct")?));
                }
            }
        }
        Some(Value::Object(m)) => collect_baseline_map(m, &mut map)?,
        None => collect_baseline_map(obj, &mut map)?,
        _ => {}
    }
    Ok((map, opt_non_neg_num(obj, "max_regression_pct")?))
}

fn collect_baseline_map(src: &Map<String, Value>, out: &mut BaselineMap) -> Result<(), CoreError> {
    for (k, v) in src {
        let key = k.trim();
        if key == "max_regression_pct" || key.is_empty() {
            continue;
        }
        if let Some(n) = v.as_f64() {
            out.insert(key.to_owned(), (BenchNumber::new(n)?, None));
        } else if let Some(sub) = v.as_object()
            && let Some(m) = opt_num(sub, "median")?
        {
            out.insert(
                key.to_owned(),
                (m, opt_non_neg_num(sub, "max_regression_pct")?),
            );
        }
    }
    Ok(())
}

fn parse_metrics_collection(
    raw: &Value,
    top_trials: Option<u32>,
    baselines: &BaselineMap,
    override_lim: Option<BenchNumber>,
    fallback_lim: Option<BenchNumber>,
) -> Result<Vec<BenchmarkMetric>, CoreError> {
    let mut out = Vec::new();
    match raw {
        Value::Array(items) => {
            for item in items {
                let o = item.as_object().ok_or_else(|| {
                    CoreError::InvalidConfig("metric entry must be object".into())
                })?;
                let n = first_str(o, &["name", "id"])
                    .ok_or_else(|| CoreError::InvalidConfig("metric missing 'name'".into()))?;
                out.push(parse_metric(
                    n,
                    o,
                    top_trials,
                    baselines,
                    override_lim,
                    fallback_lim,
                )?);
            }
        }
        Value::Object(map) => {
            for (k, v) in map {
                let n = k.trim();
                if n.is_empty() {
                    continue;
                }
                let o = v.as_object().ok_or_else(|| {
                    CoreError::InvalidConfig(format!("metric '{n}' must be object"))
                })?;
                out.push(parse_metric(
                    n.to_owned(),
                    o,
                    top_trials,
                    baselines,
                    override_lim,
                    fallback_lim,
                )?);
            }
        }
        _ => {
            return Err(CoreError::InvalidConfig(
                "benchmark 'metrics' must be array or object".into(),
            ));
        }
    }
    Ok(out)
}

fn parse_metric(
    name: String,
    obj: &Map<String, Value>,
    top_trials: Option<u32>,
    baselines: &BaselineMap,
    override_lim: Option<BenchNumber>,
    fallback_lim: Option<BenchNumber>,
) -> Result<BenchmarkMetric, CoreError> {
    let lower_is_better = obj
        .get("lower_is_better")
        .and_then(Value::as_bool)
        .unwrap_or_else(|| {
            !obj.get("higher_is_better")
                .and_then(Value::as_bool)
                .unwrap_or(false)
        });
    let raw_samples: Vec<f64> = match obj.get("samples") {
        Some(Value::Array(arr)) => arr
            .iter()
            .map(|v| {
                v.as_f64()
                    .ok_or_else(|| {
                        CoreError::InvalidConfig(format!("metric '{name}' non-numeric sample"))
                    })
                    .and_then(|n| BenchNumber::new(n).map(BenchNumber::get))
            })
            .collect::<Result<_, _>>()?,
        Some(_) => {
            return Err(CoreError::InvalidConfig(format!(
                "metric '{name}' samples must be array"
            )));
        }
        None => Vec::new(),
    };
    let derived = (!raw_samples.is_empty())
        .then(|| compute_stats_from_samples(&raw_samples))
        .transpose()?;
    let samples = raw_samples
        .iter()
        .map(|&v| BenchNumber::new(v))
        .collect::<Result<Vec<_>, _>>()?;
    let need = |k: &str, fb: Option<BenchNumber>| -> Result<BenchNumber, CoreError> {
        opt_num(obj, k)?
            .or(fb)
            .ok_or_else(|| CoreError::InvalidConfig(format!("metric '{name}' missing '{k}'")))
    };
    let (median, min, max, p95, cv_pct) = (
        need("median", derived.map(|s| s.median))?,
        need("min", derived.map(|s| s.min))?,
        need("max", derived.map(|s| s.max))?,
        need("p95", derived.map(|s| s.p95))?,
        need("cv_pct", derived.map(|s| s.cv_pct))?,
    );
    let base_entry = baselines.get(&name).copied();
    let baseline_median = opt_num(obj, "baseline_median")?.or_else(|| base_entry.map(|b| b.0));
    let max_regression_pct = override_lim
        .or(opt_non_neg_num(obj, "max_regression_pct")?)
        .or_else(|| base_entry.and_then(|b| b.1))
        .or(fallback_lim);
    let (delta_pct, calc_reg) = match baseline_median {
        Some(base) => compute_baseline_delta(median, base, lower_is_better, max_regression_pct),
        None => (opt_num(obj, "delta_pct")?, false),
    };
    Ok(BenchmarkMetric {
        name,
        unit: str_or_empty(obj, "unit"),
        lower_is_better,
        trials: opt_u32(obj, "trials")
            .or_else(|| derived.map(|s| s.trials))
            .or(top_trials)
            .unwrap_or(0),
        median,
        min,
        max,
        p95,
        cv_pct,
        errors: opt_u32(obj, "errors").unwrap_or(0),
        baseline_median,
        delta_pct,
        max_regression_pct,
        regressed: calc_reg
            || obj
                .get("regressed")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        samples,
    })
}

fn extract_json_object(raw: &str) -> Result<Value, CoreError> {
    let t = raw.trim();
    if let Ok(v) = serde_json::from_str::<Value>(t)
        && v.is_object()
    {
        return Ok(v);
    }
    t.lines()
        .rev()
        .map(str::trim)
        .filter(|l| l.starts_with('{'))
        .find_map(|l| {
            serde_json::from_str::<Value>(l)
                .ok()
                .filter(Value::is_object)
        })
        .ok_or_else(|| {
            CoreError::InvalidConfig("benchmark output lacked a valid JSON object".into())
        })
}

fn opt_num(obj: &Map<String, Value>, key: &str) -> Result<Option<BenchNumber>, CoreError> {
    match obj.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_f64()
            .ok_or_else(|| CoreError::InvalidConfig(format!("'{key}' must be a finite number")))
            .and_then(BenchNumber::new)
            .map(Some),
    }
}
fn opt_non_neg_num(obj: &Map<String, Value>, key: &str) -> Result<Option<BenchNumber>, CoreError> {
    let Some(n) = opt_num(obj, key)? else {
        return Ok(None);
    };
    if n.get() < 0.0 {
        return Err(CoreError::InvalidConfig(format!("{key} must be >= 0")));
    }
    Ok(Some(n))
}
fn opt_u32(obj: &Map<String, Value>, key: &str) -> Option<u32> {
    obj.get(key)
        .and_then(Value::as_u64)
        .and_then(|n| u32::try_from(n).ok())
}
fn first_str(obj: &Map<String, Value>, keys: &[&str]) -> Option<String> {
    keys.iter().find_map(|k| {
        let s = obj.get(*k)?.as_str()?.trim();
        (!s.is_empty()).then(|| s.to_owned())
    })
}
fn str_or_empty(obj: &Map<String, Value>, key: &str) -> String {
    obj.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or_default()
        .to_owned()
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "unit tests")]
mod tests {
    use super::*;

    fn ok_run(name: &str, head: &str) -> BenchmarkRun {
        let raw = format!(
            r#"{{"bench_name":"{name}","head_sha":"{head}","passed":true,"teardown_clean":true,"git_clean":true,"leaked_processes":0,"trials":5,"errors":0,"regressed":false,"evidence_dir":"ev","metrics":[{{"name":"lat","unit":"ms","lower_is_better":true,"trials":5,"median":12.0,"min":10.0,"max":14.0,"p95":14.0,"cv_pct":12.5,"errors":0,"regressed":false}}],"explain":{{"workload":"10k rows","dominant_limiter":"cpu","measurement_hygiene":"5 trials release"}},"summary":"ok","recorded_at_utc":"2026-12-10T00:00:00Z"}}"#
        );
        serde_json::from_str(&raw).unwrap()
    }

    #[test]
    fn bench_number_names_and_explain_validation() {
        for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            assert!(BenchNumber::new(bad).is_err());
        }
        let (nz, pz) = (
            BenchNumber::new(-0.0).unwrap(),
            BenchNumber::new(0.0).unwrap(),
        );
        assert_eq!(
            (nz, serde_json::from_str::<BenchNumber>("-0.0").unwrap()),
            (pz, pz)
        );
        assert!(validate_bench_name("api_p95-v1.0").is_ok());
        for bad in ["", ".", "..", "a..b", "a/b", "a\\b", "-bad", "a b"] {
            assert!(validate_bench_name(bad).is_err(), "{bad:?}");
        }
        let mut ex = ok_run("a", "h1").explain.unwrap();
        assert!(validate_explain_the_number(&ex).is_ok());
        ex.dominant_limiter = "  ".into();
        assert!(validate_explain_the_number(&ex).is_err());
    }

    #[test]
    fn stats_baseline_delta_and_json_parsing() {
        let st = compute_stats_from_samples(&[10.0, 20.0, 30.0, 40.0, 50.0]).unwrap();
        assert_eq!(
            (
                st.trials,
                st.min.get(),
                st.median.get(),
                st.p95.get(),
                st.max.get()
            ),
            (5, 10.0, 30.0, 50.0, 50.0)
        );
        assert!(st.cv_pct.get() > 50.0);
        let n = |v| BenchNumber::new(v).unwrap();
        assert_eq!(
            compute_baseline_delta(n(115.0), n(100.0), true, Some(n(10.0))),
            (Some(n(15.0)), true)
        );
        assert_eq!(
            compute_baseline_delta(n(85.0), n(100.0), false, Some(n(10.0))),
            (Some(n(-15.0)), true)
        );
        assert_eq!(
            compute_baseline_delta(n(5.0), n(0.0), true, Some(n(1.0))),
            (None, false)
        );
        let raw = "log\n{\"metrics\":[{\"name\":\"p50\",\"unit\":\"ms\",\"samples\":[10,12,11,13,14]}],\"explain\":{\"workload\":\"w\",\"dominant_limiter\":\"cpu\",\"measurement_hygiene\":\"clean\"}}";
        let base = r#"{"metrics":{"p50":{"median":10.0,"max_regression_pct":15.0}}}"#;
        let parsed = parse_benchmark_result_json(raw, Some(base), None).unwrap();
        assert_eq!(
            (
                parsed.trials,
                parsed.metrics[0].median.get(),
                parsed.metrics[0].delta_pct.unwrap().get()
            ),
            (5, 12.0, 20.0)
        );
        assert!(parsed.regressed && parsed.metrics[0].regressed);
        assert!(
            !parse_benchmark_result_json(raw, Some(base), Some(25.0))
                .unwrap()
                .regressed
        );
        let neg_base = r#"{"max_regression_pct":-5.0,"metrics":{"p50":{"median":10.0}}}"#;
        assert!(parse_benchmark_result_json(raw, Some(neg_base), None).is_err());
    }

    #[test]
    fn gate_enforces_trials_errors_regression_explain_and_head() {
        let ok = ok_run("api", "h1");
        assert!(ok.satisfies_gate(Some("h1")) && !ok.satisfies_gate(Some("h2")));
        assert!(
            evaluate_benchmark_runs(&["api".into()], std::slice::from_ref(&ok), Some("h1")).passed
        );
        assert!(!evaluate_benchmark_runs(&[], &[], Some("h1")).passed);
        let mut few = ok.clone();
        few.trials = 4;
        assert!(!few.satisfies_gate(Some("h1")));
        let mut no_ex = ok.clone();
        no_ex.explain = None;
        assert!(!no_ex.satisfies_gate(Some("h1")));
        let mut bad_ord = ok.clone();
        bad_ord.metrics[0].min = BenchNumber::new(99.0).unwrap();
        assert!(!bad_ord.satisfies_gate(Some("h1")));
        let mut reg = ok.clone();
        reg.metrics[0].regressed = true;
        assert!(!reg.satisfies_gate(Some("h1")));
        let res = evaluate_benchmark_runs(&["api".into()], &[ok, reg], Some("h1"));
        assert!(!res.passed && res.missing_benchmarks == vec!["api".to_owned()]);
    }
}
