use std::time::Duration;

use serde_json::{Value, json};

use crate::adapters::broker::SwarmBroker;
use crate::adapters::visual_qa::resolve_visual_qa_out_dir;
use crate::adapters::visual_qa_interactive::{InteractiveQaOptions, run_interactive_qa};
use crate::core::check_mode::CheckMode;
use crate::core::completion::{PddVerificationUpdate, SafetyProof, is_independent_qa_role};
use crate::core::pdd::LayerStatus;
use crate::core::qa::{ApiSmokeCheck, VisualQaStep};
use crate::core::types::MemberName;
use crate::core::visual_qa::VisualQaStatus;

pub(super) fn handle_pdd_record_verification(
    broker: &SwarmBroker,
    actor: &MemberName,
    args: &Value,
) -> Result<Value, String> {
    let spec_id = args
        .get("spec_id")
        .and_then(Value::as_str)
        .ok_or_else(|| "missing 'spec_id'".to_owned())?;
    let parse_layer = |key: &str| -> Result<Option<LayerStatus>, String> {
        match args.get(key) {
            None | Some(Value::Null) => Ok(None),
            Some(v) => serde_json::from_value::<LayerStatus>(v.clone())
                .map(Some)
                .map_err(|e| format!("invalid '{key}' layer status: {e}")),
        }
    };
    let mutation_kill_rate_pct = match args.get("mutation_kill_rate_pct") {
        None | Some(Value::Null) => None,
        Some(v) => {
            let n = v
                .as_u64()
                .ok_or_else(|| "'mutation_kill_rate_pct' must be an integer 0..=100".to_owned())?;
            let byte = u8::try_from(n)
                .map_err(|err| format!("'mutation_kill_rate_pct' must be 0..=100 ({err})"))?;
            Some(byte)
        }
    };
    let update = PddVerificationUpdate {
        l1_invariants: parse_layer("l1")?,
        l2_empirical_backtest: parse_layer("l2")?,
        l3_mutation_and_e2e: parse_layer("l3")?,
        mutation_kill_rate_pct,
    };
    let member = match args.get("member").and_then(Value::as_str) {
        Some(raw) if !raw.trim().is_empty() => {
            Some(MemberName::parse_any(raw).map_err(|e| e.to_string())?)
        }
        _ => None,
    };
    // A Layer 1 pass runs the spec's build and tests, which can take minutes.
    let spec = super::off_the_async_threads(|| {
        broker.record_pdd_verification_in(actor, spec_id, &update, member.as_ref())
    })
    .map_err(|e| e.to_string())?;
    serde_json::to_value(spec).map_err(|e| e.to_string())
}

pub(super) fn handle_pdd_record_signoff(
    broker: &SwarmBroker,
    actor: &MemberName,
    args: &Value,
) -> Result<Value, String> {
    let approved = args
        .get("approved")
        .and_then(Value::as_bool)
        .ok_or_else(|| "missing boolean 'approved'".to_owned())?;
    let summary = args
        .get("summary")
        .and_then(Value::as_str)
        .ok_or_else(|| "missing 'summary'".to_owned())?;
    let evidence = args.get("evidence").and_then(Value::as_str).unwrap_or("");
    let checks_run: Vec<String> = args
        .get("checks_run")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(ToOwned::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let member = match args.get("member").and_then(Value::as_str) {
        Some(raw) if !raw.trim().is_empty() => {
            Some(MemberName::parse_any(raw).map_err(|e| e.to_string())?)
        }
        _ => None,
    };
    let whole_run = args.get("whole_run").and_then(Value::as_bool) == Some(true);
    let safety_proofs: Vec<SafetyProof> = match args.get("safety_proofs") {
        None | Some(Value::Null) => Vec::new(),
        Some(v) => serde_json::from_value(v.clone())
            .map_err(|e| format!("invalid 'safety_proofs': {e}"))?,
    };
    // An approval runs the full check on the signed worktree, which can take minutes.
    let (signoff, merge) = super::off_the_async_threads(|| {
        broker.record_signoff_with_proofs(
            actor,
            member.as_ref(),
            whole_run,
            approved,
            summary,
            evidence,
            checks_run,
            safety_proofs,
        )
    })
    .map_err(|e| e.to_string())?;
    let mut out = serde_json::to_value(&signoff).map_err(|e| e.to_string())?;
    // What the merge queue did with the builder just signed.
    let merge = merge.map(|report| {
        report
            .builders
            .into_iter()
            .find(|b| Some(&b.builder) == signoff.builder.as_ref())
            .map_or_else(|| json!({ "stopped": report.stopped }), |b| json!(b))
    });
    out["merge"] = json!(merge);
    Ok(out)
}

pub(super) async fn handle_run_visual_qa(
    broker: &SwarmBroker,
    actor: &MemberName,
    args: &Value,
) -> Result<Value, String> {
    // Only an independent checker's run counts toward the completion gate.
    let role = broker.member_role(actor).map_err(|e| e.to_string())?;
    if !is_independent_qa_role(role) {
        return Err(format!(
            "role '{}' cannot run visual QA for the completion gate; a qa, visual-critic, tester, reviewer, seam-reviewer, formal-verifier or challenger must run it",
            role.as_str()
        ));
    }
    let url = args
        .get("url")
        .and_then(Value::as_str)
        .ok_or_else(|| "missing 'url'".to_owned())?
        .to_owned();
    let out_dir = resolve_visual_qa_out_dir(
        broker.run_dir(),
        args.get("out_dir").and_then(Value::as_str),
    )
    .map_err(|e| e.to_string())?;

    let project_dir = super::mcp_escalate::project_dir_arg(args)?;
    let target_cwd = match args.get("member").and_then(Value::as_str) {
        _ if let Some(dir) = project_dir => dir,
        Some(raw) if !raw.trim().is_empty() => {
            let target = MemberName::parse_any(raw).map_err(|e| e.to_string())?;
            broker
                .member_workspace_path(&target)
                .unwrap_or_else(|_| broker.repo_root().to_path_buf())
        }
        _ => broker
            .member_workspace_path(actor)
            .unwrap_or_else(|_| broker.repo_root().to_path_buf()),
    };

    let steps: Vec<VisualQaStep> = match args.get("steps") {
        None | Some(Value::Null) => Vec::new(),
        Some(v) => {
            serde_json::from_value(v.clone()).map_err(|e| format!("invalid 'steps': {e}"))?
        }
    };
    let api_checks: Vec<ApiSmokeCheck> = match args.get("api_checks") {
        None | Some(Value::Null) => Vec::new(),
        Some(v) => {
            serde_json::from_value(v.clone()).map_err(|e| format!("invalid 'api_checks': {e}"))?
        }
    };

    let mut options = InteractiveQaOptions::new(url, out_dir.clone());
    options.cwd = Some(target_cwd);
    options.start_command = args
        .get("start_command")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);
    if let Some(secs) = args.get("ready_timeout_secs").and_then(Value::as_u64) {
        options.ready_timeout = Duration::from_secs(secs.clamp(2, 120));
    }
    options.steps = steps;
    options.api_checks = api_checks;

    let report = run_interactive_qa(options)
        .await
        .map_err(|e| e.to_string())?;
    let passed = report.status == VisualQaStatus::Pass;
    let smoke_passed =
        !report.api_results.is_empty() && report.api_results.iter().all(|r| r.passed);
    broker.record_visual_qa_outcome(passed, report.screenshot_flags.clone(), smoke_passed);

    Ok(json!({
        "url": report.url,
        "status": report.status,
        "out_dir": out_dir.display().to_string(),
        "checks": report.checks,
        "api_results": report.api_results,
        "failures": report.failures,
        "screenshot_flags": report.screenshot_flags,
    }))
}

pub(super) fn pdd_tool_descriptor() -> Value {
    json!({
        "name": "pdd",
        "description": "PDD spec lock, L1-L3 verification stack, and independent QA sign-off (submit_spec, approve_invariants, assign_builder, lock_spec, withdraw_spec, record_verification, record_signoff, status). `submit_spec` needs `test_command` (the command that runs the spec's tests, e.g. `cargo test --test auth_spec`) unless the tier is `none`, plus `build_command` when the project has a build step. Calling `submit_spec` on an existing unlocked `spec_id` revises it in place (clearing any prior `sign_off`); `supersedes` atomically removes prior unlocked drafts; `withdraw_spec` removes an unlocked draft. Locked specs are immutable and cannot be modified, superseded, or withdrawn. A spec locks once an independent reviewer approves its invariants (`approve_invariants` records the caller as approver; the spec author, builder and coordinator cannot approve) and, at `lock_spec`, the harness runs the commands in the author's workspace at that commit: the build must pass and the tests must FAIL, or the lock is refused as hollow. `record_verification` with `l1:\"pass\"` runs the same commands where the built work is (the workspace of `member` if given, else of the spec's one assigned builder, else the caller's): both must exit 0 or the pass is refused. `mutation_kill_rate_pct` is only checked when the project opts into mutation testing. Whole-run `record_signoff` on Contract, Stateful, or Formal proof tiers requires at least one executed Step-4 blast-radius safety proof (`safety_proofs` entry with `proof_step: 4` and `exit_code: 0`).",
        "inputSchema": {
            "type": "object",
            "required": ["action"],
            "properties": {
                "action": { "type": "string", "enum": ["submit_spec", "approve_invariants", "assign_builder", "lock_spec", "withdraw_spec", "record_verification", "record_signoff", "status"] },
                "spec_id": { "type": "string" },
                "evidence": { "type": "string" },
                "builder": { "type": "string" },
                "member": { "type": "string", "description": "record_verification: worker whose workspace holds the built work; defaults to the spec's one assigned builder, else you. record_signoff: the builder you reviewed; the harness reads its HEAD and, when it has its own worktree, refuses an approval with uncommitted changes and runs the full check there. Needed when the run has several builders, unless you sign the whole run. An approval then runs the merge queue, and the result's `merge` says whether that builder was merged, waits on other tickets, or why it did not merge." },
                "whole_run": { "type": "boolean", "description": "record_signoff: sign the whole run at the repository root's HEAD, however many builders there are. Only a verifier on no ticket (or on a run with one ticket) may." },
                "commit_sha": { "type": "string" },
                "invariants": { "type": "array", "items": { "type": "string" } },
                "locked_paths": { "type": "array", "items": { "type": "string" } },
                "supersedes": { "type": "array", "items": { "type": "string" }, "description": "submit_spec: optional spec_id(s) of prior unlocked draft specs superseded and atomically removed by this submission (locked specs can never be superseded)." },
                "tier": { "type": "string" },
                "test_command": { "type": "string", "description": "submit_spec: shell command that runs the spec's tests; must fail at lock, before implementation." },
                "build_command": { "type": "string", "description": "submit_spec: optional shell command that builds the spec and outlines; must pass at lock." },
                "l1": { "type": "string", "enum": ["pending", "pass", "fail", "not_applicable"] },
                "l2": { "type": "string", "enum": ["pending", "pass", "fail", "not_applicable"] },
                "l3": { "type": "string", "enum": ["pending", "pass", "fail", "not_applicable"] },
                "mutation_kill_rate_pct": { "type": "integer", "minimum": 0, "maximum": 100 },
                "approved": { "type": "boolean" },
                "summary": { "type": "string" },
                "checks_run": { "type": "array", "items": { "type": "string" } },
                "safety_proofs": safety_proofs_schema()
            }
        }
    })
}

fn safety_proofs_schema() -> Value {
    json!({
        "type": "array",
        "description": "record_signoff: executed blast-radius safety proofs (Contract/Stateful/Formal whole-run approval requires at least one Step-4 proof with exit_code 0).",
        "items": {
            "type": "object",
            "required": ["surface", "safety_fact", "proof_step", "command", "exit_code", "observed"],
            "properties": {
                "surface": { "type": "string", "description": "System surface or boundary proved." },
                "safety_fact": { "type": "string", "description": "Concrete safety fact or invariant verified." },
                "proof_step": { "type": "integer", "minimum": 1, "maximum": 4, "description": "Blast-radius proof step (1..=4; Step 4 required on Contract/Stateful/Formal whole-run approval)." },
                "command": { "type": "string", "description": "Exact command executed to prove the safety fact." },
                "exit_code": { "type": "integer", "description": "Observed process exit code (0 for passing proof)." },
                "observed": { "type": "string", "description": "Observed output or verification evidence." }
            }
        }
    })
}

pub(super) fn run_visual_qa_tool_descriptor() -> Value {
    json!({
        "name": "run_visual_qa",
        "description": "Run Full-Scope Interactive + Visual + Live-App QA in headless Playwright Chromium across desktop (1440x900) and mobile (390x844) light/dark views, with optional worktree targeting (`member`), app boot (`start_command`), scripted UI `steps`, and HTTP `api_checks`. Fails on console/page/network 4xx-5xx errors, broken images, overflow, CLS > 0.05, or failed steps/APIs. Only an independent checker (qa, visual-critic, tester, reviewer, seam-reviewer, formal-verifier or challenger) may run it; the coordinator, builders and spec authors are refused.",
        "inputSchema": {
            "type": "object",
            "required": ["url"],
            "properties": {
                "url": { "type": "string" },
                "out_dir": { "type": "string" },
                "member": { "type": "string", "description": "Optional worker name whose worktree should be used as cwd." },
                "project_dir": { "type": "string", "description": "Optional full path of the app's folder when it lives outside the worktrees; used as cwd (its Playwright is found there) instead of `member`." },
                "start_command": { "type": "string", "description": "Optional shell command to boot the app/server in cwd before testing (auto-killed on exit)." },
                "ready_timeout_secs": { "type": "integer", "minimum": 2, "maximum": 120 },
                "steps": {
                    "type": "array",
                    "description": "Optional scripted interactive browser steps (click, fill, press, navigate, wait_for_text, wait_for_selector, assert_visible, assert_text, screenshot).",
                    "items": { "type": "object" }
                },
                "api_checks": {
                    "type": "array",
                    "description": "Optional live HTTP endpoint smoke assertions ({method, path, expected_status, body_contains?}).",
                    "items": { "type": "object" }
                }
            }
        }
    })
}

pub(super) fn handle_run_check(
    broker: &SwarmBroker,
    actor: &MemberName,
    args: &Value,
) -> Result<Value, String> {
    let base_sha = args.get("base_sha").and_then(Value::as_str);
    let run_jigs = args
        .get("run_jigs")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let mode = match args.get("mode").and_then(Value::as_str) {
        Some(raw) if !raw.trim().is_empty() => CheckMode::parse(raw).map_err(|e| e.to_string())?,
        _ => CheckMode::Full,
    };
    let target_member = match args.get("member").and_then(Value::as_str) {
        Some(raw) if !raw.trim().is_empty() => {
            Some(MemberName::parse_any(raw).map_err(|e| e.to_string())?)
        }
        _ => None,
    };
    let force = args.get("force").and_then(Value::as_bool).unwrap_or(false);
    let report = broker
        .run_checks_with_options(
            actor,
            base_sha,
            run_jigs,
            target_member.as_ref(),
            mode,
            force,
        )
        .map_err(|e| e.to_string())?;
    if let Some(step) = report
        .jig_steps
        .iter()
        .find(|s| s.exit_code == crate::adapters::jigs::CHECK_TIMED_OUT_EXIT)
    {
        return Err(format!("run_check failed: `{}` {}", step.name, step.output));
    }
    serde_json::to_value(report).map_err(|e| e.to_string())
}

pub(super) fn run_check_tool_descriptor() -> Value {
    json!({
        "name": "run_check",
        "description": "Run native static checks (ratchet, anti-deferral, layer boundaries, intra-layer modularity, manifest purity, blast-radius/dead-export/contracts, owned_paths fence, locked PDD specs) + active jigs. Supports mode 'fast' (rapid iteration checks) or 'full' (default; mandatory for [done] completion gate). Clean commits that already passed 'full' return an instant cached pass unless force=true.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "base_sha": { "type": "string" },
                "run_jigs": { "type": "boolean" },
                "mode": {
                    "type": "string",
                    "enum": ["fast", "full"],
                    "description": "Check depth: 'fast' for quick iteration checks, 'full' (default) for complete verification required at [done]."
                },
                "member": { "type": "string" },
                "force": {
                    "type": "boolean",
                    "description": "Bypass clean-commit full-check cache and re-execute all checks from scratch."
                }
            }
        }
    })
}
