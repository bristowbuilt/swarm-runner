use std::fs;
use std::path::Path;

use serde_json::{Value, json};

use crate::adapters::broker::SwarmBroker;
use crate::adapters::config::default_hub_home;
use crate::adapters::formal::{FormalCheckOptions, run_formal_check};
use crate::adapters::verify_pack::{
    VerifyPackRunOptions, discover_verification_packs, run_verification_pack,
};
use crate::core::completion::is_independent_qa_role;
use crate::core::types::MemberName;

pub(super) fn handle_run_verification_pack(
    broker: &SwarmBroker,
    actor: &MemberName,
    args: &Value,
) -> Result<Value, String> {
    require_independent_verifier(broker, actor, "run_verification_pack")?;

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
        .record_verification_pack_run(run.clone())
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
    require_independent_verifier(broker, actor, "run_formal_check")?;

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
        .record_formal_check_run(run.clone())
        .map_err(|e| e.to_string())?;
    serde_json::to_value(run).map_err(|e| e.to_string())
}

pub(super) fn run_verification_pack_tool_descriptor() -> Value {
    json!({
        "name": "run_verification_pack",
        "description": "Run a persistent repository-local verification pack (`.swarm/verify/<pack>/ctl`: doctor, optional seed, verify target, teardown, process-leak and git-clean checks) and record the result in the verification ledger for the Stateful/Formal completion gate. Parses `summary.json` entries from `features` (preferred) or `steps` (arrays or objects, reading `id`/`name`/`slug` and `passed`, `ok`, or `status` matching `pass`/`passed`/`ok`). Only an independent verifier (qa, visual-critic, tester, reviewer, seam-reviewer, formal-verifier or challenger) may run it.",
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
        "description": "Run TLA+/TLC model checking with statechart Mermaid export and optional falsification check (`broken_spec_path` or `broken_spec_content`), recording the result in the verification ledger for the Formal proof-tier completion gate. Optional `.view.mjs` files must use strict named-only ESM exports (`export function state(vars)`, `export function step(action, from, to)`, optional `export function group(vars)`, `export const colors`, `export const title`; never `export default`, which exits 2). When a clean TLC pass exceeds statechart's 500-distinct-state chart budget and omits `chart.mmd`, the verbatim `report.md` is preserved and a bounded summary Mermaid chart is generated automatically. Only an independent verifier (qa, visual-critic, tester, reviewer, seam-reviewer, formal-verifier or challenger) may run it.",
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
) -> Result<(), String> {
    let role = broker.member_role(actor).map_err(|e| e.to_string())?;
    if !is_independent_qa_role(role) {
        return Err(format!(
            "role '{}' cannot run {tool}; an independent qa, visual-critic, tester, reviewer, seam-reviewer, formal-verifier or challenger must run it",
            role.as_str()
        ));
    }
    Ok(())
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
