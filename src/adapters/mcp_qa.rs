use std::collections::{BTreeSet, HashMap};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tokio::sync::watch;

use crate::adapters::broker::{BrokerError, LegacyPddVerificationArgs, SwarmBroker};
use crate::adapters::git;
use crate::adapters::jigs::CheckSuiteReport;
use crate::adapters::visual_qa::resolve_visual_qa_out_dir;
use crate::adapters::visual_qa_interactive::{InteractiveQaOptions, run_interactive_qa};
use crate::core::check_mode::CheckMode;
use crate::core::completion::{SafetyProof, is_independent_qa_role};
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
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "missing 'spec_id'".to_owned())?;
    let l1_pass = match args.get("l1") {
        None | Some(Value::Null) => None,
        Some(Value::String(raw)) => match raw.trim().to_ascii_lowercase().as_str() {
            "pass" => Some(true),
            "fail" => Some(false),
            "pending" | "not_applicable" => None,
            other => {
                return Err(format!(
                    "invalid 'l1' status '{other}'; expected 'pass', 'fail', 'pending', or 'not_applicable' (or use verify{{action:\"run_spec_tests\"}})"
                ));
            }
        },
        Some(_) => {
            return Err("invalid 'l1' status: expected string 'pass' or 'fail'".to_owned());
        }
    };
    let mutation_kill_rate_pct = parse_mutation_kill_rate_pct(args)?;
    let member = match args.get("member").and_then(Value::as_str) {
        Some(raw) if !raw.trim().is_empty() => {
            Some(MemberName::parse_any(raw).map_err(|e| e.to_string())?)
        }
        _ => None,
    };
    let legacy = LegacyPddVerificationArgs {
        l1_pass,
        mutation_kill_rate_pct,
    };
    // A Layer 1 pass runs the spec's build and tests, which can take minutes.
    let spec = super::off_the_async_threads(|| {
        broker.record_pdd_verification_in(actor, spec_id, &legacy, member.as_ref())
    })
    .map_err(|e| e.to_string())?;
    serde_json::to_value(spec).map_err(|e| e.to_string())
}

pub(super) fn parse_mutation_kill_rate_pct(args: &Value) -> Result<Option<u8>, String> {
    match args.get("mutation_kill_rate_pct") {
        None | Some(Value::Null) => Ok(None),
        Some(v) => {
            let n = v
                .as_u64()
                .ok_or_else(|| "'mutation_kill_rate_pct' must be an integer 0..=100".to_owned())?;
            if n > 100 {
                return Err("'mutation_kill_rate_pct' must be 0..=100".to_owned());
            }
            let byte = u8::try_from(n)
                .map_err(|err| format!("'mutation_kill_rate_pct' must be 0..=100 ({err})"))?;
            Ok(Some(byte))
        }
    }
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
            "role '{}' cannot run visual QA for the completion gate; an independent qa, visual-critic, reviewer, or formal-verifier must run it",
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
    options.cwd = Some(target_cwd.clone());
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
    let commit_sha = git::head_sha(&target_cwd)
        .ok()
        .or_else(|| broker.current_head_sha());
    broker.record_visual_qa_outcome_by(
        commit_sha,
        actor.clone(),
        role,
        passed,
        report.screenshot_flags.clone(),
    );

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
        "description": "PDD specification lifecycle (submit_spec, approve_invariants, assign_builder, lock_spec, withdraw_spec, status). Use the `verify` tool for verification status, running spec tests (`run_spec_tests`), blast-radius proofs (`record_blast_radius`), and QA sign-offs (`record_signoff`). `submit_spec` needs `test_command` (e.g. `cargo test --test auth_spec`) unless the preset is `fast`, plus `build_command` when the project has a build step. Calling `submit_spec` on an existing unlocked `spec_id` revises it in place (clearing any prior `sign_off`); `supersedes` atomically removes prior unlocked drafts; `withdraw_spec` removes an unlocked draft. Locked specs are immutable. A spec locks once an independent reviewer approves its invariants (`approve_invariants` records the caller as approver; the spec author, builder and coordinator cannot approve) and, at `lock_spec`, the harness runs the commands in the author's workspace at that commit: the build must pass and the tests must FAIL, or the lock is refused as hollow.",
        "inputSchema": {
            "type": "object",
            "required": ["action"],
            "properties": {
                "action": { "type": "string", "enum": ["submit_spec", "approve_invariants", "assign_builder", "lock_spec", "withdraw_spec", "status"] },
                "spec_id": { "type": "string" },
                "builder": { "type": "string" },
                "commit_sha": { "type": "string" },
                "invariants": { "type": "array", "items": { "type": "string" } },
                "locked_paths": { "type": "array", "items": { "type": "string" } },
                "supersedes": { "type": "array", "items": { "type": "string" }, "description": "submit_spec: optional spec_id(s) of prior unlocked draft specs superseded and atomically removed by this submission (locked specs can never be superseded)." },
                "tier": { "type": "string", "description": "Verification preset (`fast`, `standard`, or `formal`)." },
                "test_command": { "type": "string", "description": "submit_spec: shell command that runs the spec's tests; must fail at lock, before implementation." },
                "build_command": { "type": "string", "description": "submit_spec: optional shell command that builds the spec and outlines; must pass at lock." }
            }
        }
    })
}

pub(super) fn safety_proofs_schema() -> Value {
    json!({
        "type": "array",
        "description": "Executed blast-radius safety proofs (Standard/Formal runs require at least one Step-4 proof with exit_code 0 on HEAD).",
        "items": {
            "type": "object",
            "required": ["surface", "safety_fact", "proof_step", "command", "exit_code", "observed"],
            "properties": {
                "surface": { "type": "string", "description": "System surface or boundary proved." },
                "safety_fact": { "type": "string", "description": "Concrete safety fact or invariant verified." },
                "proof_step": { "type": "integer", "minimum": 1, "maximum": 4, "description": "Blast-radius proof step (1..=4; Step 4 required on Standard/Formal runs)." },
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
        "description": "Run Full-Scope Interactive + Visual + Live-App QA in headless Playwright Chromium across desktop (1440x900) and mobile (390x844) light/dark views, with optional worktree targeting (`member`), app boot (`start_command`), scripted UI `steps`, and HTTP `api_checks`. Fails on console/page/network 4xx-5xx errors, broken images, overflow, CLS > 0.05, or failed steps/APIs. Only an independent verifier (qa, visual-critic, reviewer, or formal-verifier) may run it; the coordinator, builders and spec authors are refused.",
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

const DEFAULT_RUN_CHECK_WAIT_SECS: u64 = 90;
const MIN_RUN_CHECK_WAIT_SECS: u64 = 1;
const MAX_RUN_CHECK_WAIT_SECS: u64 = 120;
const MAX_RETAINED_COMPLETED_JOBS: usize = 128;

type CheckJobOutcome = Result<Value, String>;
type CheckDedupInfo = (String, PathBuf, String, CheckMode);

#[derive(Debug)]
struct CheckJobEntry {
    effective_member: MemberName,
    origin_actor: MemberName,
    participants: BTreeSet<MemberName>,
    started_at: Instant,
    completed_at: Option<Instant>,
    rx: watch::Receiver<Option<CheckJobOutcome>>,
}

#[derive(Debug, Default)]
struct CheckJobRegistryInner {
    next_id: u64,
    jobs: HashMap<String, CheckJobEntry>,
    in_flight: HashMap<String, String>,
}

/// In-memory registry of background `run_check` jobs for bounded-wait MCP calls.
#[derive(Debug, Default)]
pub(super) struct CheckJobRegistry {
    inner: Mutex<CheckJobRegistryInner>,
}

struct InFlightGuard {
    registry: Arc<CheckJobRegistry>,
    job_id: String,
    join_key: Option<String>,
    disarmed: bool,
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        if !self.disarmed {
            let _ = self
                .registry
                .finish_in_flight(&self.job_id, self.join_key.as_deref());
            self.registry.mark_completed(&self.job_id);
        }
    }
}

enum JobLookup {
    Joined {
        job_id: String,
        started_at: Instant,
        rx: watch::Receiver<Option<CheckJobOutcome>>,
    },
    Started {
        job_id: String,
        started_at: Instant,
        rx: watch::Receiver<Option<CheckJobOutcome>>,
        tx: watch::Sender<Option<CheckJobOutcome>>,
    },
}

struct JobHandle {
    effective_member: MemberName,
    is_participant: bool,
    started_at: Instant,
    rx: watch::Receiver<Option<CheckJobOutcome>>,
}

impl CheckJobRegistry {
    fn lock_inner(&self) -> Result<MutexGuard<'_, CheckJobRegistryInner>, String> {
        self.inner
            .lock()
            .map_err(|err| format!("check job registry lock poisoned: {err}"))
    }

    fn lookup_job(&self, job_id: &str, actor: &MemberName) -> Result<JobHandle, String> {
        let guard = self.lock_inner()?;
        let entry = guard.jobs.get(job_id).ok_or_else(|| {
            format!("unknown check job_id '{job_id}'; start a new run_check without job_id")
        })?;
        Ok(JobHandle {
            effective_member: entry.effective_member.clone(),
            is_participant: entry.participants.contains(actor),
            started_at: entry.started_at,
            rx: entry.rx.clone(),
        })
    }

    fn join_or_start(
        &self,
        actor: &MemberName,
        effective_member: MemberName,
        join_key: Option<&str>,
    ) -> Result<JobLookup, String> {
        let mut guard = self.lock_inner()?;
        if let Some(key) = join_key
            && let Some(existing_id) = guard.in_flight.get(key).cloned()
            && let Some(entry) = guard.jobs.get_mut(&existing_id)
        {
            entry.participants.insert(actor.clone());
            return Ok(JobLookup::Joined {
                job_id: existing_id,
                started_at: entry.started_at,
                rx: entry.rx.clone(),
            });
        }

        guard.next_id += 1;
        let job_id = format!("check-{}", guard.next_id);
        let (tx, rx) = watch::channel(None);
        let started_at = Instant::now();
        let mut participants = BTreeSet::new();
        participants.insert(actor.clone());
        let wait_rx = rx.clone();
        guard.jobs.insert(
            job_id.clone(),
            CheckJobEntry {
                effective_member,
                origin_actor: actor.clone(),
                participants,
                started_at,
                completed_at: None,
                rx,
            },
        );
        if let Some(key) = join_key {
            guard.in_flight.insert(key.to_owned(), job_id.clone());
        }
        Ok(JobLookup::Started {
            job_id,
            started_at,
            rx: wait_rx,
            tx,
        })
    }

    /// Removes the job from `in_flight` and returns all distinct joined actors (`!= origin_actor`).
    fn finish_in_flight(&self, job_id: &str, join_key: Option<&str>) -> Vec<MemberName> {
        let Ok(mut guard) = self.inner.lock() else {
            return Vec::new();
        };
        if let Some(key) = join_key
            && guard.in_flight.get(key).map(String::as_str) == Some(job_id)
        {
            guard.in_flight.remove(key);
        }
        let Some(entry) = guard.jobs.get(job_id) else {
            return Vec::new();
        };
        entry
            .participants
            .iter()
            .filter(|member| *member != &entry.origin_actor)
            .cloned()
            .collect()
    }

    fn mark_completed(&self, job_id: &str) {
        let Ok(mut guard) = self.inner.lock() else {
            return;
        };
        if let Some(entry) = guard.jobs.get_mut(job_id)
            && entry.completed_at.is_none()
        {
            entry.completed_at = Some(Instant::now());
        }
        let completed_count = guard
            .jobs
            .values()
            .filter(|entry| entry.completed_at.is_some())
            .count();
        if completed_count <= MAX_RETAINED_COMPLETED_JOBS {
            return;
        }
        let to_evict = completed_count - MAX_RETAINED_COMPLETED_JOBS;
        let mut completed: Vec<(String, Instant)> = guard
            .jobs
            .iter()
            .filter_map(|(id, entry)| {
                (id != job_id)
                    .then_some(entry.completed_at)
                    .flatten()
                    .map(|ts| (id.clone(), ts))
            })
            .collect();
        completed.sort_by_key(|(_, ts)| *ts);
        for (evict_id, _) in completed.into_iter().take(to_evict) {
            guard.jobs.remove(&evict_id);
        }
    }
}

fn parse_wait_secs(args: &Value) -> Result<u64, String> {
    match args.get("wait_secs") {
        None | Some(Value::Null) => Ok(DEFAULT_RUN_CHECK_WAIT_SECS),
        Some(v) => {
            if let Some(n) = v.as_u64() {
                Ok(n.clamp(MIN_RUN_CHECK_WAIT_SECS, MAX_RUN_CHECK_WAIT_SECS))
            } else if let Some(n) = v.as_i64() {
                Ok(u64::try_from(n.clamp(1, 120)).unwrap_or(MIN_RUN_CHECK_WAIT_SECS))
            } else {
                Err("'wait_secs' must be an integer".to_owned())
            }
        }
    }
}

fn parse_job_id(args: &Value) -> Result<Option<String>, String> {
    match args.get("job_id") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(raw)) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                Err("invalid empty 'job_id'".to_owned())
            } else {
                Ok(Some(trimmed.to_owned()))
            }
        }
        Some(_) => Err("'job_id' must be a string".to_owned()),
    }
}

fn format_check_outcome(raw: Result<CheckSuiteReport, BrokerError>) -> CheckJobOutcome {
    let report = raw.map_err(|e| e.to_string())?;
    if let Some(step) = report
        .jig_steps
        .iter()
        .find(|s| s.exit_code == crate::adapters::jigs::CHECK_TIMED_OUT_EXIT)
    {
        return Err(format!("run_check failed: `{}` {}", step.name, step.output));
    }
    serde_json::to_value(report).map_err(|e| e.to_string())
}

async fn await_check_job(
    job_id: &str,
    started_at: Instant,
    mut rx: watch::Receiver<Option<CheckJobOutcome>>,
    wait_secs: u64,
) -> Result<Value, String> {
    match tokio::time::timeout(Duration::from_secs(wait_secs), rx.wait_for(Option::is_some)).await {
        Ok(Ok(outcome_ref)) => outcome_ref
            .clone()
            .ok_or_else(|| "check job completed without a result".to_owned())?,
        Ok(Err(closed)) => Err(format!(
            "background run_check job '{job_id}' terminated unexpectedly ({closed})"
        )),
        Err(_elapsed) => {
            let elapsed_secs = started_at.elapsed().as_secs();
            Ok(json!({
                "status": "in_progress",
                "job_id": job_id,
                "elapsed_secs": elapsed_secs,
                "message": format!(
                    "run_check is still running in the background (elapsed {elapsed_secs}s); call run_check again with job_id \"{job_id}\" to continue waiting for the result."
                ),
            }))
        }
    }
}

struct RunCheckArgs {
    base_sha: Option<String>,
    run_jigs: bool,
    mode: CheckMode,
    target_member: Option<MemberName>,
    force: bool,
}

fn parse_run_check_args(args: &Value) -> Result<RunCheckArgs, String> {
    let base_sha = args
        .get("base_sha")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);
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
    Ok(RunCheckArgs {
        base_sha,
        run_jigs,
        mode,
        target_member,
        force,
    })
}

fn spawn_check_job(
    broker: &Arc<SwarmBroker>,
    registry: &Arc<CheckJobRegistry>,
    job_id: &str,
    actor: &MemberName,
    parsed: RunCheckArgs,
    dedup_info: Option<CheckDedupInfo>,
    tx: watch::Sender<Option<CheckJobOutcome>>,
) {
    let bg_broker = Arc::clone(broker);
    let bg_registry = Arc::clone(registry);
    let bg_job_id = job_id.to_owned();
    let bg_actor = actor.clone();
    tokio::task::spawn_blocking(move || {
        let mut guard = InFlightGuard {
            registry: Arc::clone(&bg_registry),
            job_id: bg_job_id.clone(),
            join_key: dedup_info.as_ref().map(|(k, ..)| k.clone()),
            disarmed: false,
        };
        let raw = bg_broker.run_checks_with_options(
            &bg_actor,
            parsed.base_sha.as_deref(),
            parsed.run_jigs,
            parsed.target_member.as_ref(),
            parsed.mode,
            parsed.force,
        );
        let joined_actors = bg_registry.finish_in_flight(&bg_job_id, guard.join_key.as_deref());
        if let (Ok(report), Some((_, target_dir, commit, credited))) = (&raw, &dedup_info) {
            for joined in &joined_actors {
                bg_broker
                    .record_joined_check_outcome(joined, report, target_dir, commit, *credited);
            }
        }
        let outcome = format_check_outcome(raw);
        bg_registry.mark_completed(&bg_job_id);
        guard.disarmed = true;
        let _ = tx.send(Some(outcome));
    });
}

pub(super) async fn handle_run_check(
    broker: &Arc<SwarmBroker>,
    registry: &Arc<CheckJobRegistry>,
    actor: &MemberName,
    args: &Value,
) -> Result<Value, String> {
    broker
        .refuse_scout(
            actor,
            "run_check",
            "a scout is read-only and cannot run or record checks; report what you found with write_notes",
        )
        .map_err(|e| e.to_string())?;
    let wait_secs = parse_wait_secs(args)?;

    if let Some(job_id) = parse_job_id(args)? {
        let handle = registry.lookup_job(&job_id, actor)?;
        if !handle.is_participant {
            broker
                .authorize_check_member(actor, &handle.effective_member)
                .map_err(|e| e.to_string())?;
        }
        return await_check_job(&job_id, handle.started_at, handle.rx, wait_secs).await;
    }

    let parsed = parse_run_check_args(args)?;
    let effective_member = parsed
        .target_member
        .clone()
        .unwrap_or_else(|| actor.clone());

    let preflight_broker = Arc::clone(broker);
    let preflight_actor = actor.clone();
    let preflight_base = parsed.base_sha.clone();
    let preflight_target = parsed.target_member.clone();
    let (run_jigs, mode, force) = (parsed.run_jigs, parsed.mode, parsed.force);
    let dedup_info: Option<CheckDedupInfo> = tokio::task::spawn_blocking(move || {
        preflight_broker.check_job_dedup_info(
            &preflight_actor,
            preflight_base.as_deref(),
            run_jigs,
            preflight_target.as_ref(),
            mode,
            force,
        )
    })
    .await
    .map_err(|err| format!("check preflight task failed: {err}"))?
    .map_err(|err| err.to_string())?;

    let join_key = dedup_info.as_ref().map(|(k, ..)| k.as_str());
    match registry.join_or_start(actor, effective_member, join_key)? {
        JobLookup::Joined {
            job_id,
            started_at,
            rx,
        } => await_check_job(&job_id, started_at, rx, wait_secs).await,
        JobLookup::Started {
            job_id,
            started_at,
            rx,
            tx,
        } => {
            spawn_check_job(broker, registry, &job_id, actor, parsed, dedup_info, tx);
            await_check_job(&job_id, started_at, rx, wait_secs).await
        }
    }
}

pub(super) fn run_check_tool_descriptor() -> Value {
    json!({
        "name": "run_check",
        "description": "Run native static checks (ratchet, anti-deferral, layer boundaries, intra-layer modularity, manifest purity, blast-radius/dead-export/contracts, owned_paths fence, locked PDD specs) + active jigs. Supports mode 'fast' (rapid iteration checks) or 'full' (default; mandatory for [done] completion gate). Clean commits that already passed 'full' return an instant cached pass unless force=true. Long checks return an `in_progress` checkpoint after `wait_secs` (default 90, clamped 1..=120) with a `job_id` that you can pass back to continue waiting without restarting the check.",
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
                },
                "job_id": {
                    "type": "string",
                    "description": "Resume awaiting an in-progress check job returned by an earlier run_check call."
                },
                "wait_secs": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": 120,
                    "description": "Maximum seconds to wait synchronously before returning an in_progress checkpoint (clamped to 1..=120, default 90)."
                }
            }
        }
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "unit tests")]
mod tests {
    use super::parse_wait_secs;
    use serde_json::json;

    #[test]
    fn parse_wait_secs_clamps_and_validates() {
        assert_eq!(parse_wait_secs(&json!({})).unwrap(), 90);
        assert_eq!(parse_wait_secs(&json!({ "wait_secs": null })).unwrap(), 90);
        assert_eq!(parse_wait_secs(&json!({ "wait_secs": 0 })).unwrap(), 1);
        assert_eq!(parse_wait_secs(&json!({ "wait_secs": -5 })).unwrap(), 1);
        assert_eq!(parse_wait_secs(&json!({ "wait_secs": 45 })).unwrap(), 45);
        assert_eq!(parse_wait_secs(&json!({ "wait_secs": 999 })).unwrap(), 120);
        assert!(parse_wait_secs(&json!({ "wait_secs": "fast" })).is_err());
    }
}

#[cfg(all(test, unix))]
#[allow(clippy::unwrap_used, reason = "unit tests")]
mod unix_tests {
    use super::{CheckJobRegistry, handle_run_check};
    use crate::adapters::broker::{AddWorkerParams, SwarmBroker};
    use crate::core::check_mode::CheckMode;
    use crate::core::completion::{ProofDetail, ProofKind};
    use crate::core::providers::ModelsConfig;
    use crate::core::types::{MemberName, RoleId, WorkspaceMode};
    use serde_json::json;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::process::Command;
    use std::sync::Arc;
    use tempfile::TempDir;

    fn setup_gated_broker() -> (
        TempDir,
        Arc<SwarmBroker>,
        std::path::PathBuf,
        std::path::PathBuf,
    ) {
        let tmp = TempDir::new().unwrap();
        let repo_dir = tmp.path().join("repo");
        let run_dir = tmp.path().join("run");
        let release_file = tmp.path().join("release.flag");
        let runs_file = tmp.path().join("runs.count");
        fs::create_dir_all(repo_dir.join(".swarm/jigs/gate")).unwrap();
        fs::create_dir_all(&run_dir).unwrap();

        let jig_path = repo_dir.join(".swarm/jigs/gate/check");
        let script = format!(
            "#!/bin/sh\necho run >> \"{}\"\ni=0\nwhile [ ! -f \"{}\" ] && [ \"$i\" -lt 200 ]; do\n  sleep 0.05\n  i=$((i + 1))\ndone\nexit 0\n",
            runs_file.display(),
            release_file.display(),
        );
        fs::write(&jig_path, script).unwrap();
        let mut perms = fs::metadata(&jig_path).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&jig_path, perms).unwrap();
        fs::write(
            repo_dir.join(".swarm.toml"),
            "[project]\nname = \"attr-test\"\njigs = [\"gate\"]\n",
        )
        .unwrap();

        let git = |args: &[&str]| {
            let out = Command::new("git")
                .args(["-c", "user.name=t", "-c", "user.email=t@t"])
                .args(args)
                .current_dir(&repo_dir)
                .output()
                .unwrap();
            assert!(out.status.success());
        };
        git(&["init", "-q"]);
        git(&["add", "-A"]);
        git(&["commit", "-q", "-m", "init"]);

        let (broker, _tok) =
            SwarmBroker::open_with_models_config(repo_dir, run_dir, ModelsConfig::default())
                .unwrap();
        broker.set_inherit_workspace_consent(true).unwrap();
        let coord = MemberName::coordinator();
        for (name, role) in [
            ("builder-1", RoleId::Builder),
            ("builder-2", RoleId::Builder),
            ("qa-1", RoleId::Qa),
        ] {
            broker
                .add_worker(
                    &coord,
                    AddWorkerParams {
                        name: name.to_owned(),
                        role,
                        brief: format!("{name} brief"),
                        workspace: WorkspaceMode::Inherit,
                        model: None,
                        channels: Vec::new(),
                        fork: None,
                        owned_paths: Vec::new(),
                    },
                )
                .unwrap();
        }
        (tmp, Arc::new(broker), release_file, runs_file)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn joined_distinct_caller_records_proof_attribution_and_cross_builder_job_id_is_refused()
    {
        let (_tmp, broker, release_file, runs_file) = setup_gated_broker();
        let registry = Arc::new(CheckJobRegistry::default());
        let builder_1 = MemberName::parse_any("builder-1").unwrap();
        let builder_2 = MemberName::parse_any("builder-2").unwrap();
        let qa_1 = MemberName::parse_any("qa-1").unwrap();

        let builder_args = json!({ "mode": "full", "wait_secs": 1 });
        let qa_args = json!({ "mode": "full", "member": "builder-1", "wait_secs": 1 });
        let (r_builder, r_qa) = tokio::join!(
            handle_run_check(&broker, &registry, &builder_1, &builder_args),
            handle_run_check(&broker, &registry, &qa_1, &qa_args),
        );
        let p_builder = r_builder.unwrap();
        let p_qa = r_qa.unwrap();
        assert_eq!(p_builder["status"], "in_progress");
        assert_eq!(p_qa["status"], "in_progress");
        let job_id = p_builder["job_id"].as_str().unwrap().to_owned();
        assert_eq!(p_qa["job_id"], job_id);

        // An unrelated builder must NOT be able to poll builder-1's job_id.
        let cross_err = handle_run_check(
            &broker,
            &registry,
            &builder_2,
            &json!({ "job_id": job_id, "wait_secs": 1 }),
        )
        .await;
        assert!(
            cross_err.is_err(),
            "builder-2 must be refused builder-1's job_id"
        );

        // Release and finish.
        fs::write(&release_file, "go\n").unwrap();
        let done = handle_run_check(
            &broker,
            &registry,
            &qa_1,
            &json!({ "job_id": job_id, "wait_secs": 10 }),
        )
        .await
        .unwrap();
        assert_eq!(done["status"], "pass");

        let runs = fs::read_to_string(&runs_file).unwrap().lines().count();
        assert_eq!(runs, 1, "joined callers must execute jig once");

        let ledger = broker.get_verification_ledger().unwrap();
        let full_checks: Vec<_> = ledger
            .proofs
            .iter()
            .filter(|r| {
                r.kind == ProofKind::FullCheck
                    && r.passed
                    && matches!(
                        r.detail,
                        ProofDetail::FullCheck {
                            mode: CheckMode::Full,
                            clean_commit: true,
                            on_repo_root: true,
                        }
                    )
            })
            .collect();
        assert!(
            full_checks.iter().any(|r| r.runner == builder_1),
            "builder-1 proof must be recorded: {full_checks:?}"
        );
        assert!(
            full_checks.iter().any(|r| r.runner == qa_1),
            "joined qa-1 proof must be recorded: {full_checks:?}"
        );
        assert_eq!(
            full_checks.len(),
            2,
            "expected exactly 1 proof for builder-1 and 1 for qa-1"
        );
    }
}
