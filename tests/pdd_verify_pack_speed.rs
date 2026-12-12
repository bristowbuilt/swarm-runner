//! PDD Layer 1 executable proof suite for Ticket T1 (`opt-07-verify-pack-speed`):
//! Speed Up `.swarm/verify` Pack Execution & Deterministic Broker Auto-Verify at $0 Tokens.
//!
//! Proof Tier: `Standard`
//!
//! Invariants encoded (zero source-text grepping; every check proves live runtime behavior):
//! - `INV-VP1`: `swarm-runner render-prompt` accepts `--workflow-mode <mode>` (default `standard`),
//!   accepts canonical values and aliases (`standard`, `quick_fix`/`quick-fix`,
//!   `design_iteration`/`design-iteration`), propagates the parsed `WorkflowMode` into the rendered
//!   header and Craft playbook routing (excluding `## Craft playbooks` under `quick_fix` even on
//!   `proof_tier = standard|formal`), and rejects unknown modes with exit code `1` and stderr
//!   diagnostics.
//! - `INV-VP2`: `.swarm/verify/swarm-runner-verification/ctl` executes Features `01`, `02`, `03`,
//!   `05`, and `06` against a prebuilt `SWARM_RUNNER_BIN` with **0** nested `cargo` / `cargo test
//!   --lib` spawns (proven via a poisoned `cargo` shim prepended to `PATH`), passes `doctor` and
//!   all selected features, and tears down cleanly with `lingeringProcesses == 0`.
//! - `INV-VP3`: Feature `04` of `.swarm/verify/swarm-runner-verification/ctl` launches independent
//!   TLC `run_formal_check` calls concurrently (proven via a bounded-timeout synchronization barrier
//!   across distinct falsification specs in a mock `JAVA` executable, asserting peak simultaneous
//!   distinct checks `>= 2` with zero timing-threshold flakiness, **0** nested `cargo` spawns, and
//!   clean teardown `lingeringProcesses == 0`), completing all 6 features (`01..06`) across VP2 + VP3.
//! - `INV-VP4`: Deterministic broker auto-execution of discovered `.swarm/verify/*/ctl` packs on
//!   terminal `[done]` (`SwarmBroker::post_message_with_gate` and live `SwarmSupervisor` over MCP):
//!   - Runs all missing/stale packs at **$0 extra `@qa` LLM turns** (`0` `RoleId::Qa` members /
//!     turns), recording passing `ProofKind::VerificationPack` proofs anchored to `HEAD` with
//!     `doctor_passed == true`, `teardown_clean == true`, `git_clean == true`, and
//!     `leaked_processes == 0`.
//!   - Idempotent on an already-verified `HEAD` (0 redundant re-runs) and re-executes when `HEAD`
//!     advances and marks the pack obligation `Stale`.
//!   - Fails closed on any dishonesty (`doctor` exit non-zero, `verify` exit non-zero,
//!     `leaked_processes > 0`, `git_clean == false`), unconditionally runs `down`, records the
//!     failing `ProofKind::VerificationPack`, and surfaces exact pack failure diagnostics (including
//!     the failing step's stderr / failing feature detail) in the error.
//!   - Never invokes packs when another non-pack blocker is active, when terminal `[done]` is
//!     posted under `ProofTier::Fast` or `WorkflowMode::QuickFix`, or when `override_gate_reason`
//!     is explicitly supplied.
//! - `INV-VP5`: Coordinator prompt (`packs/roles/coordinator.md`, Tier-3 embedded `PacksLoader` +
//!   live `render-prompt`) and Batch campaign goal (`src/core/campaign.rs` `compose_campaign_goal`
//!   / `validate_and_build_campaign`) eliminate routine `@qa` spawns for deterministic verification
//!   packs, stating line-by-line that the broker auto-executes deterministic packs at `[done]` and
//!   reserving `@qa` for pack failures or exploratory/UI QA.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::too_many_lines,
    reason = "PDD proof suite assertions use expect/unwrap/panic for counterexample diagnostics"
)]

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use proptest::prelude::*;
use proptest::test_runner::RngSeed;
use tempfile::TempDir;

use swarm_runner::adapters::packs_loader::PacksLoader;
use swarm_runner::core::advisor::{BriefProposal, BriefStatus};
use swarm_runner::core::campaign::{compose_campaign_goal, validate_and_build_campaign};
use swarm_runner::core::packs::principle_names_for_role;
use swarm_runner::core::types::{ProofTier, RoleId, WorkflowMode};
use swarm_runner::core::verify_pack::{VerificationPackRun, evaluate_pack_runs};

#[cfg(unix)]
use std::sync::atomic::{AtomicUsize, Ordering};
#[cfg(unix)]
use std::sync::{Arc, Mutex};
#[cfg(unix)]
use std::time::Duration;

#[cfg(unix)]
use serde_json::{Value, json};
#[cfg(unix)]
use swarm_runner::adapters::broker::{AddWorkerParams, SwarmBroker};
#[cfg(unix)]
use swarm_runner::adapters::config::ModelsConfig;
#[cfg(unix)]
use swarm_runner::adapters::drivers::{BoxTurnFuture, TurnExecutor, TurnOutcome, TurnRequest};
#[cfg(unix)]
use swarm_runner::adapters::store::BoardStore;
#[cfg(unix)]
use swarm_runner::adapters::supervisor::{RunOptions, SwarmSupervisor};
#[cfg(unix)]
use swarm_runner::core::completion::{
    ObligationStatus, ProofKind, SafetyProof, VerificationLedger,
};
#[cfg(unix)]
use swarm_runner::core::types::{MemberName, WorkspaceMode};

// ============================================================================
// Portable helpers (cross-platform; git init persists LF settings for Windows)
// ============================================================================

fn write_file(path: &Path, content: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("create parent dirs");
    }
    fs::write(path, content).expect("write file");
}

#[cfg(unix)]
fn git(dir: &Path, args: &[&str]) -> String {
    let run = |argv: &[&str]| {
        let out = Command::new("git")
            .args([
                "-c",
                "user.name=pdd-spec",
                "-c",
                "user.email=pdd-spec@swarm-runner.local",
                "-c",
                "core.autocrlf=false",
            ])
            .args(argv)
            .current_dir(dir)
            .output()
            .expect("spawn git");
        assert!(
            out.status.success(),
            "git {argv:?} failed in {}: {}",
            dir.display(),
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    };
    let stdout = run(args);
    if args.first() == Some(&"init") {
        // Persist LF settings into `.git/config` so linked worktrees spawned on Windows
        // (`core.autocrlf=true` globally) never rewrite tracked files to CRLF.
        run(&["config", "core.autocrlf", "false"]);
        run(&["config", "core.eol", "lf"]);
    }
    stdout
}

#[cfg(unix)]
fn write_executable(path: &Path, content: &str) {
    use std::os::unix::fs::PermissionsExt;
    write_file(path, content);
    let mut perms = fs::metadata(path).expect("metadata").permissions();
    perms.set_mode(0o755);
    fs::set_permissions(path, perms).expect("set_permissions");
}

#[cfg(unix)]
fn count_lines(path: &Path) -> usize {
    fs::read_to_string(path).map_or(0, |s| s.lines().count())
}

#[cfg(unix)]
fn member(raw: &str) -> MemberName {
    MemberName::parse_any(raw).expect("valid member")
}

fn swarm_runner_bin() -> &'static str {
    env!("CARGO_BIN_EXE_swarm-runner")
}

fn run_render_prompt(
    repo: &Path,
    empty_packs: &Path,
    role: &str,
    workflow_mode: Option<&str>,
) -> std::process::Output {
    let mut cmd = Command::new(swarm_runner_bin());
    cmd.args([
        "render-prompt",
        "--target",
        repo.to_str().expect("repo utf-8"),
        "--role",
        role,
        "--name",
        &format!("{role}-1"),
        "--brief",
        "verify workflow-mode routing",
    ]);
    if let Some(mode) = workflow_mode {
        cmd.args(["--workflow-mode", mode]);
    }
    cmd.env("SWARM_RUNNER_PACKS", empty_packs)
        .output()
        .expect("invoke swarm-runner render-prompt")
}

// ============================================================================
// INV-VP1: `render-prompt --workflow-mode` CLI flag & routing invariants
// ============================================================================

#[test]
fn inv_vp1_render_prompt_workflow_mode_cli() {
    let tmp = TempDir::new().expect("tempdir");
    let empty_packs = tmp.path().join("empty-packs");
    fs::create_dir_all(&empty_packs).expect("mkdir empty-packs");

    let mk_repo = |name: &str, tier: &str| {
        let dir = tmp.path().join(name);
        write_file(
            &dir.join(".swarm/project.toml"),
            &format!("[project]\nproof_tier = \"{tier}\"\njigs = []\n"),
        );
        dir
    };

    let repo_standard = mk_repo("repo-standard", "standard");
    let repo_formal = mk_repo("repo-formal", "formal");
    let repo_fast = mk_repo("repo-fast", "fast");

    // 1. Default (omitted --workflow-mode) matches `--workflow-mode standard`.
    for role in ["builder", "qa", "reviewer"] {
        let default_out = run_render_prompt(&repo_standard, &empty_packs, role, None);
        assert!(
            default_out.status.success(),
            "default render-prompt --role {role} failed: {}",
            String::from_utf8_lossy(&default_out.stderr)
        );
        let explicit_std = run_render_prompt(&repo_standard, &empty_packs, role, Some("standard"));
        assert!(
            explicit_std.status.success(),
            "render-prompt --workflow-mode standard --role {role} failed (exit {:?}): {}",
            explicit_std.status.code(),
            String::from_utf8_lossy(&explicit_std.stderr)
        );
        let default_txt = String::from_utf8(default_out.stdout).expect("utf8");
        let std_txt = String::from_utf8(explicit_std.stdout).expect("utf8");
        assert_eq!(
            default_txt, std_txt,
            "default render-prompt output must match explicit --workflow-mode standard for {role}"
        );
        assert!(
            std_txt.contains("mode `standard`"),
            "expected mode `standard` in header for {role}"
        );
        assert!(
            std_txt.contains("## Craft playbooks"),
            "expected Craft playbooks for {role} under standard/standard"
        );
    }

    // 2. `--workflow-mode quick_fix` (and hyphenated alias `quick-fix`) excludes Craft playbooks
    //    across all roles even when the repo's proof_tier is `standard` or `formal`.
    for (repo_label, repo) in [("standard", &repo_standard), ("formal", &repo_formal)] {
        for mode_arg in ["quick_fix", "quick-fix"] {
            for role in ["builder", "qa", "reviewer", "coordinator"] {
                let out = run_render_prompt(repo, &empty_packs, role, Some(mode_arg));
                assert!(
                    out.status.success(),
                    "render-prompt --workflow-mode {mode_arg} --role {role} ({repo_label}) failed (exit {:?}): {}",
                    out.status.code(),
                    String::from_utf8_lossy(&out.stderr)
                );
                let stdout = String::from_utf8(out.stdout).expect("utf8");
                assert!(
                    stdout.contains("mode `quick_fix`"),
                    "expected mode `quick_fix` header for {role}/{mode_arg}/{repo_label}"
                );
                assert!(
                    !stdout.contains("## Craft playbooks"),
                    "quick_fix must exclude Craft playbooks for {role} even on proof_tier={repo_label}"
                );
            }
        }
    }

    // 3. `--workflow-mode design_iteration` (and `design-iteration`) renders mode `design_iteration`,
    //    includes Craft playbooks on `standard` for builder/visual-critic, and excludes them on `fast` or `scout`.
    for mode_arg in ["design_iteration", "design-iteration"] {
        let vc_std = run_render_prompt(
            &repo_standard,
            &empty_packs,
            "visual-critic",
            Some(mode_arg),
        );
        assert!(
            vc_std.status.success(),
            "render-prompt --workflow-mode {mode_arg} visual-critic failed: {}",
            String::from_utf8_lossy(&vc_std.stderr)
        );
        let vc_txt = String::from_utf8(vc_std.stdout).expect("utf8");
        assert!(vc_txt.contains("mode `design_iteration`"));
        assert!(vc_txt.contains("## Craft playbooks"));

        let bld_fast = run_render_prompt(&repo_fast, &empty_packs, "builder", Some(mode_arg));
        assert!(bld_fast.status.success());
        let bld_fast_txt = String::from_utf8(bld_fast.stdout).expect("utf8");
        assert!(bld_fast_txt.contains("mode `design_iteration`"));
        assert!(!bld_fast_txt.contains("## Craft playbooks"));

        let scout_std = run_render_prompt(&repo_standard, &empty_packs, "scout", Some(mode_arg));
        assert!(scout_std.status.success());
        let scout_txt = String::from_utf8(scout_std.stdout).expect("utf8");
        assert!(!scout_txt.contains("## Craft playbooks"));
    }

    // 4. Unknown `--workflow-mode` fails with exit code 1, stderr diagnostic, and empty stdout.
    let bad = run_render_prompt(
        &repo_standard,
        &empty_packs,
        "builder",
        Some("bogus_mode_xyz"),
    );
    assert_eq!(
        bad.status.code(),
        Some(1),
        "unknown --workflow-mode must exit 1 (got {:?}, stderr={})",
        bad.status.code(),
        String::from_utf8_lossy(&bad.stderr)
    );
    let bad_stderr = String::from_utf8_lossy(&bad.stderr).to_ascii_lowercase();
    assert!(
        bad_stderr.contains("bogus_mode_xyz") && bad_stderr.contains("workflow"),
        "stderr must diagnose unknown --workflow-mode cleanly, got: {bad_stderr}"
    );
    assert!(
        bad.stdout.is_empty(),
        "stdout must stay empty on invalid --workflow-mode"
    );
}

fn arb_role() -> impl Strategy<Value = RoleId> {
    prop_oneof![
        Just(RoleId::Coordinator),
        Just(RoleId::SpecAuthor),
        Just(RoleId::Builder),
        Just(RoleId::Reviewer),
        Just(RoleId::VisualCritic),
        Just(RoleId::Qa),
        Just(RoleId::FormalVerifier),
        Just(RoleId::Mechanic),
        Just(RoleId::Helper),
        Just(RoleId::Scout),
    ]
}

fn arb_workflow_mode() -> impl Strategy<Value = WorkflowMode> {
    prop_oneof![
        Just(WorkflowMode::Standard),
        Just(WorkflowMode::DesignIteration),
        Just(WorkflowMode::QuickFix),
    ]
}

fn arb_proof_tier() -> impl Strategy<Value = ProofTier> {
    prop_oneof![
        Just(ProofTier::Fast),
        Just(ProofTier::Standard),
        Just(ProofTier::Formal),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 128,
        failure_persistence: None,
        rng_seed: RngSeed::Fixed(0x5EED_0701_0001),
        ..ProptestConfig::default()
    })]

    #[test]
    fn inv_vp1_workflow_mode_parse_and_principle_routing_proptest(
        role in arb_role(),
        mode in arb_workflow_mode(),
        tier in arb_proof_tier(),
        bogus in "[a-z]{9,16}",
    ) {
        prop_assert_eq!(WorkflowMode::parse(mode.as_str()), Some(mode));
        let hyphenated = mode.as_str().replace('_', "-");
        prop_assert_eq!(WorkflowMode::parse(&hyphenated), Some(mode));
        prop_assert_eq!(WorkflowMode::parse(&mode.as_str().to_ascii_uppercase()), Some(mode));

        let principles = principle_names_for_role(role, mode, tier);
        let excluded_role = matches!(role, RoleId::Scout | RoleId::Mechanic | RoleId::Helper);
        if mode == WorkflowMode::QuickFix || tier == ProofTier::Fast || excluded_role {
            prop_assert!(
                principles.is_empty(),
                "expected empty principles for ({role:?}, {mode:?}, {tier:?}), got {principles:?}"
            );
        } else {
            prop_assert!(
                principles.contains(&"prove-it-works"),
                "expected prove-it-works for ({role:?}, {mode:?}, {tier:?}), got {principles:?}"
            );
        }

        if !matches!(
            bogus.as_str(),
            "standard" | "design_iteration" | "quick_fix" | "quickfix" | "iteration"
        ) {
            prop_assert_eq!(WorkflowMode::parse(&bogus), None);
        }
    }

    #[test]
    fn inv_vp4_pack_gate_honesty_proptest(
        passed in any::<bool>(),
        doctor_passed in any::<bool>(),
        teardown_clean in any::<bool>(),
        git_clean in any::<bool>(),
        leaked_processes in 0u32..4,
        is_target_all in any::<bool>(),
        head_matches in any::<bool>(),
    ) {
        let target = if is_target_all { "all" } else { "01-craft-playbooks" };
        let current_head = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let run_head = if head_matches {
            current_head
        } else {
            "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
        };
        let run = VerificationPackRun {
            pack_name: "smoke-pack".to_owned(),
            target: target.to_owned(),
            head_sha: Some(run_head.to_owned()),
            passed,
            doctor_passed,
            teardown_clean,
            git_clean,
            leaked_processes,
            evidence_dir: "/tmp/ev".to_owned(),
            features: Vec::new(),
            summary: "proptest".to_owned(),
            recorded_at_utc: "2026-12-11T00:00:00Z".to_owned(),
            runner: Some("broker".to_owned()),
        };

        let expected = passed
            && doctor_passed
            && teardown_clean
            && git_clean
            && leaked_processes == 0
            && is_target_all
            && head_matches;

        prop_assert_eq!(run.satisfies_gate(Some(current_head)), expected);
        let eval = evaluate_pack_runs(&["smoke-pack".to_owned()], &[run], Some(current_head));
        prop_assert_eq!(eval.passed, expected);
        prop_assert_eq!(eval.missing_packs.is_empty(), expected);
    }
}

// ============================================================================
// INV-VP2 & INV-VP3: Live `.swarm/verify/swarm-runner-verification/ctl` proofs
// ============================================================================

#[cfg(unix)]
struct CtlStackGuard {
    ctl: PathBuf,
    repo_root: PathBuf,
    state_dir: PathBuf,
    extra_env: Vec<(String, String)>,
    torn_down: bool,
}

#[cfg(unix)]
impl CtlStackGuard {
    fn new(
        ctl: PathBuf,
        repo_root: PathBuf,
        state_dir: PathBuf,
        extra_env: Vec<(String, String)>,
    ) -> Self {
        Self {
            ctl,
            repo_root,
            state_dir,
            extra_env,
            torn_down: false,
        }
    }

    fn run(&self, args: &[&str]) -> std::process::Output {
        let mut cmd = Command::new(&self.ctl);
        cmd.args(args)
            .current_dir(&self.repo_root)
            .env("SWARM_REPO_ROOT", &self.repo_root)
            .env("SWARM_RUNNER_BIN", swarm_runner_bin());
        for (k, v) in &self.extra_env {
            cmd.env(k, v);
        }
        cmd.output().expect("invoke verification pack ctl")
    }

    fn down_and_assert_clean(&mut self) {
        if self.torn_down {
            return;
        }
        self.torn_down = true;
        let out = self.run(&[
            "down",
            "--state-dir",
            self.state_dir.to_str().expect("state_dir utf8"),
        ]);
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            out.status.success(),
            "ctl down failed (exit {:?}): stdout={stdout} stderr={stderr}",
            out.status.code()
        );
        let parsed: Value = serde_json::from_str(stdout.trim()).expect("ctl down json");
        assert_eq!(
            parsed["lingeringProcesses"],
            json!(0),
            "ctl down must report 0 lingeringProcesses: {stdout}"
        );
    }
}

#[cfg(unix)]
impl Drop for CtlStackGuard {
    fn drop(&mut self) {
        if !self.torn_down {
            let _ = self.run(&[
                "down",
                "--state-dir",
                self.state_dir.to_str().unwrap_or_default(),
            ]);
            self.torn_down = true;
        }
    }
}

#[cfg(unix)]
fn build_poison_cargo_env(tmp_dir: &Path) -> (PathBuf, String) {
    let poison_bin = tmp_dir.join("poison-bin");
    let cargo_log = tmp_dir.join("cargo-spawns.log");
    let shim = format!(
        "#!/bin/sh\nprintf 'cargo %s\\n' \"$*\" >> \"{}\"\necho \"FORBIDDEN_NESTED_CARGO_SPAWN: $*\" >&2\nexit 99\n",
        cargo_log.display()
    );
    write_executable(&poison_bin.join("cargo"), &shim);
    let existing_path = std::env::var("PATH").unwrap_or_default();
    let new_path = format!("{}:{existing_path}", poison_bin.display());
    (cargo_log, new_path)
}

#[cfg(unix)]
fn write_mock_formal_tools(
    tmp_dir: &Path,
    barrier_dir: Option<&Path>,
) -> (PathBuf, PathBuf, PathBuf) {
    let dummy_jar = tmp_dir.join("tla2tools.jar");
    write_file(&dummy_jar, "mock-tlc-jar\n");

    let mock_statechart = tmp_dir.join("mock-statechart");
    let mock_statechart_src = r"#!/usr/bin/env node
'use strict';
const fs = require('node:fs');
const path = require('node:path');

const args = process.argv.slice(2);
const specPath = args[0] || '';
let outDir = '';
let viewPath = '';
for (let i = 1; i < args.length; i += 1) {
  if (args[i] === '--out' && args[i + 1]) { outDir = args[i + 1]; i += 1; }
  else if (args[i] === '--view' && args[i + 1]) { viewPath = args[i + 1]; i += 1; }
}
if (viewPath && fs.existsSync(viewPath)) {
  const viewText = fs.readFileSync(viewPath, 'utf8');
  if (viewText.includes('export default')) {
    process.stderr.write('Error: view module exports default (named exports only)\n');
    process.exit(2);
  }
}
fs.mkdirSync(outDir, { recursive: true });
if (path.basename(specPath).includes('GateOver500')) {
  fs.writeFileSync(
    path.join(outDir, 'tlc.out'),
    'Model checking completed. No error has been found.\n1010 states generated, 505 distinct states found\n'
  );
  fs.writeFileSync(
    path.join(outDir, 'report.md'),
    '# GateOver500\n505 distinct states exceeded 500 state budget; chart.mmd omitted.\n'
  );
  process.exit(0);
}
fs.writeFileSync(
  path.join(outDir, 'tlc.out'),
  'Model checking completed. No error has been found.\n6 states generated, 3 distinct states found\n'
);
fs.writeFileSync(path.join(outDir, 'report.md'), '# Gate\n3 distinct states verified.\n');
fs.writeFileSync(
  path.join(outDir, 'chart.mmd'),
  'stateDiagram-v2\n  [*] --> ReadyState\n  ReadyState --> ActiveState\n  ActiveState --> DoneState\n'
);
process.exit(0);
";
    write_executable(&mock_statechart, mock_statechart_src);

    let barrier_json = barrier_dir.map_or_else(
        || "null".to_owned(),
        |d| serde_json::to_string(d.to_str().expect("barrier utf8")).expect("json barrier path"),
    );

    let mock_java = tmp_dir.join("mock-java");
    let mock_java_src = format!(
        r#"#!/usr/bin/env node
'use strict';
const fs = require('node:fs');
const path = require('node:path');

const BARRIER_DIR = {barrier_json};
const args = process.argv.slice(2);
const tlaArg = [...args].reverse().find((a) => a.endsWith('.tla')) || '';
const specText = tlaArg && fs.existsSync(tlaArg) ? fs.readFileSync(tlaArg, 'utf8') : '';

let tag = null;
if (specText.includes('BROKEN_SYNTAX')) tag = 'syntax';
else if (specText.includes('MODULE GateOver500Broken')) tag = 'over500_broken';
else if (specText.includes('MODULE GateBroken')) tag = 'gate_broken';
else if (specText.includes("Next == x' = x + 1") && !specText.includes('% 3')) tag = 'inline_broken';

const sab = new Int32Array(new SharedArrayBuffer(4));
const sleepMs = (ms) => Atomics.wait(sab, 0, 0, ms);

if (BARRIER_DIR && tag) {{
  const activeFile = path.join(BARRIER_DIR, `active.${{tag}}`);
  const peakFile = path.join(BARRIER_DIR, 'peak.txt');
  const releasedFile = path.join(BARRIER_DIR, 'released');
  fs.writeFileSync(activeFile, String(process.pid));
  try {{
    const deadline = Date.now() + 1500;
    while (true) {{
      const activeCount = fs.readdirSync(BARRIER_DIR).filter((n) => n.startsWith('active.')).length;
      const prevPeak = fs.existsSync(peakFile) ? Number.parseInt(fs.readFileSync(peakFile, 'utf8').trim(), 10) || 0 : 0;
      if (activeCount > prevPeak) {{
        fs.writeFileSync(peakFile, String(activeCount));
      }}
      if (activeCount >= 2 || fs.existsSync(releasedFile)) {{
        fs.writeFileSync(releasedFile, '1');
        break;
      }}
      if (Date.now() >= deadline) {{
        break;
      }}
      sleepMs(20);
    }}
  }} finally {{
    try {{ fs.rmSync(activeFile, {{ force: true }}); }} catch {{}}
  }}
}}

if (tag === 'syntax') {{
  process.stdout.write('*** Errors: 1\nParse Error in GateSyntax\n');
  process.exit(12);
}}
if (tag) {{
  process.stdout.write('Error: Invariant Safety is violated.\n6 states generated, 4 distinct states found\n');
  process.exit(12);
}}
process.stdout.write('Model checking completed. No error has been found.\n4 states generated, 3 distinct states found\n');
process.exit(0);
"#
    );
    write_executable(&mock_java, &mock_java_src);
    (mock_java, dummy_jar, mock_statechart)
}

#[cfg(unix)]
#[test]
fn inv_vp2_ctl_executes_without_nested_cargo_test_spawns() {
    let repo_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let ctl = repo_root.join(".swarm/verify/swarm-runner-verification/ctl");
    assert!(
        ctl.is_file(),
        "missing verification pack ctl at {}",
        ctl.display()
    );

    let tmp = TempDir::new().expect("tempdir");
    let state_dir = tmp.path().join("state");
    let ev_dir = tmp.path().join("evidence");
    let (cargo_log, poisoned_path) = build_poison_cargo_env(tmp.path());
    let (mock_java, dummy_jar, mock_statechart) = write_mock_formal_tools(tmp.path(), None);

    let mut stack = CtlStackGuard::new(
        ctl,
        repo_root,
        state_dir.clone(),
        vec![
            ("PATH".to_owned(), poisoned_path),
            ("JAVA".to_owned(), mock_java.display().to_string()),
            ("TLA2TOOLS".to_owned(), dummy_jar.display().to_string()),
            (
                "STATECHART_BIN".to_owned(),
                mock_statechart.display().to_string(),
            ),
        ],
    );

    let st_s = state_dir.to_str().expect("state utf8");
    let ev_s = ev_dir.to_str().expect("ev utf8");

    for step in [
        &["up", "--state-dir", st_s][..],
        &["seed", "--state-dir", st_s][..],
        &["doctor", "--state-dir", st_s][..],
    ] {
        let out = stack.run(step);
        assert!(
            out.status.success(),
            "ctl {step:?} failed: stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    // Features 01, 02, and 06 previously shelled out to `cargo test --lib`; Features 03 and 05 are
    // also exercised here (Feature 04 is exercised in INV-VP3 with the concurrency barrier) so all
    // 6 features (01..06) are proven to execute with 0 nested cargo spawns.
    for feature_num in ["01", "02", "03", "05", "06"] {
        let out = stack.run(&[
            "verify",
            feature_num,
            "--state-dir",
            st_s,
            "--evidence-dir",
            ev_s,
        ]);
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        let spawned = fs::read_to_string(&cargo_log).unwrap_or_default();
        assert!(
            spawned.trim().is_empty(),
            "ctl verify {feature_num} MUST spawn 0 nested cargo commands; observed:\n{spawned}\nstdout={stdout}"
        );
        assert!(
            out.status.success(),
            "ctl verify {feature_num} failed (exit {:?}): stdout={stdout} stderr={stderr}",
            out.status.code()
        );
        let summary: Value = serde_json::from_str(stdout.trim()).expect("verify summary json");
        assert_eq!(
            summary["passed"],
            json!(true),
            "ctl verify {feature_num} summary.passed must be true: {stdout}"
        );
    }

    stack.down_and_assert_clean();

    let final_spawns = fs::read_to_string(&cargo_log).unwrap_or_default();
    assert!(
        final_spawns.trim().is_empty(),
        "expected 0 total cargo spawns across up/seed/doctor/verify 01,02,03,05,06/down; got:\n{final_spawns}"
    );
}

#[cfg(unix)]
#[test]
fn inv_vp3_ctl_feature04_runs_independent_tlc_checks_in_parallel() {
    let repo_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let ctl = repo_root.join(".swarm/verify/swarm-runner-verification/ctl");
    assert!(
        ctl.is_file(),
        "missing verification pack ctl at {}",
        ctl.display()
    );

    let tmp = TempDir::new().expect("tempdir");
    let state_dir = tmp.path().join("state");
    let ev_dir = tmp.path().join("evidence");
    let barrier_dir = tmp.path().join("tlc-barrier");
    fs::create_dir_all(&barrier_dir).expect("mkdir barrier");

    let (cargo_log, poisoned_path) = build_poison_cargo_env(tmp.path());
    // Deterministic mock `tla2tools.jar`, mock `statechart`, and mock `java` with a
    // bounded-timeout concurrency barrier across distinct falsification specs (`syntax`,
    // `over500_broken`, `gate_broken`, `inline_broken`). Each tag corresponds to a DIFFERENT
    // `run_formal_check` MCP call in Feature 04, so a single call can never satisfy peak >= 2.
    let (mock_java, dummy_jar, mock_statechart) =
        write_mock_formal_tools(tmp.path(), Some(&barrier_dir));

    let mut stack = CtlStackGuard::new(
        ctl,
        repo_root,
        state_dir.clone(),
        vec![
            ("PATH".to_owned(), poisoned_path),
            ("JAVA".to_owned(), mock_java.display().to_string()),
            ("TLA2TOOLS".to_owned(), dummy_jar.display().to_string()),
            (
                "STATECHART_BIN".to_owned(),
                mock_statechart.display().to_string(),
            ),
        ],
    );

    let st_s = state_dir.to_str().expect("state utf8");
    let ev_s = ev_dir.to_str().expect("ev utf8");

    for step in [
        &["up", "--state-dir", st_s][..],
        &["seed", "--state-dir", st_s][..],
    ] {
        let out = stack.run(step);
        assert!(
            out.status.success(),
            "ctl {step:?} failed: stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    let verify04 = stack.run(&["verify", "04", "--state-dir", st_s, "--evidence-dir", ev_s]);
    let stdout04 = String::from_utf8_lossy(&verify04.stdout);
    let stderr04 = String::from_utf8_lossy(&verify04.stderr);

    stack.down_and_assert_clean();

    let cargo_spawns = fs::read_to_string(&cargo_log).unwrap_or_default();
    assert!(
        cargo_spawns.trim().is_empty(),
        "Feature 04 must spawn 0 cargo commands; observed:\n{cargo_spawns}"
    );
    assert!(
        verify04.status.success(),
        "ctl verify 04 failed (exit {:?}): stdout={stdout04} stderr={stderr04}",
        verify04.status.code()
    );
    let summary04: Value = serde_json::from_str(stdout04.trim()).expect("verify 04 json");
    assert_eq!(
        summary04["passed"],
        json!(true),
        "Feature 04 must pass: {stdout04}"
    );

    let peak: usize = fs::read_to_string(barrier_dir.join("peak.txt"))
        .unwrap_or_default()
        .trim()
        .parse()
        .unwrap_or(0);
    assert!(
        peak >= 2,
        "Feature 04 must execute independent TLC checks in parallel (expected >= 2 simultaneous distinct run_formal_check falsifications at barrier, observed peak={peak})"
    );
}

// ============================================================================
// INV-VP4: Deterministic broker auto-execution of `.swarm/verify/*/ctl` at $0 QA tokens
// ============================================================================

#[cfg(unix)]
fn write_mock_pack_ctl(
    repo: &Path,
    pack_name: &str,
    mode_file: &Path,
    run_counter: &Path,
    down_marker: &Path,
) {
    let repo_canon = fs::canonicalize(repo).expect("canon repo");
    let script = format!(
        r#"#!/bin/sh
set -eu
c="$1"; shift
t=""; s=""; e=""
if [ "$c" = "verify" ]; then t="$1"; shift; fi
while [ $# -gt 0 ]; do
  case "$1" in
    --state-dir) s="$2"; shift 2;;
    --evidence-dir) e="$2"; shift 2;;
    *) shift;;
  esac
done
if [ -n "$s" ]; then
  case "$s" in "{repo_dir}"*) exit 9;; esac
fi
m="$(cat "{mode_file}" 2>/dev/null || echo ok)"
case "$c" in
  help) echo "up doctor verify down" ;;
  up)
    echo "run" >> "{run_counter}"
    exit 0
    ;;
  doctor)
    if [ "$m" = "doctor_fail" ]; then
      echo "doctor health probe failed" >&2
      exit 1
    fi
    exit 0
    ;;
  verify)
    mkdir -p "$e"
    if [ "$m" = "verify_fail" ]; then
      printf '{{"passed":false,"features":[{{"id":"auth-regression","passed":false,"checks":2,"detail":"expected 200 got 500"}}]}}\n' > "$e/summary.json"
      echo "feature auth-regression failed: expected 200 got 500" >&2
      exit 1
    fi
    printf '{{"passed":true,"features":[{{"id":"{pack_name}-smoke","passed":true,"checks":3,"detail":"all green"}}]}}\n' > "$e/summary.json"
    ;;
  down)
    echo "down" >> "{down_marker}"
    if [ "$m" = "leak" ]; then
      echo '{{"lingeringProcesses":1}}'
    else
      echo '{{"lingeringProcesses":0}}'
    fi
    ;;
esac
"#,
        repo_dir = repo_canon.display(),
        mode_file = mode_file.display(),
        run_counter = run_counter.display(),
        down_marker = down_marker.display(),
        pack_name = pack_name,
    );
    write_executable(
        &repo.join(format!(".swarm/verify/{pack_name}/ctl")),
        &script,
    );
}

#[cfg(unix)]
fn step4_proof() -> SafetyProof {
    SafetyProof {
        surface: "completion-gate".to_owned(),
        safety_fact: "Deterministic verification pack auto-executes honestly on HEAD".to_owned(),
        proof_step: 4,
        command: "test -f built.txt".to_owned(),
        exit_code: 0,
        observed: "built.txt verified on HEAD".to_owned(),
    }
}

#[cfg(unix)]
struct AutoVerifyFixture {
    _tmp: TempDir,
    repo: PathBuf,
    broker: SwarmBroker,
    head: String,
    alpha_count: PathBuf,
    beta_count: PathBuf,
}

#[cfg(unix)]
fn setup_zero_qa_multi_pack_fixture() -> AutoVerifyFixture {
    let tmp = TempDir::new().expect("tempdir");
    let repo = tmp.path().join("repo");
    let run_dir = tmp.path().join("run");
    let mode_file = tmp.path().join("mode.txt");
    let alpha_count = tmp.path().join("alpha.runs");
    let beta_count = tmp.path().join("beta.runs");
    let alpha_down = tmp.path().join("alpha.down");
    let beta_down = tmp.path().join("beta.down");
    fs::create_dir_all(&repo).expect("mkdir repo");
    fs::create_dir_all(&run_dir).expect("mkdir run");
    write_file(&mode_file, "ok");

    write_file(&repo.join("README.md"), "# auto-verify\n");
    write_file(
        &repo.join(".swarm/project.toml"),
        "[project]\nname = \"auto-verify\"\nproof_tier = \"standard\"\njigs = []\n",
    );
    git(&repo, &["init", "-q"]);
    write_mock_pack_ctl(&repo, "alpha-pack", &mode_file, &alpha_count, &alpha_down);
    write_mock_pack_ctl(&repo, "beta-pack", &mode_file, &beta_count, &beta_down);
    git(&repo, &["add", "-A"]);
    git(
        &repo,
        &["commit", "-q", "-m", "init with two verification packs"],
    );

    let (broker, _) = SwarmBroker::open_in_memory_with_models_config(
        repo.clone(),
        run_dir,
        ModelsConfig::default(),
    )
    .expect("open broker");
    broker
        .set_workflow_mode(WorkflowMode::Standard)
        .expect("standard mode");
    broker
        .set_proof_tier(ProofTier::Standard)
        .expect("standard tier");

    let coord = MemberName::coordinator();
    // Deliberately add ZERO `RoleId::Qa` members.
    for (name, role, ws) in [
        ("spec-auth", RoleId::SpecAuthor, WorkspaceMode::Inherit),
        ("rev-1", RoleId::Reviewer, WorkspaceMode::Inherit),
        ("builder-1", RoleId::Builder, WorkspaceMode::Share),
    ] {
        broker
            .add_worker(
                &coord,
                AddWorkerParams {
                    name: name.to_owned(),
                    role,
                    brief: format!("T1 {name}"),
                    model: None,
                    workspace: ws,
                    channels: vec!["main".to_owned()],
                    fork: None,
                    owned_paths: Vec::new(),
                },
            )
            .expect("add worker");
    }

    let (sa, rev, bld) = (member("spec-auth"), member("rev-1"), member("builder-1"));
    broker
        .submit_pdd_spec(
            &sa,
            "s1".to_owned(),
            vec!["built.txt exists".to_owned()],
            vec![],
            Some(ProofTier::Standard),
            Some("test -f built.txt".to_owned()),
            None,
        )
        .expect("submit spec");
    broker
        .approve_invariants_as_member(&rev, "s1")
        .expect("approve spec");
    broker.lock_pdd_spec(&coord, "s1", None).expect("lock spec");

    let bld_wt = broker.member_workspace_path(&bld).expect("builder ws");
    write_file(&bld_wt.join("built.txt"), "implemented\n");
    git(&bld_wt, &["add", "built.txt"]);
    git(&bld_wt, &["commit", "-q", "-m", "implement built.txt"]);

    broker
        .record_qa_signoff(&rev, Some(&bld), true, "builder verified", "", vec![])
        .expect("builder signoff + merge");
    assert!(
        repo.join("built.txt").is_file(),
        "builder merged into repo root"
    );

    satisfy_non_pack_gates_on_head(&broker, &rev);
    let head = git(&repo, &["rev-parse", "HEAD"]);

    AutoVerifyFixture {
        _tmp: tmp,
        repo,
        broker,
        head,
        alpha_count,
        beta_count,
    }
}

#[cfg(unix)]
fn satisfy_non_pack_gates_on_head(broker: &SwarmBroker, rev: &MemberName) {
    broker
        .run_checks(rev, None, true, None)
        .expect("full check on HEAD");
    broker
        .run_spec_tests(rev, "s1", None, None)
        .expect("spec tests on HEAD");
    broker
        .record_blast_radius(rev, true, vec![step4_proof()], Some("Step-4 verified"))
        .expect("record Step-4 blast radius");
    broker
        .record_signoff_with_proofs(
            rev,
            None,
            true,
            true,
            "Whole-run audit approved",
            "checked diff",
            vec!["run_check".to_owned()],
            vec![step4_proof()],
        )
        .expect("whole-run signoff");
}

#[cfg(unix)]
#[test]
fn inv_vp4_broker_auto_executes_passing_packs_at_zero_qa_turns() {
    let fix = setup_zero_qa_multi_pack_fixture();
    let coord = MemberName::coordinator();
    let rev = member("rev-1");

    // Pre-condition: 0 QA members exist, both packs have 0 runs, and only `verification_pack_required` blocks.
    assert!(
        fix.broker
            .list_members()
            .expect("members")
            .iter()
            .all(|m| m.role != RoleId::Qa),
        "test must have 0 @qa members"
    );
    let pre_gate = fix.broker.evaluate_completion_gate(None).expect("pre gate");
    assert!(!pre_gate.passed);
    let blocker_codes: Vec<&str> = pre_gate.blockers.iter().map(|b| b.code.as_str()).collect();
    assert_eq!(
        blocker_codes,
        vec!["verification_pack_required"],
        "only verification_pack_required should be pending before [done]"
    );
    assert_eq!(count_lines(&fix.alpha_count), 0);
    assert_eq!(count_lines(&fix.beta_count), 0);

    // 1. Terminal `[done]` auto-executes both packs deterministically with 0 @qa turns.
    let done_post = fix
        .broker
        .post_message_with_gate(
            &coord,
            Some("main"),
            "[done] Shipped with auto-verify.",
            None,
        )
        .expect("terminal [done] must auto-execute passing verification packs and succeed");
    assert!(done_post.signals.is_done());
    assert_eq!(count_lines(&fix.alpha_count), 1, "alpha-pack must run once");
    assert_eq!(count_lines(&fix.beta_count), 1, "beta-pack must run once");

    // Verify ledger proofs and gate state.
    let ledger = fix.broker.get_verification_ledger().expect("ledger");
    for pack_name in ["alpha-pack", "beta-pack"] {
        let rec = ledger
            .proofs
            .iter()
            .rev()
            .find(|p| {
                p.kind == ProofKind::VerificationPack
                    && p.verification_pack()
                        .is_some_and(|r| r.pack_name == pack_name)
            })
            .unwrap_or_else(|| panic!("missing ProofKind::VerificationPack for {pack_name}"));
        assert!(rec.passed, "{pack_name} proof must pass");
        assert_eq!(rec.commit_sha.as_deref(), Some(fix.head.as_str()));
        let run = rec.verification_pack().expect("pack detail");
        assert!(run.passed && run.doctor_passed && run.teardown_clean && run.git_clean);
        assert_eq!(run.leaked_processes, 0);
        assert_eq!(run.target, "all");
        assert!(
            run.features
                .iter()
                .any(|f| f.id == format!("{pack_name}-smoke") && f.passed),
            "parsed features must be persisted for {pack_name}: {:?}",
            run.features
        );
    }

    let post_gate = fix
        .broker
        .evaluate_completion_gate(None)
        .expect("post gate");
    assert!(
        post_gate.passed,
        "gate must pass after broker auto-verify: {post_gate:?}"
    );
    assert!(
        post_gate
            .obligations
            .iter()
            .any(|o| o.kind == ProofKind::VerificationPack && o.status == ObligationStatus::Pass)
    );
    assert!(
        fix.broker
            .list_members()
            .expect("members")
            .iter()
            .all(|m| m.role != RoleId::Qa),
        "broker auto-verify must never spawn a @qa member"
    );

    // 2. Idempotency: a second `[done]` on the SAME HEAD must NOT re-execute already-passing packs.
    let done_again = fix
        .broker
        .post_message_with_gate(&coord, Some("main"), "[done] Confirmed.", None)
        .expect("second [done] on verified HEAD succeeds");
    assert!(done_again.signals.is_done());
    assert_eq!(
        count_lines(&fix.alpha_count),
        1,
        "alpha-pack must not re-run when already passing on HEAD"
    );
    assert_eq!(
        count_lines(&fix.beta_count),
        1,
        "beta-pack must not re-run when already passing on HEAD"
    );

    // 3. HEAD advance marks verification_packs Stale; next `[done]` auto-executes on new HEAD.
    write_file(&fix.repo.join("README.md"), "# auto-verify v2\n");
    git(&fix.repo, &["add", "README.md"]);
    git(&fix.repo, &["commit", "-q", "-m", "advance head"]);
    let head2 = git(&fix.repo, &["rev-parse", "HEAD"]);
    assert_ne!(head2, fix.head);

    satisfy_non_pack_gates_on_head(&fix.broker, &rev);
    let stale_gate = fix
        .broker
        .evaluate_completion_gate(None)
        .expect("stale gate");
    assert!(
        stale_gate
            .obligations
            .iter()
            .any(|o| o.kind == ProofKind::VerificationPack && o.status == ObligationStatus::Stale),
        "moving HEAD must mark verification_packs Stale"
    );

    let done2 = fix
        .broker
        .post_message_with_gate(&coord, Some("main"), "[done] Shipped v2.", None)
        .expect("broker must auto-execute stale verification packs on new HEAD");
    assert!(done2.signals.is_done());
    assert_eq!(count_lines(&fix.alpha_count), 2);
    assert_eq!(count_lines(&fix.beta_count), 2);

    let ledger2 = fix.broker.get_verification_ledger().expect("ledger2");
    for pack_name in ["alpha-pack", "beta-pack"] {
        assert!(
            ledger2.proofs.iter().any(|p| {
                p.kind == ProofKind::VerificationPack
                    && p.passed
                    && p.commit_sha.as_deref() == Some(head2.as_str())
                    && p.verification_pack()
                        .is_some_and(|r| r.pack_name == pack_name)
            }),
            "expected fresh passing VerificationPack proof for {pack_name} on head2"
        );
    }
}

#[cfg(unix)]
#[test]
fn inv_vp4_broker_auto_verify_fails_closed_with_exact_details_and_honesty() {
    let tmp = TempDir::new().expect("tempdir");
    let repo = tmp.path().join("repo");
    let run_dir = tmp.path().join("run");
    let mode_file = tmp.path().join("mode.txt");
    let run_count = tmp.path().join("honesty.runs");
    let down_marker = tmp.path().join("honesty.down");
    fs::create_dir_all(&repo).expect("mkdir repo");
    fs::create_dir_all(&run_dir).expect("mkdir run");
    write_file(&mode_file, "ok");

    write_file(&repo.join("README.md"), "# honesty\n");
    write_file(
        &repo.join(".swarm/project.toml"),
        "[project]\nname = \"honesty\"\nproof_tier = \"standard\"\njigs = []\n",
    );
    git(&repo, &["init", "-q"]);
    write_mock_pack_ctl(&repo, "honesty-pack", &mode_file, &run_count, &down_marker);
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "init with honesty-pack"]);

    let (broker, _) = SwarmBroker::open_in_memory_with_models_config(
        repo.clone(),
        run_dir,
        ModelsConfig::default(),
    )
    .expect("broker");
    broker
        .set_workflow_mode(WorkflowMode::Standard)
        .expect("mode");
    broker.set_proof_tier(ProofTier::Standard).expect("tier");

    let coord = MemberName::coordinator();
    for (name, role, ws) in [
        ("spec-auth", RoleId::SpecAuthor, WorkspaceMode::Inherit),
        ("rev-1", RoleId::Reviewer, WorkspaceMode::Inherit),
        ("builder-1", RoleId::Builder, WorkspaceMode::Share),
    ] {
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
            .expect("add worker");
    }
    let (sa, rev, bld) = (member("spec-auth"), member("rev-1"), member("builder-1"));
    broker
        .submit_pdd_spec(
            &sa,
            "s1".to_owned(),
            vec!["built.txt exists".to_owned()],
            vec![],
            Some(ProofTier::Standard),
            Some("test -f built.txt".to_owned()),
            None,
        )
        .expect("submit");
    broker
        .approve_invariants_as_member(&rev, "s1")
        .expect("approve");
    broker.lock_pdd_spec(&coord, "s1", None).expect("lock");
    let wt = broker.member_workspace_path(&bld).expect("wt");
    write_file(&wt.join("built.txt"), "ok\n");
    git(&wt, &["add", "built.txt"]);
    git(&wt, &["commit", "-q", "-m", "impl"]);
    broker
        .record_qa_signoff(&rev, Some(&bld), true, "ok", "", vec![])
        .expect("merge");
    broker.run_checks(&rev, None, true, None).expect("check");
    broker.run_spec_tests(&rev, "s1", None, None).expect("spec");

    // Precondition guard 1: when another non-pack blocker (`safety_proof_required`) is active,
    // `[done]` fails fast WITHOUT invoking the verification pack (0 pack runs).
    let pre_err = broker
        .post_message_with_gate(&coord, Some("main"), "[done] missing step-4", None)
        .expect_err("must block on safety_proof_required")
        .to_string();
    assert!(
        pre_err.contains("safety_proof_required"),
        "expected safety_proof_required, got: {pre_err}"
    );
    assert_eq!(
        count_lines(&run_count),
        0,
        "pack must NOT execute while non-pack blockers remain"
    );

    // Now satisfy all non-pack gates on HEAD (still 0 @qa members).
    satisfy_non_pack_gates_on_head(&broker, &rev);

    // 1. doctor fails -> unconditional down, fails closed, records doctor_passed=false,
    //    and surfaces the mock's exact stderr diagnostic ("doctor health probe failed").
    write_file(&mode_file, "doctor_fail");
    let _ = fs::remove_file(&down_marker);
    let doc_err = broker
        .post_message_with_gate(&coord, Some("main"), "[done] doctor fail", None)
        .expect_err("doctor failure must fail closed")
        .to_string();
    assert!(
        down_marker.is_file(),
        "down must run unconditionally on doctor fail"
    );
    assert!(
        doc_err.contains("honesty-pack") && doc_err.contains("doctor health probe failed"),
        "doctor failure error must surface pack name and exact stderr detail ('doctor health probe failed'): {doc_err}"
    );
    let last_run = broker
        .get_verification_ledger()
        .expect("ledger")
        .verification_pack_runs()
        .pop()
        .expect("recorded pack run");
    assert!(!last_run.passed && !last_run.doctor_passed && last_run.teardown_clean);

    // 2. verify fails -> unconditional down, fails closed, and surfaces the exact failing feature
    //    or stderr detail ("auth-regression" or "expected 200 got 500").
    write_file(&mode_file, "verify_fail");
    let _ = fs::remove_file(&down_marker);
    let ver_err = broker
        .post_message_with_gate(&coord, Some("main"), "[done] verify fail", None)
        .expect_err("verify failure must fail closed")
        .to_string();
    assert!(
        down_marker.is_file(),
        "down must run unconditionally on verify fail"
    );
    assert!(
        ver_err.contains("honesty-pack")
            && (ver_err.contains("auth-regression") || ver_err.contains("expected 200 got 500")),
        "verify failure error must surface pack name and exact failure detail ('auth-regression' or 'expected 200 got 500'): {ver_err}"
    );
    let last_run = broker
        .get_verification_ledger()
        .expect("ledger")
        .verification_pack_runs()
        .pop()
        .expect("recorded pack run");
    assert!(!last_run.passed && last_run.doctor_passed && last_run.teardown_clean);

    // 3. leaked process (`lingeringProcesses: 1`) -> fails closed, records leaked_processes=1.
    write_file(&mode_file, "leak");
    let leak_err = broker
        .post_message_with_gate(&coord, Some("main"), "[done] leak fail", None)
        .expect_err("leaked process must fail closed")
        .to_string();
    assert!(
        leak_err.contains("honesty-pack") && leak_err.to_ascii_lowercase().contains("leak"),
        "leak failure error must surface pack name and leak detail: {leak_err}"
    );
    let last_run = broker
        .get_verification_ledger()
        .expect("ledger")
        .verification_pack_runs()
        .pop()
        .expect("recorded pack run");
    assert!(!last_run.passed && !last_run.teardown_clean && last_run.leaked_processes == 1);

    // 4. dirty git tree (`git_clean == false`) -> fails closed, records git_clean=false.
    write_file(&mode_file, "ok");
    let dirty_probe = repo.join("untracked-dirty.txt");
    write_file(&dirty_probe, "dirty\n");
    let dirty_res = broker.post_message_with_gate(&coord, Some("main"), "[done] dirty fail", None);
    let _ = fs::remove_file(&dirty_probe);
    let dirty_err = dirty_res
        .expect_err("dirty git tree must fail closed")
        .to_string();
    let dirty_low = dirty_err.to_ascii_lowercase();
    assert!(
        dirty_err.contains("honesty-pack")
            && (dirty_low.contains("git_clean") || dirty_low.contains("dirty")),
        "dirty git failure error must surface pack name and git_clean detail: {dirty_err}"
    );
    let last_run = broker
        .get_verification_ledger()
        .expect("ledger")
        .verification_pack_runs()
        .pop()
        .expect("recorded pack run");
    assert!(!last_run.passed && !last_run.git_clean);

    // Confirm no `[done]` post was written by any of the failing attempts.
    assert!(
        !broker.has_coordinator_done().expect("has_done"),
        "failed auto-verify attempts must never post [done]"
    );

    // Precondition guard 3: explicit `override_gate_reason` bypasses pack auto-execution.
    let runs_before_override = count_lines(&run_count);
    let overridden = broker
        .post_message_with_gate(
            &coord,
            Some("main"),
            "[done] Verified externally.",
            Some("verified externally in CI pipeline"),
        )
        .expect("explicit override_gate_reason must succeed without running pack");
    assert!(overridden.signals.is_done());
    assert_eq!(
        count_lines(&run_count),
        runs_before_override,
        "override_gate_reason must not trigger pack execution"
    );
}

#[cfg(unix)]
struct ScriptedZeroQaExecutor {
    client: reqwest::Client,
    coord_turns: AtomicUsize,
    qa_turns: AtomicUsize,
    done_error: Mutex<Option<String>>,
    abort_notify: Arc<tokio::sync::Notify>,
}

#[cfg(unix)]
impl ScriptedZeroQaExecutor {
    fn new() -> Self {
        Self {
            client: reqwest::Client::new(),
            coord_turns: AtomicUsize::new(0),
            qa_turns: AtomicUsize::new(0),
            done_error: Mutex::new(None),
            abort_notify: Arc::new(tokio::sync::Notify::new()),
        }
    }

    async fn call_mcp(&self, url: &str, token: &str, tool: &str, args: Value) -> Value {
        let resp = self
            .client
            .post(url)
            .bearer_auth(token)
            .json(&json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/call",
                "params": { "name": tool, "arguments": args }
            }))
            .send()
            .await
            .expect("MCP HTTP call");
        assert_eq!(resp.status(), reqwest::StatusCode::OK);
        resp.json::<Value>().await.expect("valid MCP json")
    }
}

#[cfg(unix)]
impl TurnExecutor for ScriptedZeroQaExecutor {
    fn execute_turn(&self, req: TurnRequest) -> BoxTurnFuture<'_> {
        Box::pin(async move {
            if req.role == RoleId::Qa {
                self.qa_turns.fetch_add(1, Ordering::SeqCst);
            }
            match req.member.as_str() {
                "coordinator" => {
                    let turn = self.coord_turns.fetch_add(1, Ordering::SeqCst);
                    if turn == 0 {
                        let _ = self
                            .call_mcp(
                                &req.mcp_url,
                                &req.mcp_token,
                                "swarm",
                                json!({"action": "title", "title": "Zero-QA Auto-Verify Run"}),
                            )
                            .await;
                        // Add `rev-1` and `impl-builder` BEFORE `spec-auth` so both already exist
                        // on the board before `spec-auth` posts `@rev-1` (zero startup race).
                        for (name, role, ws, brief) in [
                            (
                                "rev-1",
                                "reviewer",
                                "inherit",
                                "Approve spec & review builder",
                            ),
                            ("impl-builder", "builder", "share", "Implement built.txt"),
                            ("spec-auth", "spec-author", "inherit", "Submit spec s1"),
                        ] {
                            let add = self
                                .call_mcp(
                                    &req.mcp_url,
                                    &req.mcp_token,
                                    "swarm",
                                    json!({
                                        "action": "add",
                                        "name": name,
                                        "role": role,
                                        "workspace": ws,
                                        "brief": brief
                                    }),
                                )
                                .await;
                            assert_eq!(add["result"]["isError"], false, "swarm add {name}: {add}");
                        }
                    } else if req.user_message.contains("reviewer approved on HEAD") {
                        // Coordinator posts terminal `[done]` WITHOUT ever spawning `@qa`.
                        let done_res = self
                            .call_mcp(
                                &req.mcp_url,
                                &req.mcp_token,
                                "post_message",
                                json!({"text": "[done] Verified at $0 QA tokens"}),
                            )
                            .await;
                        if done_res["result"]["isError"] != false {
                            let msg = done_res["result"]["content"][0]["text"]
                                .as_str()
                                .unwrap_or("unknown MCP error")
                                .to_owned();
                            if let Ok(mut slot) = self.done_error.lock() {
                                *slot = Some(msg);
                            }
                            self.abort_notify.notify_one();
                        }
                    }
                }
                "spec-auth" => {
                    let sub = self
                        .call_mcp(
                            &req.mcp_url,
                            &req.mcp_token,
                            "pdd",
                            json!({
                                "action": "submit_spec",
                                "spec_id": "s1",
                                "invariants": ["built.txt exists"],
                                "locked_paths": [],
                                "test_command": "test -f built.txt"
                            }),
                        )
                        .await;
                    assert_eq!(sub["result"]["isError"], false, "submit_spec: {sub}");
                    let _ = self
                        .call_mcp(
                            &req.mcp_url,
                            &req.mcp_token,
                            "post_message",
                            json!({"text": "@rev-1 s1 spec submitted; approve invariants"}),
                        )
                        .await;
                }
                "rev-1" => {
                    if req.user_message.contains("approve invariants") {
                        let app = self
                            .call_mcp(
                                &req.mcp_url,
                                &req.mcp_token,
                                "pdd",
                                json!({"action": "approve_invariants", "spec_id": "s1"}),
                            )
                            .await;
                        assert_eq!(app["result"]["isError"], false, "approve: {app}");
                        let lock = self
                            .call_mcp(
                                &req.mcp_url,
                                &req.mcp_token,
                                "pdd",
                                json!({"action": "lock_spec", "spec_id": "s1"}),
                            )
                            .await;
                        assert_eq!(lock["result"]["isError"], false, "lock: {lock}");
                        let _ = self
                            .call_mcp(
                                &req.mcp_url,
                                &req.mcp_token,
                                "post_message",
                                json!({"text": "@impl-builder s1 locked; implement now"}),
                            )
                            .await;
                    } else if req.user_message.contains("ready for review") {
                        let sign_b = self
                            .call_mcp(
                                &req.mcp_url,
                                &req.mcp_token,
                                "verify",
                                json!({
                                    "action": "record_signoff",
                                    "member": "impl-builder",
                                    "approved": true,
                                    "summary": "Builder commit approved and merged"
                                }),
                            )
                            .await;
                        assert_eq!(
                            sign_b["result"]["isError"], false,
                            "builder signoff: {sign_b}"
                        );
                        let chk = self
                            .call_mcp(
                                &req.mcp_url,
                                &req.mcp_token,
                                "run_check",
                                json!({"mode": "full"}),
                            )
                            .await;
                        assert_eq!(chk["result"]["isError"], false, "run_check: {chk}");
                        let spec = self
                            .call_mcp(
                                &req.mcp_url,
                                &req.mcp_token,
                                "verify",
                                json!({"action": "run_spec_tests", "spec_id": "s1"}),
                            )
                            .await;
                        assert_eq!(spec["result"]["isError"], false, "run_spec_tests: {spec}");
                        let br = self
                            .call_mcp(
                                &req.mcp_url,
                                &req.mcp_token,
                                "verify",
                                json!({
                                    "action": "record_blast_radius",
                                    "whole_run": true,
                                    "proofs": [{
                                        "surface": "completion-gate",
                                        "safety_fact": "built.txt verified on HEAD",
                                        "proof_step": 4,
                                        "command": "test -f built.txt",
                                        "exit_code": 0,
                                        "observed": "built.txt present"
                                    }]
                                }),
                            )
                            .await;
                        assert_eq!(br["result"]["isError"], false, "blast_radius: {br}");
                        let whole = self
                            .call_mcp(
                                &req.mcp_url,
                                &req.mcp_token,
                                "verify",
                                json!({
                                    "action": "record_signoff",
                                    "whole_run": true,
                                    "approved": true,
                                    "summary": "Whole run verified"
                                }),
                            )
                            .await;
                        assert_eq!(whole["result"]["isError"], false, "whole signoff: {whole}");
                        let _ = self
                            .call_mcp(
                                &req.mcp_url,
                                &req.mcp_token,
                                "post_message",
                                json!({"text": "@coordinator [done] reviewer approved on HEAD"}),
                            )
                            .await;
                    }
                }
                "impl-builder" if req.user_message.contains("implement now") => {
                    write_file(&req.cwd.join("built.txt"), "implemented\n");
                    git(&req.cwd, &["add", "built.txt"]);
                    git(&req.cwd, &["commit", "-q", "-m", "implement built.txt"]);
                    let _ = self
                        .call_mcp(
                            &req.mcp_url,
                            &req.mcp_token,
                            "post_message",
                            json!({"text": "@rev-1 [done] built.txt committed; ready for review"}),
                        )
                        .await;
                }
                _ => {}
            }
            Ok(TurnOutcome {
                session_id: Some(format!("sess-{}", req.member)),
                final_text: "ok".to_owned(),
                quota_exhausted: false,
            })
        })
    }
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn inv_vp4_supervisor_e2e_zero_qa_llm_turns_on_passing_pack() {
    let tmp = TempDir::new().expect("tempdir");
    let repo_dir = tmp.path().join("repo");
    let run_dir = tmp.path().join("run");
    let mode_file = tmp.path().join("mode.txt");
    let pack_runs = tmp.path().join("smoke.runs");
    let pack_down = tmp.path().join("smoke.down");
    fs::create_dir_all(&repo_dir).expect("mkdir repo");
    fs::create_dir_all(&run_dir).expect("mkdir run");
    write_file(&mode_file, "ok");

    write_file(&repo_dir.join("README.md"), "# supervisor auto-verify\n");
    write_file(
        &repo_dir.join(".swarm/project.toml"),
        "[project]\nname = \"sup-auto-verify\"\nproof_tier = \"standard\"\njigs = []\n",
    );
    write_file(
        &repo_dir.join(".swarm/models.toml"),
        "[defaults]\ndriver = \"claude\"\nprovider = \"claude\"\nmodel = \"opus\"\n",
    );
    git(&repo_dir, &["init", "-q"]);
    write_mock_pack_ctl(&repo_dir, "smoke-pack", &mode_file, &pack_runs, &pack_down);
    git(&repo_dir, &["add", "-A"]);
    git(&repo_dir, &["commit", "-q", "-m", "init with smoke-pack"]);

    let executor = Arc::new(ScriptedZeroQaExecutor::new());
    let abort = Arc::clone(&executor.abort_notify);
    let supervisor = SwarmSupervisor::new(Arc::clone(&executor));

    let run_fut = supervisor.run(RunOptions {
        target: repo_dir.clone(),
        run_dir: run_dir.clone(),
        goal: "Ship feature and auto-verify smoke-pack at $0 QA tokens".to_owned(),
        port: 0,
        driver_override: None,
        model_override: None,
        proof_tier_override: Some(ProofTier::Standard),
        watchdog_interval: Duration::from_secs(60),
    });

    let summary = tokio::select! {
        res = tokio::time::timeout(Duration::from_secs(20), run_fut) => {
            res.expect("supervisor run timed out").expect("supervisor run succeeded")
        }
        () = abort.notified() => {
            let err = executor
                .done_error
                .lock()
                .ok()
                .and_then(|g| g.clone())
                .unwrap_or_else(|| "terminal [done] rejected".to_owned());
            panic!("terminal [done] over MCP must auto-execute smoke-pack at 0 @qa turns, but failed: {err}");
        }
    };

    assert!(summary.completed, "swarm must complete cleanly");
    assert_eq!(
        executor.qa_turns.load(Ordering::SeqCst),
        0,
        "passing deterministic verification pack must consume 0 @qa LLM turns ($0 tokens)"
    );
    assert_eq!(
        count_lines(&pack_runs),
        1,
        "smoke-pack must be executed once by broker"
    );
    assert!(pack_down.is_file(), "smoke-pack down teardown must run");

    let head = git(&repo_dir, &["rev-parse", "HEAD"]);
    let store = BoardStore::open(&run_dir.join("run.db")).expect("reopen run.db");
    let ledger_raw = store
        .get_meta("verification_ledger")
        .expect("get ledger")
        .expect("ledger present");
    let ledger: VerificationLedger = serde_json::from_str(&ledger_raw).expect("parse ledger");
    let pack_rec = ledger
        .proofs
        .iter()
        .rev()
        .find(|p| {
            p.kind == ProofKind::VerificationPack
                && p.verification_pack()
                    .is_some_and(|r| r.pack_name == "smoke-pack")
        })
        .expect("ProofKind::VerificationPack persisted in run.db");
    assert!(pack_rec.passed);
    assert_eq!(pack_rec.commit_sha.as_deref(), Some(head.as_str()));
    let pack_run = pack_rec.verification_pack().expect("pack detail");
    assert!(
        pack_run.passed && pack_run.doctor_passed && pack_run.teardown_clean && pack_run.git_clean
    );
    assert_eq!(pack_run.leaked_processes, 0);
}

#[cfg(unix)]
#[test]
fn inv_vp4_fast_and_quickfix_done_never_auto_execute_packs() {
    for (label, mode, tier) in [
        ("fast-tier", WorkflowMode::Standard, ProofTier::Fast),
        ("quick-fix", WorkflowMode::QuickFix, ProofTier::Standard),
    ] {
        let tmp = TempDir::new().expect("tempdir");
        let repo = tmp.path().join("repo");
        let run_dir = tmp.path().join("run");
        let mode_file = tmp.path().join("mode.txt");
        let run_count = tmp.path().join("skip.runs");
        let down_marker = tmp.path().join("skip.down");
        fs::create_dir_all(&repo).expect("mkdir repo");
        fs::create_dir_all(&run_dir).expect("mkdir run");
        write_file(&mode_file, "ok");

        write_file(&repo.join("README.md"), &format!("# {label}\n"));
        write_file(
            &repo.join(".swarm/project.toml"),
            &format!(
                "[project]\nname = \"{label}\"\nproof_tier = \"{}\"\njigs = []\n",
                tier.as_str()
            ),
        );
        git(&repo, &["init", "-q"]);
        write_mock_pack_ctl(&repo, "skip-pack", &mode_file, &run_count, &down_marker);
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-q", "-m", "init with skip-pack"]);

        let (broker, _) = SwarmBroker::open_in_memory_with_models_config(
            repo.clone(),
            run_dir,
            ModelsConfig::default(),
        )
        .expect("broker");
        broker.set_workflow_mode(mode).expect("mode");
        broker.set_proof_tier(tier).expect("tier");

        let coord = MemberName::coordinator();
        broker
            .add_worker(
                &coord,
                AddWorkerParams {
                    name: "rev-1".to_owned(),
                    role: RoleId::Reviewer,
                    brief: "Review".to_owned(),
                    model: None,
                    workspace: WorkspaceMode::Inherit,
                    channels: vec!["main".to_owned()],
                    fork: None,
                    owned_paths: Vec::new(),
                },
            )
            .expect("add reviewer");
        let rev = member("rev-1");
        broker.run_checks(&rev, None, true, None).expect("check");
        broker
            .record_signoff_with_proofs(
                &rev,
                None,
                true,
                true,
                "Approved",
                "checked",
                vec!["run_check".to_owned()],
                vec![],
            )
            .expect("whole-run signoff");

        let done = broker
            .post_message_with_gate(
                &coord,
                Some("main"),
                &format!("[done] Shipped under {label}"),
                None,
            )
            .unwrap_or_else(|e| panic!("terminal [done] under {label} must succeed: {e}"));
        assert!(done.signals.is_done(), "{label}: expected [done] post");
        assert_eq!(
            count_lines(&run_count),
            0,
            "{label}: terminal [done] must NOT auto-execute verification packs (ran {} time(s))",
            count_lines(&run_count)
        );
    }
}

// ============================================================================
// INV-VP5: Coordinator prompt & campaign goal eliminate routine `@qa` spawns
// ============================================================================

fn line_mentions_broker_auto_packs_at_done(line: &str) -> bool {
    let low = line.to_ascii_lowercase();
    low.contains("broker")
        && (low.contains("pack") || low.contains(".swarm/verify"))
        && (low.contains("auto")
            || low.contains("deterministic")
            || low.contains("runs")
            || low.contains("executes"))
        && low.contains("[done]")
}

fn line_reserves_qa_for_failure_or_exploratory_ui(line: &str) -> bool {
    let low = line.to_ascii_lowercase();
    low.contains("@qa")
        && (low.contains("fail") || low.contains("failure"))
        && (low.contains("exploratory") || low.contains("ui") || low.contains("visual"))
        && (low.contains("only")
            || low.contains("reserve")
            || low.contains("when")
            || low.contains("if ")
            || low.contains("unless")
            || low.contains("do not")
            || low.contains("never"))
}

#[test]
fn inv_vp5_coordinator_prompt_and_campaign_goal_eliminate_routine_qa_spawn() {
    let repo_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let on_disk_path = repo_root.join("packs/roles/coordinator.md");
    let on_disk = fs::read_to_string(&on_disk_path)
        .unwrap_or_else(|e| panic!("read {}: {e}", on_disk_path.display()));

    let tmp = TempDir::new().expect("tempdir");
    let empty_packs = tmp.path().join("empty-packs");
    let fake_repo = tmp.path().join("repo-standard");
    fs::create_dir_all(&empty_packs).expect("mkdir empty-packs");
    write_file(
        &fake_repo.join(".swarm/project.toml"),
        "[project]\nproof_tier = \"standard\"\njigs = []\n",
    );

    // (a) Tier-3 embedded `PacksLoader::load_role_persona(Coordinator)` equals on-disk
    // `packs/roles/coordinator.md`, and live `render-prompt --role coordinator` embeds it.
    let loader = PacksLoader::new(empty_packs.clone());
    let embedded = loader.load_role_persona(&fake_repo, RoleId::Coordinator);
    assert_eq!(
        embedded, on_disk,
        "Tier-3 embedded coordinator persona must match packs/roles/coordinator.md"
    );

    let rendered_out = run_render_prompt(&fake_repo, &empty_packs, "coordinator", None);
    assert!(
        rendered_out.status.success(),
        "render-prompt --role coordinator failed: {}",
        String::from_utf8_lossy(&rendered_out.stderr)
    );
    let rendered = String::from_utf8(rendered_out.stdout).expect("utf8");
    assert!(
        rendered.contains(embedded.trim()),
        "live render-prompt output must contain the embedded coordinator persona"
    );

    // Line-by-line checks on the coordinator persona:
    // 1. No line pairs `@qa` with `run_verification_pack` or `.swarm/verify`.
    for (idx, line) in embedded.lines().enumerate() {
        let low = line.to_ascii_lowercase();
        let pairs_qa_with_pack = low.contains("@qa")
            && (low.contains("run_verification_pack") || low.contains(".swarm/verify"));
        assert!(
            !pairs_qa_with_pack,
            "coordinator.md line {} must NOT pair `@qa` with `run_verification_pack` or `.swarm/verify`: {line}",
            idx + 1
        );
    }

    // 2. Some line states the broker runs deterministic packs at `[done]` AND reserves `@qa` for
    //    pack failures or exploratory/UI QA.
    let has_broker_and_qa_reserve_line = embedded.lines().any(|line| {
        line_mentions_broker_auto_packs_at_done(line)
            && line_reserves_qa_for_failure_or_exploratory_ui(line)
    });
    assert!(
        has_broker_and_qa_reserve_line,
        "coordinator.md must have a line stating the broker deterministically runs packs at `[done]` and that `@qa` is reserved for pack failures or exploratory/UI QA"
    );

    // (b) `src/core/campaign.rs` (`validate_and_build_campaign` / `compose_campaign_goal`):
    let mk_brief = |id: &str, title: &str, goal: &str| BriefProposal {
        id: id.to_owned(),
        title: title.to_owned(),
        goal: goal.to_owned(),
        locked_decisions: vec!["Keep verification honest".to_owned()],
        proof_tier: ProofTier::Standard,
        workflow_mode: WorkflowMode::Standard,
        benchmark_required: false,
        status: BriefStatus::Pending,
        launched_run_id: None,
        created_at_utc: "2026-12-11T00:00:00Z".to_owned(),
    };

    let solo = validate_and_build_campaign(
        &[mk_brief("b1", "Solo Ticket", "Implement solo feature.")],
        None,
        &BTreeMap::new(),
    )
    .expect("valid solo campaign");
    let solo_goal = compose_campaign_goal(&solo.title, &solo.tickets);
    assert_eq!(solo.composed_goal, solo_goal);
    assert!(
        !solo_goal.contains("@qa"),
        "solo campaign goal must not spawn @qa: {solo_goal}"
    );

    let batch = validate_and_build_campaign(
        &[
            mk_brief("b1", "Core Logic", "Implement core logic."),
            mk_brief("b2", "CLI Wiring", "Wire CLI command."),
        ],
        Some("Two-Ticket Batch"),
        &BTreeMap::new(),
    )
    .expect("valid batch campaign");
    let batch_goal = compose_campaign_goal(&batch.title, &batch.tickets);
    assert_eq!(batch.composed_goal, batch_goal);

    // Line-by-line checks on the batch campaign goal:
    for (idx, line) in batch_goal.lines().enumerate() {
        let normalized = line.replace('`', "").to_ascii_lowercase();
        let compact: String = normalized.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(
            !compact.contains("@reviewer + @qa")
                && !compact.contains("@reviewer+@qa")
                && !compact.contains("@qa + @reviewer"),
            "campaign goal line {} must NOT unconditionally pair `@reviewer` + `@qa`: {line}",
            idx + 1
        );
        if normalized.contains("@qa") {
            assert!(
                !(normalized.contains("run_verification_pack")
                    || normalized.contains(".swarm/verify")),
                "campaign goal line {} must NOT pair `@qa` with `run_verification_pack` or `.swarm/verify`: {line}",
                idx + 1
            );
            assert!(
                line_reserves_qa_for_failure_or_exploratory_ui(line),
                "campaign goal line {} mentions `@qa` without restricting it to pack failure or exploratory/UI QA: {line}",
                idx + 1
            );
        }
    }

    assert!(
        batch_goal
            .lines()
            .any(line_mentions_broker_auto_packs_at_done),
        "batch campaign goal must state on a line that the broker runs deterministic packs at `[done]`: {batch_goal}"
    );
}
