use std::fs;
use std::path::Path;

use serde_json::{Value, json};

use crate::adapters::benchmark::{BenchmarkRunOptions, discover_benchmarks, run_benchmark};
use crate::adapters::broker::SwarmBroker;
use crate::adapters::config::default_hub_home;
use crate::adapters::formal::{FormalCheckOptions, run_formal_check};
use crate::adapters::verify_pack::{
    VerifyPackRunOptions, discover_verification_packs, run_verification_pack,
};
use crate::core::benchmark::MIN_BENCHMARK_TRIALS;
use crate::core::completion::{SafetyProof, is_independent_qa_role};
use crate::core::types::{MemberName, RoleId};

pub(super) fn handle_verify_tool(
    broker: &SwarmBroker,
    actor: &MemberName,
    args: &Value,
) -> Result<Value, String> {
    let action = args
        .get("action")
        .and_then(Value::as_str)
        .ok_or_else(|| "missing verify 'action'".to_owned())?;
    match action {
        "status" => handle_verify_status(broker, args),
        "run_spec_tests" => {
            let spec_id =
                opt_trimmed_str(args, "spec_id").ok_or_else(|| "missing 'spec_id'".to_owned())?;
            let member = match opt_trimmed_str(args, "member") {
                Some(raw) => Some(MemberName::parse_any(&raw).map_err(|e| e.to_string())?),
                None => None,
            };
            let mutation_kill_rate_pct = super::mcp_qa::parse_mutation_kill_rate_pct(args)?;
            let force = match args.get("force") {
                None | Some(Value::Null) => false,
                Some(v) => v
                    .as_bool()
                    .ok_or_else(|| "'force' must be a boolean".to_owned())?,
            };
            let (spec, proof) = super::off_the_async_threads(|| {
                broker.run_spec_tests_with_options(
                    actor,
                    &spec_id,
                    member.as_ref(),
                    mutation_kill_rate_pct,
                    force,
                )
            })
            .map_err(|e| e.to_string())?;
            Ok(json!({
                "ok": true,
                "spec": spec,
                "proof": proof,
            }))
        }
        "record_blast_radius" => {
            let raw_proofs = args
                .get("proofs")
                .or_else(|| args.get("safety_proofs"))
                .ok_or_else(|| "missing 'proofs' array".to_owned())?;
            let proofs: Vec<SafetyProof> = serde_json::from_value(raw_proofs.clone())
                .map_err(|e| format!("invalid 'proofs': {e}"))?;
            let whole_run = args
                .get("whole_run")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            let summary = args.get("summary").and_then(Value::as_str);
            let proof = broker
                .record_blast_radius(actor, whole_run, proofs, summary)
                .map_err(|e| e.to_string())?;
            Ok(json!({
                "ok": true,
                "proof": proof,
            }))
        }
        "record_signoff" => super::mcp_qa::handle_pdd_record_signoff(broker, actor, args),
        "record_visual_waiver" => {
            let reason = args
                .get("reason")
                .and_then(Value::as_str)
                .ok_or_else(|| "missing 'reason' for record_visual_waiver".to_owned())?;
            let waiver = broker
                .record_visual_waiver(actor, reason)
                .map_err(|e| e.to_string())?;
            Ok(json!({
                "ok": true,
                "waiver": waiver,
            }))
        }
        other => Err(format!("unsupported verify action '{other}'")),
    }
}

fn handle_verify_status(broker: &SwarmBroker, args: &Value) -> Result<Value, String> {
    let include_history = match args.get("include_history") {
        None | Some(Value::Null) => false,
        Some(v) => v
            .as_bool()
            .ok_or_else(|| "'include_history' must be a boolean".to_owned())?,
    };
    let (head_sha, gate) = broker
        .evaluate_completion_gate_with_head(None)
        .map_err(|e| e.to_string())?;
    let ledger = broker
        .get_verification_ledger()
        .map_err(|e| e.to_string())?;
    let mut gate_obj = serde_json::Map::with_capacity(4);
    gate_obj.insert("passed".to_owned(), Value::Bool(gate.passed));
    gate_obj.insert("overridden".to_owned(), Value::Bool(gate.overridden));
    if let Some(reason) = gate.override_reason {
        gate_obj.insert("override_reason".to_owned(), Value::String(reason));
    }
    gate_obj.insert(
        "blockers".to_owned(),
        serde_json::to_value(&gate.blockers).map_err(|e| e.to_string())?,
    );

    let (proofs_json, omitted_count) = if include_history {
        let proofs = ledger
            .proofs
            .iter()
            .map(|p| {
                let mut val = serde_json::to_value(p).map_err(|e| e.to_string())?;
                attach_signoff_findings(p, &mut val, &ledger)?;
                Ok(val)
            })
            .collect::<Result<Vec<_>, String>>()?;
        (Value::Array(proofs), 0usize)
    } else {
        let head_proofs: Vec<Value> = ledger
            .proofs
            .iter()
            .filter(|p| {
                head_sha
                    .as_deref()
                    .is_none_or(|sha| p.commit_sha.as_deref() == Some(sha))
            })
            .map(|p| {
                let mut val = compact_proof_summary(p);
                attach_signoff_findings(p, &mut val, &ledger)?;
                Ok(val)
            })
            .collect::<Result<Vec<_>, String>>()?;
        let omitted = ledger.proofs.len().saturating_sub(head_proofs.len());
        (Value::Array(head_proofs), omitted)
    };

    let mut out = serde_json::Map::with_capacity(6);
    out.insert("head_sha".to_owned(), json!(head_sha));
    out.insert(
        "obligations".to_owned(),
        serde_json::to_value(&gate.obligations).map_err(|e| e.to_string())?,
    );
    out.insert("proofs".to_owned(), proofs_json);
    if omitted_count > 0 {
        out.insert("historical_proofs_omitted".to_owned(), json!(omitted_count));
    }
    if let Some(jev_summary) = broker.jev_status_summary().map_err(|e| e.to_string())? {
        out.insert(
            "jev".to_owned(),
            serde_json::to_value(&jev_summary).map_err(|e| e.to_string())?,
        );
    }
    if let Some(council) = broker.council_status_compact().map_err(|e| e.to_string())? {
        out.insert("council".to_owned(), council);
    }
    out.insert("gate".to_owned(), Value::Object(gate_obj));
    Ok(Value::Object(out))
}

fn compact_proof_summary(proof: &crate::core::completion::ProofRecord) -> Value {
    json!({
        "kind": proof.kind,
        "commit_sha": proof.commit_sha,
        "runner": proof.runner,
        "runner_role": proof.runner_role,
        "passed": proof.passed,
        "summary": proof.summary,
        "recorded_at_utc": proof.recorded_at_utc,
    })
}

fn attach_signoff_findings(
    proof: &crate::core::completion::ProofRecord,
    obj: &mut Value,
    ledger: &crate::core::completion::VerificationLedger,
) -> Result<(), String> {
    if proof.kind != crate::core::completion::ProofKind::ReviewSignOff {
        return Ok(());
    }
    if let Some(sf) = ledger
        .signoff_findings
        .iter()
        .find(|f| f.runner == proof.runner && f.recorded_at_utc == proof.recorded_at_utc)
        && !sf.findings.is_empty()
        && let Some(map) = obj.as_object_mut()
    {
        map.insert(
            "findings".to_owned(),
            serde_json::to_value(&sf.findings).map_err(|e| e.to_string())?,
        );
    }
    Ok(())
}

pub(super) fn verify_tool_descriptor() -> Value {
    json!({
        "name": "verify",
        "description": "Unified Verification v2 tool (status, run_spec_tests, record_blast_radius, record_signoff, record_visual_waiver). `status` returns live orthogonal obligations, a compact HEAD-relevant proof summary (pass `include_history: true` for the full historical ledger), and completion gate status anchored to HEAD. `run_spec_tests` executes a locked spec's build/test commands in the target workspace and records a `spec_tests` proof (plus optional `mutation_check` when `mutation_kill_rate_pct` is provided). `record_blast_radius` records executed Step-1..4 blast-radius safety proofs on HEAD (Standard/Formal runs require a passing Step-4 proof). `record_signoff` records an independent reviewer/QA sign-off on a builder tip or `whole_run: true` at HEAD (and triggers the merge queue on builder approval). `record_visual_waiver` (coordinator only) records an explicit non-empty `@visual-critic` waiver anchored to current repo HEAD for non-visual changes in UI profiles.",
        "inputSchema": {
            "type": "object",
            "required": ["action"],
            "properties": {
                "action": {
                    "type": "string",
                    "enum": ["status", "run_spec_tests", "record_blast_radius", "record_signoff", "record_visual_waiver"]
                },
                "include_history": {
                    "type": "boolean",
                    "description": "status: when true, return the full historical ledger proofs array instead of the compact HEAD-relevant summary (default: false)."
                },
                "spec_id": {
                    "type": "string",
                    "description": "run_spec_tests: locked PDD spec_id to execute and verify."
                },
                "member": {
                    "type": "string",
                    "description": "run_spec_tests: worker workspace holding the built work (defaults to the spec's live unmerged builder, else caller). record_signoff: the builder reviewed (triggers merge queue on approval)."
                },
                "mutation_kill_rate_pct": {
                    "type": "integer",
                    "minimum": 0,
                    "maximum": 100,
                    "description": "run_spec_tests: optional observed mutation kill rate (0..=100) recorded when mutation testing is enabled."
                },
                "force": {
                    "type": "boolean",
                    "description": "run_spec_tests: bypass clean-commit spec-test cache and re-execute build/test commands from scratch."
                },
                "whole_run": {
                    "type": "boolean",
                    "description": "record_blast_radius (default true) / record_signoff: anchor proof or sign-off to the whole run at repo root HEAD."
                },
                "proofs": super::mcp_qa::safety_proofs_schema(),
                "safety_proofs": super::mcp_qa::safety_proofs_schema(),
                "approved": {
                    "type": "boolean",
                    "description": "record_signoff: whether the reviewed commit is approved."
                },
                "summary": {
                    "type": "string",
                    "description": "record_signoff (required) / record_blast_radius (optional): concise verification summary."
                },
                "evidence": {
                    "type": "string",
                    "description": "record_signoff: concrete verification evidence."
                },
                "checks_run": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "record_signoff: commands/checks executed during review."
                },
                "findings": {
                    "type": "array",
                    "description": "record_signoff: the review's structured findings; a rejection without any is recorded with an advisory_warning.",
                    "items": {
                        "type": "object",
                        "properties": {
                            "severity": { "type": "string", "enum": ["P0", "P1", "P2"] },
                            "file": { "type": "string" },
                            "line": { "type": "integer", "minimum": 1 },
                            "issue": { "type": "string" },
                            "suggested_fix": { "type": "string" },
                            "regression_test": { "type": "string", "description": "the test that would have caught it" }
                        },
                        "required": ["severity", "file", "issue"]
                    }
                },
                "reason": {
                    "type": "string",
                    "description": "record_visual_waiver: explicit non-empty coordinator reason waiving the default @visual-critic gate on HEAD."
                }
            }
        }
    })
}

pub(super) fn handle_run_verification_pack(
    broker: &SwarmBroker,
    actor: &MemberName,
    args: &Value,
) -> Result<Value, String> {
    let role = require_independent_verifier(broker, actor, "run_verification_pack")?;

    let pack_name = resolve_pack_name(broker.repo_root(), args)?;
    let target = opt_trimmed_str(args, "target").unwrap_or_else(|| "all".to_owned());
    let seed = match args.get("seed") {
        None | Some(Value::Null) => None,
        Some(v) => Some(
            v.as_bool()
                .ok_or_else(|| "'seed' must be a boolean".to_owned())?,
        ),
    };

    let run = run_verification_pack(VerifyPackRunOptions {
        repo_root: broker.repo_root().to_path_buf(),
        run_dir: broker.run_dir().to_path_buf(),
        pack_name,
        target,
        seed,
        runner: Some(actor.as_str().to_owned()),
    })
    .map_err(|e| e.to_string())?;

    broker
        .record_verification_pack_run_by(actor, role, run.clone())
        .map_err(|e| e.to_string())?;
    serde_json::to_value(run).map_err(|e| e.to_string())
}

fn resolve_pack_name(repo_root: &Path, args: &Value) -> Result<String, String> {
    if let Some(name) = opt_trimmed_str(args, "pack").or_else(|| opt_trimmed_str(args, "pack_name"))
    {
        return Ok(name);
    }
    let discovered = discover_verification_packs(repo_root);
    match discovered.as_slice() {
        [] => Err(
            "no verification packs discovered under .swarm/verify/*/ctl; pass 'pack' or add a pack"
                .to_owned(),
        ),
        [only] => Ok(only.name.clone()),
        many => {
            let names: Vec<&str> = many.iter().map(|p| p.name.as_str()).collect();
            Err(format!(
                "multiple verification packs discovered ({}); pass 'pack' to select one",
                names.join(", ")
            ))
        }
    }
}

pub(super) fn handle_run_formal_check(
    broker: &SwarmBroker,
    actor: &MemberName,
    args: &Value,
) -> Result<Value, String> {
    let role = require_independent_verifier(broker, actor, "run_formal_check")?;

    let (spec_path, cfg_path) = resolve_formal_paths(broker.repo_root(), args)?;
    let opts = FormalCheckOptions {
        repo_root: broker.repo_root().to_path_buf(),
        run_dir: broker.run_dir().to_path_buf(),
        hub_home: default_hub_home(),
        spec_path,
        cfg_path,
        view_path: opt_trimmed_str(args, "view_path"),
        broken_spec_path: opt_trimmed_str(args, "broken_spec_path"),
        broken_spec_content: opt_raw_non_empty_str(args, "broken_spec_content"),
        broken_cfg_path: opt_trimmed_str(args, "broken_cfg_path"),
        sync_commit_sha: opt_trimmed_str(args, "sync_commit_sha"),
        runner: Some(actor.as_str().to_owned()),
    };

    let run = run_formal_check(opts).map_err(|e| e.to_string())?;
    broker
        .record_formal_check_run_by(actor, role, run.clone())
        .map_err(|e| e.to_string())?;
    serde_json::to_value(run).map_err(|e| e.to_string())
}

pub(super) fn handle_run_benchmark(
    broker: &SwarmBroker,
    actor: &MemberName,
    args: &Value,
) -> Result<Value, String> {
    let role = require_independent_verifier(broker, actor, "run_benchmark")?;
    let bench_name = resolve_bench_name(broker.repo_root(), args)?;
    let trials = match args.get("trials") {
        None | Some(Value::Null) => MIN_BENCHMARK_TRIALS,
        Some(v) => v
            .as_u64()
            .and_then(|n| u32::try_from(n).ok())
            .filter(|&n| n >= 1)
            .ok_or_else(|| "'trials' must be a positive integer".to_owned())?,
    };
    let baseline_path =
        opt_trimmed_str(args, "baseline_path").or_else(|| opt_trimmed_str(args, "baseline"));
    let max_regression_pct = match args.get("max_regression_pct") {
        None | Some(Value::Null) => None,
        Some(v) => {
            let n = v
                .as_f64()
                .filter(|x| x.is_finite() && *x >= 0.0)
                .ok_or_else(|| "'max_regression_pct' must be a finite number >= 0".to_owned())?;
            Some(n)
        }
    };

    let run = run_benchmark(BenchmarkRunOptions {
        repo_root: broker.repo_root().to_path_buf(),
        run_dir: broker.run_dir().to_path_buf(),
        bench_name,
        trials,
        baseline_path,
        max_regression_pct,
        runner: Some(actor.as_str().to_owned()),
    })
    .map_err(|e| e.to_string())?;

    broker
        .record_benchmark_run_by(actor, role, run.clone())
        .map_err(|e| e.to_string())?;
    serde_json::to_value(run).map_err(|e| e.to_string())
}

fn resolve_bench_name(repo_root: &Path, args: &Value) -> Result<String, String> {
    if let Some(name) =
        opt_trimmed_str(args, "bench").or_else(|| opt_trimmed_str(args, "bench_name"))
    {
        return Ok(name);
    }
    let discovered = discover_benchmarks(repo_root);
    match discovered.as_slice() {
        [] => Err(
            "no benchmarks discovered under .swarm/bench/*/bench; pass 'bench' or add a benchmark lever"
                .to_owned(),
        ),
        [only] => Ok(only.name.clone()),
        many => {
            let names: Vec<&str> = many.iter().map(|b| b.name.as_str()).collect();
            Err(format!(
                "multiple benchmarks discovered ({}); pass 'bench' to select one",
                names.join(", ")
            ))
        }
    }
}

pub(super) fn run_benchmark_tool_descriptor() -> Value {
    json!({
        "name": "run_benchmark",
        "description": "Execute a repository-local benchmark lever (`.swarm/bench/<bench>/bench run --trials N --state-dir ... --evidence-dir ... [--baseline ...]`) in an isolated temp state directory outside the repo, validate multi-trial statistics (`trials >= 5`, `errors == 0`, `min <= median <= p95 <= max`, `cv_pct >= 0`), baseline regression thresholds, Explain-the-Number fields (`workload`, `dominant_limiter`, `measurement_hygiene`), clean teardown/0 leaked PIDs, and clean git status, and record a `benchmark` proof on HEAD in the unified verification ledger. Only an independent verifier (qa, visual-critic, reviewer, or formal-verifier) may run it.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "bench": {
                    "type": "string",
                    "description": "Benchmark name under `.swarm/bench/<bench>/bench`. Optional when exactly one benchmark is discovered."
                },
                "bench_name": {
                    "type": "string",
                    "description": "Alias for `bench`."
                },
                "trials": {
                    "type": "integer",
                    "minimum": 5,
                    "default": 5,
                    "description": "Number of repeated benchmark trials to run (at least 5 required to satisfy the benchmark gate)."
                },
                "baseline_path": {
                    "type": "string",
                    "description": "Optional repo-relative or run-dir path to a baseline JSON file (defaults to `.swarm/bench/<bench>/baseline.json` when present)."
                },
                "max_regression_pct": {
                    "type": "number",
                    "minimum": 0,
                    "description": "Optional override for maximum allowed regression percentage relative to baseline median."
                }
            }
        }
    })
}

pub(super) fn run_verification_pack_tool_descriptor() -> Value {
    json!({
        "name": "run_verification_pack",
        "description": "Run a persistent repository-local verification pack (`.swarm/verify/<pack>/ctl`: doctor, optional seed, verify target, teardown, process-leak and git-clean checks) and record the result in the verification ledger for the Standard/Formal completion gate. Parses `summary.json` entries from `features` (preferred) or `steps` (arrays or objects, reading `id`/`name`/`slug` and `passed`, `ok`, or `status` matching `pass`/`passed`/`ok`). Only an independent verifier (qa, visual-critic, reviewer, or formal-verifier) may run it.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "pack": {
                    "type": "string",
                    "description": "Verification pack name under `.swarm/verify/<pack>/ctl`. Optional when exactly one pack is discovered."
                },
                "pack_name": {
                    "type": "string",
                    "description": "Alias for `pack`."
                },
                "target": {
                    "type": "string",
                    "description": "Verification target passed to `ctl` (default: \"all\"; \"all\" is required to satisfy the completion gate)."
                },
                "seed": {
                    "type": "boolean",
                    "description": "Optional override controlling whether to run the pack seed step before verification."
                }
            }
        }
    })
}

pub(super) fn run_formal_check_tool_descriptor() -> Value {
    json!({
        "name": "run_formal_check",
        "description": "Run TLA+/TLC model checking with statechart Mermaid export and optional falsification check (`broken_spec_path` or `broken_spec_content`), recording the result in the verification ledger for the Formal verification gate (also triggered whenever `.swarm/formal/**` changes). Optional `.view.mjs` files must use strict named-only ESM exports (`export function state(vars)`, `export function step(action, from, to)`, optional `export function group(vars)`, `export const colors`, `export const title`; never `export default`, which exits 2). When a clean TLC pass exceeds statechart's 500-distinct-state chart budget and omits `chart.mmd`, the verbatim `report.md` is preserved and a bounded summary Mermaid chart is generated automatically. Only an independent verifier (qa, visual-critic, reviewer, or formal-verifier) may run it.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "spec_path": {
                    "type": "string",
                    "description": "Repo-relative path to the `.tla` specification file. May be omitted together with `cfg_path` when `.swarm/formal/` contains a single `.tla`/`.cfg` pair."
                },
                "cfg_path": {
                    "type": "string",
                    "description": "Repo-relative path to the TLC `.cfg` model configuration file."
                },
                "view_path": {
                    "type": "string",
                    "description": "Optional repo-relative path to a TLC statechart `.view.mjs` file. Must use strict named-only ESM exports (`export function state(vars)`, `export function step(action, from, to)`, optional `export function group(vars)`, `export const colors`, `export const title`); never `export default` (rejected with exit 2)."
                },
                "broken_spec_path": {
                    "type": "string",
                    "description": "Optional repo-relative path to a deliberately broken `.tla` spec to verify invariant falsification."
                },
                "broken_spec_content": {
                    "type": "string",
                    "description": "Optional inline TLA+ content for a deliberately broken spec to verify invariant falsification."
                },
                "broken_cfg_path": {
                    "type": "string",
                    "description": "Optional repo-relative path to a `.cfg` file paired with the broken falsification spec."
                },
                "sync_commit_sha": {
                    "type": "string",
                    "description": "Optional commit SHA linking the formal model to the synced implementation commit."
                }
            }
        }
    })
}

fn require_independent_verifier(
    broker: &SwarmBroker,
    actor: &MemberName,
    tool: &str,
) -> Result<RoleId, String> {
    let role = broker.member_role(actor).map_err(|e| e.to_string())?;
    if !is_independent_qa_role(role) {
        return Err(format!(
            "role '{}' cannot run {tool}; an independent qa, visual-critic, reviewer, or formal-verifier must run it",
            role.as_str()
        ));
    }
    Ok(role)
}

fn resolve_formal_paths(repo_root: &Path, args: &Value) -> Result<(String, String), String> {
    let spec = opt_trimmed_str(args, "spec_path");
    let cfg = opt_trimmed_str(args, "cfg_path");
    match (spec, cfg) {
        (Some(s), Some(c)) => Ok((s, c)),
        (Some(_), None) => Err("missing 'cfg_path' (required when 'spec_path' is set)".to_owned()),
        (None, Some(_)) => Err("missing 'spec_path' (required when 'cfg_path' is set)".to_owned()),
        (None, None) => discover_sole_formal_pair(repo_root),
    }
}

fn discover_sole_formal_pair(repo_root: &Path) -> Result<(String, String), String> {
    let formal_dir = repo_root.join(".swarm/formal");
    if !formal_dir.is_dir() {
        return Err(
            "missing 'spec_path' and 'cfg_path' (no `.swarm/formal/` directory found to auto-discover)"
                .to_owned(),
        );
    }
    let mut tla_files = Vec::new();
    let mut cfg_files = Vec::new();
    collect_formal_files(repo_root, &formal_dir, 0, &mut tla_files, &mut cfg_files);
    tla_files.sort();
    cfg_files.sort();

    match (tla_files.as_slice(), cfg_files.as_slice()) {
        ([spec], [cfg]) => Ok((spec.clone(), cfg.clone())),
        ([], []) => Err(
            "missing 'spec_path' and 'cfg_path' (no `.tla`/`.cfg` files found under `.swarm/formal/`)"
                .to_owned(),
        ),
        _ => Err(format!(
            "could not auto-discover a single `.tla`/`.cfg` pair under `.swarm/formal/` (found {} .tla: [{}]; {} .cfg: [{}]); pass explicit 'spec_path' and 'cfg_path'",
            tla_files.len(),
            tla_files.join(", "),
            cfg_files.len(),
            cfg_files.join(", ")
        )),
    }
}

fn collect_formal_files(
    repo_root: &Path,
    dir: &Path,
    depth: usize,
    tla_files: &mut Vec<String>,
    cfg_files: &mut Vec<String>,
) {
    if depth > 4 {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_symlink() {
            continue;
        }
        let path = entry.path();
        if file_type.is_dir() {
            let skip = entry
                .file_name()
                .to_str()
                .is_some_and(|n| n.starts_with('.') || matches!(n, "out" | "states" | "target"));
            if !skip {
                collect_formal_files(repo_root, &path, depth + 1, tla_files, cfg_files);
            }
            continue;
        }
        if !file_type.is_file() {
            continue;
        }
        let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
            continue;
        };
        let Ok(rel) = path.strip_prefix(repo_root) else {
            continue;
        };
        let rel_str = rel.to_string_lossy().replace('\\', "/");
        if ext.eq_ignore_ascii_case("tla") {
            tla_files.push(rel_str);
        } else if ext.eq_ignore_ascii_case("cfg") {
            cfg_files.push(rel_str);
        }
    }
}

fn opt_trimmed_str(args: &Value, key: &str) -> Option<String> {
    args.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
}

fn opt_raw_non_empty_str(args: &Value, key: &str) -> Option<String> {
    args.get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(ToOwned::to_owned)
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "unit tests assert MCP verify force-bypass contract directly"
)]
mod tests {
    use std::fs;
    use std::process::Command;

    use serde_json::json;
    use tempfile::TempDir;

    use super::{handle_verify_tool, verify_tool_descriptor};
    use crate::adapters::broker::{AddWorkerParams, SwarmBroker};
    use crate::adapters::config::ModelsConfig;
    use crate::core::types::{MemberName, ProofTier, RoleId, WorkflowMode, WorkspaceMode};

    fn git_in(dir: &std::path::Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@t"])
            .args(args)
            .current_dir(dir)
            .output()
            .expect("git");
        assert!(out.status.success());
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    }

    fn setup_verify_force_fixture() -> (TempDir, SwarmBroker, std::path::PathBuf) {
        let tmp = TempDir::new().expect("tempdir");
        let repo = tmp.path().join("repo");
        let run_dir = tmp.path().join("run");
        let log_file = tmp.path().join("spec.runs");
        fs::create_dir_all(&repo).expect("mkdir repo");
        fs::create_dir_all(&run_dir).expect("mkdir run");
        git_in(&repo, &["init", "-q"]);
        fs::write(repo.join("README.md"), "hi\n").expect("write");
        git_in(&repo, &["add", "-A"]);
        git_in(&repo, &["commit", "-q", "-m", "init"]);
        let c0 = git_in(&repo, &["rev-parse", "HEAD"]);

        let (broker, _tok) =
            SwarmBroker::open_with_models_config(repo, run_dir, ModelsConfig::default())
                .expect("broker");
        broker.set_workflow_mode(WorkflowMode::Standard).unwrap();
        broker.set_inherit_workspace_consent(true).unwrap();
        let coord = MemberName::coordinator();
        let add = |name: &str, role: RoleId, ws: WorkspaceMode| {
            broker
                .add_worker(
                    &coord,
                    AddWorkerParams {
                        name: name.to_owned(),
                        role,
                        brief: name.to_owned(),
                        model: None,
                        workspace: ws,
                        channels: vec!["main".to_owned()],
                        fork: None,
                        owned_paths: Vec::new(),
                    },
                )
                .expect("add")
                .workspace_path
        };
        add("spec-a", RoleId::SpecAuthor, WorkspaceMode::Inherit);
        let b_ws = add("b1", RoleId::Builder, WorkspaceMode::Share);
        add("qa1", RoleId::Qa, WorkspaceMode::Inherit);
        add("rev1", RoleId::Reviewer, WorkspaceMode::Inherit);
        let spec_a = MemberName::parse_any("spec-a").unwrap();
        let b1 = MemberName::parse_any("b1").unwrap();
        let rev1 = MemberName::parse_any("rev1").unwrap();

        let cmd = format!(
            "echo run >> \"{}\"; test -f ok.flag",
            log_file.to_string_lossy().replace('\\', "/")
        );
        broker
            .submit_pdd_spec(
                &spec_a,
                "s1".to_owned(),
                vec!["INV".to_owned()],
                vec!["README.md".to_owned()],
                Some(ProofTier::Standard),
                Some(cmd),
                None,
            )
            .unwrap();
        broker.approve_invariants_as_member(&rev1, "s1").unwrap();
        broker.assign_pdd_builder(&coord, "s1", &b1).unwrap();
        broker.lock_pdd_spec(&coord, "s1", Some(c0)).unwrap();

        let b_path = std::path::PathBuf::from(&b_ws);
        fs::write(b_path.join("ok.flag"), "1\n").unwrap();
        git_in(&b_path, &["add", "-A"]);
        git_in(&b_path, &["commit", "-q", "-m", "pass"]);
        (tmp, broker, log_file)
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn verify_schema_exposes_force_and_forwards_to_run_spec_tests() {
        let schema = verify_tool_descriptor();
        assert_eq!(
            schema["inputSchema"]["properties"]["force"]["type"],
            json!("boolean")
        );

        let (_tmp, broker, log_file) = setup_verify_force_fixture();
        let qa1 = MemberName::parse_any("qa1").unwrap();
        let rev1 = MemberName::parse_any("rev1").unwrap();
        let count = || fs::read_to_string(&log_file).map_or(0, |s| s.lines().count());
        let base_runs = count();

        assert!(
            handle_verify_tool(
                &broker,
                &qa1,
                &json!({"action": "run_spec_tests", "spec_id": "s1", "member": "b1", "force": "yes"})
            )
            .is_err()
        );
        handle_verify_tool(
            &broker,
            &qa1,
            &json!({"action": "run_spec_tests", "spec_id": "s1", "member": "b1"}),
        )
        .expect("first run");
        assert_eq!(count(), base_runs + 1);
        handle_verify_tool(
            &broker,
            &rev1,
            &json!({"action": "run_spec_tests", "spec_id": "s1", "member": "b1", "force": false}),
        )
        .expect("cached run");
        assert_eq!(count(), base_runs + 1);
        handle_verify_tool(
            &broker,
            &qa1,
            &json!({"action": "run_spec_tests", "spec_id": "s1", "member": "b1", "force": true}),
        )
        .expect("forced run");
        assert_eq!(count(), base_runs + 2);
    }
}
