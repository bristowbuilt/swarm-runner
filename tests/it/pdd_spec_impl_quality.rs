//! Spec and implementation quality, Slice B: acceptance tests for what a spec author, builder
//! and reviewer are told and what the harness checks for them.
//!
//! - B1 Authoritative specs: `[project].authoritative_specs` in `.swarm.toml` is listed in the
//!   standing instructions of a spec author, a reviewer and every blind council member, and of
//!   no one else; the blind snapshot keeps `.swarm.toml` and the listed files.
//! - B2 Repository context: the coordinator's kickoff and a spec author's first message inline
//!   `.swarm/advisor.md` (at most 4 KB, cut on a line boundary, with a notice), a `[boundaries]`
//!   summary and the launch plan; a builder keeps the notes path only and a blind council member
//!   gets none of it. A blind member's wake-up points at `council_submit`, never `post_message`.
//! - B3 Jev receipt: `pdd{action:"submit_spec"}` returns the spec's `t=spec` receipt as
//!   `jev_receipt`; `pdd{action:"status"}` lists every one as `jev_spec_receipts`.
//! - B4 Spec author workspace: `swarm{action:"add"}` gives a spec author its own worktree unless
//!   `workspace:"inherit"` is asked for.
//! - B5 Lock gate: a test run that executed no test (compile error, syntax or import error, no
//!   tests collected) is "could not run", not a failing test; `lock_spec` returns the counts of
//!   the failing run; `[boundaries]` is checked at lock on the files the run touched only.
//! - B6 Jigs: with `--mode fast --base <sha>` the Rust, TypeScript and Python jigs lint only the
//!   files changed since the base; the Swift jig runs `SwiftLint` when it is installed and
//!   configured.
//! - B7 Advisory output: `run_check` returns `advisory_warnings` for oversized files that grew
//!   and unwired new exports; `verify{action:"record_signoff"}` takes structured `findings` and
//!   returns a non-blocking `advisory_warning` for a sign-off that says too little.
//! - B8 Role files: the coordinator, spec author, builder, reviewer and council judge files gain
//!   the matching instructions, within a size budget, with the embedded copies in step.
//!
//! Each test gathers every contract point it finds broken and fails once, listing them all.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::too_many_lines,
    reason = "acceptance tests fail loudly with the reason"
)]

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, header};
use serde_json::{Value, json};
use tempfile::TempDir;
use tower::ServiceExt;

use swarm_runner::adapters::broker::{AddWorkerParams, AddedWorker, SwarmBroker};
use swarm_runner::adapters::config::{ProjectMeta, load_or_detect_project_config};
use swarm_runner::adapters::council::materialize_blind_snapshot_with_base;
use swarm_runner::adapters::mcp::build_mcp_router;
use swarm_runner::adapters::packs_loader::PacksLoader;
use swarm_runner::adapters::supervisor::{
    build_member_system_prompt, coordinator_kickoff_prompt, format_wakeup_delta_for_member,
    prepend_parked_brief_if_any, worker_first_message,
};
use swarm_runner::core::check_mode::CheckMode;
use swarm_runner::core::checks::{SourceFile, check_layer_boundaries, check_manifest_purity};
use swarm_runner::core::completion::{
    QaSignOff, SpecCommandOutcome, SpecTestSummary, classify_command_outcome,
    parse_spec_test_summary,
};
use swarm_runner::core::jev::{
    DeterministicDiffTriggers, JevDecisionReceipt, JevPhase, JevPolicy, LaunchOverrides,
    resolve_launch_plan,
};
use swarm_runner::core::packs::{
    ADVISOR_CONTEXT_MAX_BYTES, AUTHORITATIVE_SPECS_HEADING, compose_coordinator_kickoff_prompt,
};
use swarm_runner::core::providers::ModelsConfig;
use swarm_runner::core::types::{MemberName, ProofTier, RoleId, Seq, WorkflowMode, WorkspaceMode};

// ---------------------------------------------------------------------------------------------
// Fixtures
// ---------------------------------------------------------------------------------------------

const GOAL: &str = "OWNER-GOAL-MARKER-7310: add the ledger export";
const NOTES_MARKER: &str = "ADVISOR-NOTES-MARKER-4419";
const J1: &str = "council-judge-1";
const J2: &str = "council-judge-2";

/// Every broken contract point of one test, reported together.
#[derive(Default)]
struct Checks(Vec<String>);

impl Checks {
    fn check(&mut self, ok: bool, what: impl Into<String>) {
        if !ok {
            self.0.push(what.into());
        }
    }

    fn has(&mut self, haystack: &str, needle: &str, what: &str) {
        self.check(
            haystack.contains(needle),
            format!("{what}: expected to find `{needle}` in:\n{haystack}"),
        );
    }

    fn lacks(&mut self, haystack: &str, needle: &str, what: &str) {
        self.check(
            !haystack.contains(needle),
            format!("{what}: must not contain `{needle}`:\n{haystack}"),
        );
    }

    /// Some line of `text` holds every one of `tokens`, ignoring case and backticks.
    fn line_has(&mut self, text: &str, tokens: &[&str], what: &str) {
        self.check(
            line_with(text, tokens),
            format!("{what}: expected one line holding all of {tokens:?} in:\n{text}"),
        );
    }

    fn finish(self) {
        assert!(
            self.0.is_empty(),
            "{} contract point(s) not met:\n- {}",
            self.0.len(),
            self.0.join("\n- ")
        );
    }
}

/// Whether some line of `text` holds every one of `tokens`, ignoring case and backticks.
fn line_with(text: &str, tokens: &[&str]) -> bool {
    text.lines().any(|line| {
        let plain = line.replace('`', "").to_lowercase();
        tokens.iter().all(|t| plain.contains(&t.to_lowercase()))
    })
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .expect("spawn git");
    assert!(
        out.status.success(),
        "git {args:?} in {} failed: {}",
        dir.display(),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

fn write_f(path: &Path, body: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("mkdir parent");
    }
    fs::write(path, body).expect("write file");
}

/// A fresh repository with LF line endings on every platform, holding `files`; returns its
/// first commit.
fn init_repo(dir: &Path, files: &[(&str, &str)]) -> String {
    fs::create_dir_all(dir).expect("mkdir repo");
    git(dir, &["init", "-q", "-b", "main"]);
    git(dir, &["config", "core.autocrlf", "false"]);
    git(dir, &["config", "core.eol", "lf"]);
    git(dir, &["config", "user.email", "quality@test.local"]);
    git(dir, &["config", "user.name", "Spec Impl Quality"]);
    write_f(&dir.join("README.md"), "# fixture\n");
    for (rel, body) in files {
        write_f(&dir.join(rel), body);
    }
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-q", "-m", "base"]);
    git(dir, &["rev-parse", "HEAD"])
}

/// Writes `files`, commits everything and returns the commit.
fn commit(dir: &Path, files: &[(&str, &str)], msg: &str) -> String {
    for (rel, body) in files {
        write_f(&dir.join(rel), body);
    }
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-q", "-m", msg]);
    git(dir, &["rev-parse", "HEAD"])
}

fn member(name: &str) -> MemberName {
    MemberName::parse_any(name).expect("valid member name")
}

fn worker(name: &str, role: RoleId, workspace: WorkspaceMode) -> AddWorkerParams {
    AddWorkerParams {
        name: name.to_owned(),
        role,
        brief: format!("ASSIGNMENT-FOR-{name}"),
        model: None,
        workspace,
        channels: vec!["main".to_owned()],
        fork: None,
        owned_paths: Vec::new(),
    }
}

/// A live run on a fresh repository: the broker is opened after the first commit, so that
/// commit is the run's base.
struct Run {
    tmp: TempDir,
    repo: PathBuf,
    broker: Arc<SwarmBroker>,
    coord_token: String,
    coord: MemberName,
    base_sha: String,
}

impl Run {
    fn open(files: &[(&str, &str)]) -> Self {
        let tmp = TempDir::new().expect("tempdir");
        let repo = tmp.path().join("repo");
        let base_sha = init_repo(&repo, files);
        let (broker, coord_token) = SwarmBroker::open_with_models_config(
            repo.clone(),
            tmp.path().join("run"),
            ModelsConfig::default(),
        )
        .expect("open broker");
        broker
            .set_workflow_mode(WorkflowMode::Standard)
            .expect("standard mode");
        broker
            .set_proof_tier(ProofTier::Standard)
            .expect("standard tier");
        broker
            .set_inherit_workspace_consent(true)
            .expect("inherit consent");
        Self {
            tmp,
            repo,
            broker: Arc::new(broker),
            coord_token,
            coord: MemberName::coordinator(),
            base_sha,
        }
    }

    fn add(&self, name: &str, role: RoleId, workspace: WorkspaceMode) -> MemberName {
        self.broker
            .add_worker(&self.coord, worker(name, role, workspace))
            .expect("add worker")
            .name
    }

    fn add_parked(&self, name: &str, role: RoleId) {
        self.broker
            .add_worker_on_ticket_with_options(
                &self.coord,
                worker(name, role, WorkspaceMode::Inherit),
                None,
                true,
            )
            .expect("add parked worker");
    }

    fn token(&self, name: &str) -> String {
        self.broker
            .list_members_with_tokens()
            .expect("members with tokens")
            .into_iter()
            .find(|(m, _)| m.name.as_str() == name)
            .map_or_else(|| format!("no-such-member-{name}"), |(_, token)| token)
    }

    fn workspace(&self, name: &str) -> PathBuf {
        self.broker
            .member_workspace_path(&member(name))
            .expect("member workspace")
    }

    /// A first-message input for `name`, as the broker hands one to the supervisor.
    fn added(&self, name: &str, role: RoleId) -> AddedWorker {
        AddedWorker {
            name: member(name),
            role,
            brief: format!("ASSIGNMENT-FOR-{name}"),
            model: "opus".to_owned(),
            workspace_path: self.repo.to_string_lossy().into_owned(),
            auth_token: String::new(),
            brief_seq: Seq(1),
            fork_from: None,
            start_parked: false,
        }
    }

    /// Submits spec `id` as `author` with `test_command` and has `reviewer` approve it.
    fn approved_spec(&self, author: &str, reviewer: &str, id: &str, test_command: &str) {
        self.broker
            .submit_pdd_spec(
                &member(author),
                id.to_owned(),
                vec!["INV-1: the export is lossless".to_owned()],
                vec!["tests/export_spec.txt".to_owned()],
                Some(ProofTier::Standard),
                Some(test_command.to_owned()),
                None,
            )
            .expect("submit spec");
        self.broker
            .approve_invariants_as_member(&member(reviewer), id)
            .expect("approve spec");
    }

    fn head(&self) -> String {
        git(&self.repo, &["rev-parse", "HEAD"])
    }
}

async fn mcp(router: &axum::Router, token: &str, method: &str, params: Value) -> Value {
    let body = json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params });
    let req = Request::builder()
        .method("POST")
        .uri("/mcp")
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(serde_json::to_vec(&body).expect("json body")))
        .expect("build request");
    let resp = router.clone().oneshot(req).await.expect("oneshot");
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .expect("read body");
    serde_json::from_slice(&bytes).unwrap_or(Value::Null)
}

async fn call(router: &axum::Router, token: &str, tool: &str, args: Value) -> Value {
    mcp(
        router,
        token,
        "tools/call",
        json!({ "name": tool, "arguments": args }),
    )
    .await
}

/// `true` unless the call returned a tool result that is not an error.
fn is_error(resp: &Value) -> bool {
    resp.pointer("/result/isError").and_then(Value::as_bool) != Some(false)
}

fn tool_text(resp: &Value) -> String {
    resp.pointer("/result/content/0/text")
        .and_then(Value::as_str)
        .map_or_else(|| resp.to_string(), ToOwned::to_owned)
}

/// The tool's JSON payload, or `Null` for an error or unparsable result.
fn tool_json(resp: &Value) -> Value {
    if is_error(resp) {
        return Value::Null;
    }
    serde_json::from_str(&tool_text(resp)).unwrap_or(Value::Null)
}

/// `value[key]` is absent or `null`.
fn absent(value: &Value, key: &str) -> bool {
    value.get(key).is_none_or(Value::is_null)
}

/// The part of a standing prompt from `heading` to the next section break.
fn prompt_section(prompt: &str, heading: &str) -> Option<String> {
    let start = prompt.find(heading)?;
    let rest = &prompt[start + heading.len()..];
    let end = ["\n---", "\n## ", "\n# "]
        .iter()
        .filter_map(|stop| rest.find(stop))
        .min()
        .unwrap_or(rest.len());
    Some(rest[..end].to_owned())
}

// ---------------------------------------------------------------------------------------------
// B1: authoritative specs
// ---------------------------------------------------------------------------------------------

const SPEC_PATHS: [&str; 3] = [
    "docs/specs/api-contract.md",
    "docs/specs/security model.md",
    "SPEC.md",
];

const SWARM_TOML_WITH_SPECS: &str = "[project]\nname = \"ledger\"\nauthoritative_specs = [\"docs/specs/api-contract.md\", \"docs/specs/security model.md\", \"SPEC.md\"]\n";

const SPEC_FILES: [(&str, &str); 5] = [
    (".swarm.toml", SWARM_TOML_WITH_SPECS),
    ("docs/specs/api-contract.md", "# API contract\n"),
    ("docs/specs/security model.md", "# Security model\n"),
    ("SPEC.md", "# Product spec\n"),
    (".swarm/advisor.md", NOTES_MARKER),
];

/// Checks that `prompt` lists every path of [`SPEC_PATHS`], in order, one per line, under the
/// authoritative-specs heading.
fn check_lists_spec_paths(c: &mut Checks, prompt: &str, who: &str) {
    let Some(section) = prompt_section(prompt, AUTHORITATIVE_SPECS_HEADING) else {
        c.check(
            false,
            format!("{who}: standing prompt must have a `{AUTHORITATIVE_SPECS_HEADING}` section"),
        );
        return;
    };
    let mut from = 0;
    for path in SPEC_PATHS {
        let on_own_line = section
            .lines()
            .filter(|l| l.contains(path))
            .all(|l| SPEC_PATHS.iter().filter(|p| l.contains(*p)).count() == 1);
        match section[from..].find(path) {
            Some(at) => from += at + path.len(),
            None => c.check(
                false,
                format!("{who}: `{path}` must be listed, in configured order, in:\n{section}"),
            ),
        }
        c.check(
            on_own_line,
            format!("{who}: `{path}` must be on a line of its own in:\n{section}"),
        );
    }
}

#[test]
fn b1_authoritative_specs_are_listed_for_spec_authors_reviewers_and_blind_members() {
    let mut c = Checks::default();
    c.check(
        AUTHORITATIVE_SPECS_HEADING == "## Authoritative specs for this repository",
        "the section heading is `## Authoritative specs for this repository`",
    );

    // The setting parses, defaults to empty and is left out of a config that has none.
    let run = Run::open(&SPEC_FILES);
    let parsed = load_or_detect_project_config(&run.repo).expect("load .swarm.toml");
    c.check(
        parsed.project.authoritative_specs == SPEC_PATHS,
        format!(
            "[project].authoritative_specs must parse in order, got {:?}",
            parsed.project.authoritative_specs
        ),
    );
    c.check(
        run.broker.project_config().project.authoritative_specs == SPEC_PATHS,
        "the broker's project config carries authoritative_specs",
    );
    let default_meta = serde_json::to_value(ProjectMeta::default()).expect("serialize meta");
    c.check(
        ProjectMeta::default().authoritative_specs.is_empty()
            && default_meta.get("authoritative_specs").is_none(),
        "authoritative_specs defaults to empty and an empty list is not serialized",
    );

    // Listed for a spec author, a reviewer and every blind council member.
    for (name, role) in [
        ("sam-spec", RoleId::SpecAuthor),
        ("rita-reviewer", RoleId::Reviewer),
        (J1, RoleId::Reviewer),
        ("council-judge-r2-2", RoleId::Reviewer),
        ("spec-council-1", RoleId::Reviewer),
    ] {
        let prompt = build_member_system_prompt(&run.broker, &member(name), role);
        check_lists_spec_paths(&mut c, &prompt, &format!("`{name}` ({})", role.as_str()));
    }

    // Left out for the roles that do not judge against the specs.
    for (name, role) in [
        ("bob-builder", RoleId::Builder),
        ("max-mechanic", RoleId::Mechanic),
        ("sue-scout", RoleId::Scout),
    ] {
        let prompt = build_member_system_prompt(&run.broker, &member(name), role);
        let what = format!("standing prompt of `{name}` ({})", role.as_str());
        c.lacks(&prompt, AUTHORITATIVE_SPECS_HEADING, &what);
        c.lacks(&prompt, "docs/specs/api-contract.md", &what);
    }

    // No setting, no section, for anyone.
    let bare = Run::open(&[(".swarm.toml", "[project]\nname = \"ledger\"\n")]);
    c.check(
        bare.broker
            .project_config()
            .project
            .authoritative_specs
            .is_empty(),
        "a .swarm.toml without authoritative_specs parses as before, with an empty list",
    );
    for (name, role) in [
        ("sam-spec", RoleId::SpecAuthor),
        ("rita-reviewer", RoleId::Reviewer),
        (J1, RoleId::Reviewer),
        ("spec-council-1", RoleId::Reviewer),
    ] {
        let prompt = build_member_system_prompt(&bare.broker, &member(name), role);
        c.lacks(
            &prompt,
            AUTHORITATIVE_SPECS_HEADING,
            &format!("standing prompt of `{name}` with no authoritative_specs configured"),
        );
    }
    c.finish();
}

#[test]
fn b1_blind_snapshot_keeps_swarm_toml_and_the_listed_specs() {
    let run = Run::open(&SPEC_FILES);
    let head = commit(
        &run.repo,
        &[("src/lib.rs", "pub fn v() -> u32 { 2 }\n")],
        "work",
    );
    let dest = run.tmp.path().join("snapshot");
    let snapshot =
        materialize_blind_snapshot_with_base(&run.repo, Some(&run.base_sha), &head, &dest)
            .expect("materialize blind snapshot");
    let mut c = Checks::default();

    c.check(
        !snapshot.root.join(".swarm").exists(),
        "the blind snapshot must not contain `.swarm/`",
    );
    c.check(
        snapshot.root.join(".swarm.toml").is_file(),
        "the blind snapshot keeps `.swarm.toml`",
    );
    let in_snapshot = load_or_detect_project_config(&snapshot.root)
        .map(|cfg| cfg.project.authoritative_specs)
        .unwrap_or_default();
    c.check(
        in_snapshot == SPEC_PATHS,
        format!("`.swarm.toml` in the snapshot lists the same specs, got {in_snapshot:?}"),
    );
    for path in SPEC_PATHS {
        c.check(
            snapshot.root.join(path).is_file(),
            format!("the listed spec `{path}` exists in the snapshot"),
        );
    }

    // A blind member works out of that snapshot and is told exactly those paths.
    for name in [J1, "spec-council-1"] {
        let prompt = build_member_system_prompt(&run.broker, &member(name), RoleId::Reviewer);
        check_lists_spec_paths(&mut c, &prompt, &format!("blind `{name}`"));
    }
    c.finish();
}

// ---------------------------------------------------------------------------------------------
// B2: curated repository context and the blind wake-up
// ---------------------------------------------------------------------------------------------

const NOTES: &str =
    "ADVISOR-NOTES-MARKER-4419 first line\nSecond line: exports go through `ledger::export`.\n";

const SWARM_TOML_WITH_BOUNDARIES: &str = r#"[project]
name = "ledger"

[boundaries]
forbidden_edges = [["corelayer", "adapterlayer"]]
forbidden_core_imports = ["tokio"]

[[boundaries.layers]]
name = "corelayer"
paths = ["src/core/**"]
pure = true

[[boundaries.layers]]
name = "adapterlayer"
paths = ["src/adapters/**"]

[boundaries.forbidden_manifest_deps]
corelayer = ["reqwest"]
"#;

/// A run whose repository has project notes and `[boundaries]`, with a launch plan and a
/// disabled Jev recorded in `run.db`.
fn context_run() -> Run {
    let run = Run::open(&[
        (".swarm.toml", SWARM_TOML_WITH_BOUNDARIES),
        (".swarm/advisor.md", NOTES),
    ]);
    run.broker.set_goal(GOAL).expect("set goal");
    let plan = resolve_launch_plan(
        &LaunchOverrides {
            proof_tier: Some(ProofTier::Formal),
            workflow_mode: Some(WorkflowMode::Standard),
            council: Some(true),
            ..LaunchOverrides::default()
        },
        &DeterministicDiffTriggers::default(),
        None,
        &JevPolicy::default(),
    );
    run.broker.set_jev_launch_plan(&plan).expect("record plan");
    run.broker.set_jev_disabled(true).expect("jev disabled");
    run
}

/// Checks that `text` carries the whole curated context of [`context_run`].
fn check_has_repo_context(c: &mut Checks, run: &Run, text: &str, what: &str) {
    c.has(
        text,
        NOTES.trim_end(),
        &format!("{what}: project notes inline"),
    );
    c.check(
        !text.to_lowercase().contains("truncated"),
        format!("{what}: notes that fit carry no truncation notice:\n{text}"),
    );
    c.has(text, "[boundaries]", &format!("{what}: boundaries summary"));
    c.line_has(
        text,
        &["corelayer", "src/core/**", "pure"],
        &format!("{what}: the pure layer with its paths"),
    );
    c.line_has(
        text,
        &["adapterlayer", "src/adapters/**"],
        &format!("{what}: the adapter layer with its paths"),
    );
    c.line_has(
        text,
        &["corelayer -> adapterlayer"],
        &format!("{what}: the forbidden edge"),
    );
    c.line_has(text, &["tokio"], &format!("{what}: forbidden core import"));
    c.line_has(
        text,
        &["reqwest"],
        &format!("{what}: forbidden manifest dependency"),
    );
    let plan = run
        .broker
        .get_jev_launch_plan()
        .expect("read plan")
        .expect("plan recorded");
    let gate = serde_json::to_value(plan.review_gate).expect("gate json");
    c.line_has(
        text,
        &["review_gate", gate.as_str().unwrap_or("?")],
        &format!("{what}: launch plan review gate"),
    );
    c.line_has(
        text,
        &["proof_tier", plan.proof_tier.as_str()],
        &format!("{what}: launch plan proof tier"),
    );
    c.line_has(
        text,
        &["workflow_mode", plan.workflow_mode.as_str()],
        &format!("{what}: launch plan workflow mode"),
    );
    c.line_has(
        text,
        &["jev", "disabled"],
        &format!("{what}: Jev status as run.db records it"),
    );
}

/// Checks that `text` carries none of the curated context of [`context_run`].
fn check_lacks_repo_context(c: &mut Checks, text: &str, what: &str) {
    c.lacks(text, NOTES_MARKER, what);
    c.lacks(text, "ledger::export", what);
    c.lacks(text, "[boundaries]", what);
    c.lacks(text, "corelayer", what);
    c.lacks(text, "review_gate", what);
}

#[test]
fn b2_coordinator_kickoff_inlines_notes_boundaries_and_the_launch_plan() {
    let run = context_run();
    let mut c = Checks::default();

    let kickoff = coordinator_kickoff_prompt(&run.broker, WorkflowMode::Standard, GOAL);
    c.has(
        &kickoff,
        &compose_coordinator_kickoff_prompt(WorkflowMode::Standard, GOAL),
        "the kickoff keeps the mode, the owner's request and the allowed roles",
    );
    check_has_repo_context(&mut c, &run, &kickoff, "coordinator kickoff");

    // A fallback receipt is reported as a fallback.
    let fallback = context_run();
    fallback
        .broker
        .set_jev_disabled(false)
        .expect("jev enabled");
    fallback
        .broker
        .append_jev_receipt(&JevDecisionReceipt {
            id: "jev_fallback_b2".to_owned(),
            model: "typesafe/jev-1.14".to_owned(),
            phase: JevPhase::Launch,
            answers: BTreeMap::new(),
            latency_ms: 1,
            cost_usd: 0.0,
            fallback_used: true,
            fallback_reason: Some("OPENROUTER_API_KEY not configured".to_owned()),
        })
        .expect("append receipt");
    let kickoff = coordinator_kickoff_prompt(&fallback.broker, WorkflowMode::Standard, GOAL);
    c.line_has(
        &kickoff,
        &["jev", "fallback"],
        "coordinator kickoff: a Jev fallback is reported",
    );

    // A repository with nothing to say adds nothing.
    let bare = Run::open(&[]);
    c.check(
        coordinator_kickoff_prompt(&bare.broker, WorkflowMode::QuickFix, GOAL)
            == compose_coordinator_kickoff_prompt(WorkflowMode::QuickFix, GOAL),
        "with no notes, boundaries or launch plan the kickoff is the plain kickoff",
    );
    c.finish();
}

#[test]
fn b2_project_notes_are_cut_to_4kb_on_a_line_boundary_with_a_notice() {
    let mut c = Checks::default();
    c.check(
        ADVISOR_CONTEXT_MAX_BYTES == 4096,
        "the cap on inlined project notes is 4096 bytes",
    );

    // Multi-byte text throughout, so a cut by bytes alone would split a character.
    let mut lines = vec!["NOTES-HEAD-MARKER-1108 début".to_owned()];
    for i in 0..400 {
        lines.push(format!(
            "- note {i:04}: règle n° {i} — 日本語 {}",
            "x".repeat(20)
        ));
    }
    lines.push("NOTES-TAIL-MARKER-9920".to_owned());
    let notes = format!("{}\n", lines.join("\n"));
    assert!(
        notes.len() > 3 * ADVISOR_CONTEXT_MAX_BYTES,
        "fixture is well over the cap"
    );

    // The longest run of whole lines that fits in the cap, and the first line that does not.
    let mut kept = String::new();
    let mut first_dropped = "";
    for line in notes.split_inclusive('\n') {
        if kept.len() + line.len() > ADVISOR_CONTEXT_MAX_BYTES {
            first_dropped = line.trim_end();
            break;
        }
        kept.push_str(line);
    }
    assert!(
        kept.len() > 3000 && !first_dropped.is_empty(),
        "fixture cut point"
    );

    let long = Run::open(&[(".swarm/advisor.md", notes.as_str())]);
    let kickoff = coordinator_kickoff_prompt(&long.broker, WorkflowMode::Standard, GOAL);
    c.has(
        &kickoff,
        kept.trim_end(),
        "notes over the cap: every whole line that fits is inlined",
    );
    c.lacks(
        &kickoff,
        first_dropped,
        "notes over the cap: the first line that does not fit",
    );
    c.lacks(&kickoff, "NOTES-TAIL-MARKER-9920", "notes over the cap");
    c.line_has(
        &kickoff,
        &["truncated", ".swarm/advisor.md"],
        "notes over the cap: a notice names the file and says it was truncated",
    );

    // Notes that fit exactly are inlined whole, with no notice.
    let fits = Run::open(&[(".swarm/advisor.md", kept.as_str())]);
    let kickoff = coordinator_kickoff_prompt(&fits.broker, WorkflowMode::Standard, GOAL);
    c.has(
        &kickoff,
        kept.trim_end(),
        "notes within the cap are inlined whole",
    );
    c.check(
        !kickoff.to_lowercase().contains("truncated"),
        format!("notes within the cap carry no truncation notice:\n{kickoff}"),
    );
    c.finish();
}

#[test]
fn b2_spec_author_gets_the_context_builders_and_blind_members_do_not() {
    let run = context_run();
    run.add("sam-spec", RoleId::SpecAuthor, WorkspaceMode::Inherit);
    run.add("bob-builder", RoleId::Builder, WorkspaceMode::Share);
    run.add_parked("pam-spec", RoleId::SpecAuthor);
    run.add_parked(J2, RoleId::Reviewer);
    run.add_parked("spec-council-2", RoleId::Reviewer);
    let mut c = Checks::default();

    // A spec author, launched with its first turn or woken from parked.
    let msg = worker_first_message(&run.broker, &run.added("sam-spec", RoleId::SpecAuthor));
    c.has(&msg, GOAL, "spec author first message");
    c.has(&msg, "ASSIGNMENT-FOR-sam-spec", "spec author first message");
    check_has_repo_context(&mut c, &run, &msg, "spec author first message");
    let msg =
        prepend_parked_brief_if_any(&run.broker, &member("pam-spec"), "WAKE-DELTA".to_owned());
    c.has(
        &msg,
        "ASSIGNMENT-FOR-pam-spec",
        "parked spec author first wake-up",
    );
    c.has(&msg, "WAKE-DELTA", "parked spec author first wake-up");
    check_has_repo_context(&mut c, &run, &msg, "parked spec author first wake-up");

    // A builder keeps the path to the notes and gets no dump.
    let msg = worker_first_message(&run.broker, &run.added("bob-builder", RoleId::Builder));
    c.has(&msg, GOAL, "builder first message");
    c.has(
        &msg,
        "advisor.md",
        "builder first message keeps the notes path",
    );
    check_lacks_repo_context(&mut c, &msg, "builder first message");

    // A blind council member gets its assignment only, on both paths.
    for name in [J1, "council-judge-r2-1", "spec-council-1"] {
        let msg = worker_first_message(&run.broker, &run.added(name, RoleId::Reviewer));
        let what = format!("first message of blind `{name}`");
        c.has(&msg, &format!("ASSIGNMENT-FOR-{name}"), &what);
        c.lacks(&msg, "advisor.md", &what);
        check_lacks_repo_context(&mut c, &msg, &what);
    }
    for name in [J2, "spec-council-2"] {
        let msg = prepend_parked_brief_if_any(&run.broker, &member(name), "WAKE-DELTA".to_owned());
        let what = format!("first wake-up of parked blind `{name}`");
        c.has(&msg, &format!("ASSIGNMENT-FOR-{name}"), &what);
        c.lacks(&msg, "advisor.md", &what);
        check_lacks_repo_context(&mut c, &msg, &what);
    }
    c.finish();
}

#[test]
fn b2_wakeup_points_blind_members_at_council_submit() {
    let run = Run::open(&[]);
    let post = run
        .broker
        .post_message(
            &run.coord,
            Some("main"),
            "@council-judge-1 APPEAL-BULLETS-MARKER-5521 are ready",
        )
        .expect("post");
    let posts = [post];
    let mut c = Checks::default();

    for name in [
        J1,
        "council-judge-r2-1",
        "council-judge-r3-2",
        "spec-council-1",
    ] {
        let msg = format_wakeup_delta_for_member(&member(name), &posts);
        let what = format!("wake-up of blind `{name}`");
        c.has(&msg, "APPEAL-BULLETS-MARKER-5521", &what);
        c.has(&msg, "council_submit", &what);
        c.lacks(&msg, "post_message", &what);
        c.check(
            msg.to_lowercase().contains("end your turn"),
            format!("{what}: must tell the member to end its turn:\n{msg}"),
        );
    }

    for name in [
        "rita-reviewer",
        "bob-builder",
        "coordinator",
        "council-watcher",
    ] {
        let msg = format_wakeup_delta_for_member(&member(name), &posts);
        let what = format!("wake-up of `{name}`");
        c.has(&msg, "New swarm board posts addressing you:", &what);
        c.has(&msg, "APPEAL-BULLETS-MARKER-5521", &what);
        c.has(
            &msg,
            "Act on these posts, post your response via `post_message`, and end your turn to park.",
            &what,
        );
        c.lacks(&msg, "council_submit", &what);
    }
    c.finish();
}

// ---------------------------------------------------------------------------------------------
// B3: the `t=spec` Jev receipt in `pdd`
// ---------------------------------------------------------------------------------------------

fn spec_receipt(id: &str, phase: JevPhase) -> JevDecisionReceipt {
    JevDecisionReceipt {
        id: id.to_owned(),
        model: "typesafe/jev-1.14".to_owned(),
        phase,
        answers: BTreeMap::new(),
        latency_ms: 7,
        cost_usd: 0.0,
        fallback_used: true,
        fallback_reason: Some("OPENROUTER_API_KEY not configured".to_owned()),
    }
}

fn submit_spec_args(spec_id: &str) -> Value {
    json!({
        "action": "submit_spec",
        "spec_id": spec_id,
        "invariants": ["INV-1: the export is lossless"],
        "locked_paths": ["tests/export_spec.txt"],
        "tier": "standard",
        "test_command": "false",
    })
}

#[tokio::test(flavor = "multi_thread")]
async fn b3_submit_spec_returns_the_specs_jev_receipt() {
    // A hub home makes spec submission classify the spec; the 1 ms limit keeps it off the
    // network, so the receipt recorded is the classifier's fallback.
    let tmp = TempDir::new().expect("tempdir");
    let repo = tmp.path().join("repo");
    init_repo(
        &repo,
        &[(
            ".swarm.toml",
            "[project]\nname = \"ledger\"\n\n[jev]\ntimeout_ms = 1\n",
        )],
    );
    let hub = crate::with_saved_models(tmp.path().join("hub"));
    let (broker, _coord_token) =
        SwarmBroker::open_for_hub(repo, tmp.path().join("run"), &hub).expect("open broker");
    broker
        .set_workflow_mode(WorkflowMode::Standard)
        .expect("standard mode");
    broker
        .set_proof_tier(ProofTier::Standard)
        .expect("standard tier");
    broker
        .set_inherit_workspace_consent(true)
        .expect("inherit consent");
    broker
        .add_worker(
            &MemberName::coordinator(),
            worker("sam-spec", RoleId::SpecAuthor, WorkspaceMode::Inherit),
        )
        .expect("add spec author");
    let broker = Arc::new(broker);
    let router = build_mcp_router(Arc::clone(&broker));
    let token = broker
        .list_members_with_tokens()
        .expect("tokens")
        .into_iter()
        .find(|(m, _)| m.name.as_str() == "sam-spec")
        .map(|(_, t)| t)
        .expect("spec author token");
    let latest_spec_receipt = || {
        broker
            .get_jev_receipts()
            .expect("receipts")
            .into_iter()
            .rev()
            .find(|r| r.phase == JevPhase::Spec)
    };
    let mut c = Checks::default();

    let resp = call(&router, &token, "pdd", submit_spec_args("s-export")).await;
    assert!(!is_error(&resp), "submit_spec failed: {}", tool_text(&resp));
    let body = tool_json(&resp);
    let first = latest_spec_receipt()
        .expect("fixture: submitting a standard spec records a t=spec receipt (is SWARM_JEV off?)");
    c.check(
        body["spec_id"] == "s-export" && body["test_command"] == "false" && !absent(&body, "tier"),
        format!("submit_spec keeps the spec's fields at the top level: {body}"),
    );
    c.check(
        body["jev_receipt"]["id"] == first.id.as_str(),
        format!(
            "submit_spec returns the recorded receipt `{}` as `jev_receipt`: {body}",
            first.id
        ),
    );
    c.check(
        body["jev_receipt"]["phase"] == "spec" && body["jev_receipt"]["spec_id"] == "s-export",
        format!("`jev_receipt` carries phase `spec` and the spec id: {body}"),
    );
    c.check(
        body["jev_receipt"]["fallback_used"].is_boolean(),
        format!("`jev_receipt` carries the receipt's own fields: {body}"),
    );

    // Revising the spec classifies it again; the newest receipt is returned.
    let resp = call(&router, &token, "pdd", submit_spec_args("s-export")).await;
    let body = tool_json(&resp);
    let second = latest_spec_receipt().expect("second receipt");
    assert_ne!(
        first.id, second.id,
        "fixture: a revision records a new receipt"
    );
    c.check(
        body["jev_receipt"]["id"] == second.id.as_str(),
        format!(
            "a revised spec returns its newest receipt `{}`: {body}",
            second.id
        ),
    );

    // Another spec gets its own.
    let resp = call(&router, &token, "pdd", submit_spec_args("s-import")).await;
    let body = tool_json(&resp);
    let third = latest_spec_receipt().expect("third receipt");
    c.check(
        body["jev_receipt"]["id"] == third.id.as_str()
            && body["jev_receipt"]["spec_id"] == "s-import",
        format!("each spec returns its own receipt: {body}"),
    );
    c.check(
        broker
            .jev_spec_receipt("s-export")
            .expect("lookup")
            .is_some_and(|r| r.receipt.id == second.id),
        "the broker returns the newest receipt of `s-export` by spec id",
    );

    // With Jev off nothing is classified and nothing is returned.
    broker.set_jev_disabled(true).expect("jev off");
    let resp = call(&router, &token, "pdd", submit_spec_args("s-quiet")).await;
    let body = tool_json(&resp);
    c.check(
        body["spec_id"] == "s-quiet" && absent(&body, "jev_receipt"),
        format!("with Jev off submit_spec returns no `jev_receipt`: {body}"),
    );
    c.finish();
}

#[tokio::test]
async fn b3_pdd_status_lists_every_spec_receipt() {
    let run = Run::open(&[]);
    let router = build_mcp_router(Arc::clone(&run.broker));
    let mut c = Checks::default();

    let before = tool_json(
        &call(
            &router,
            &run.coord_token,
            "pdd",
            json!({ "action": "status" }),
        )
        .await,
    );
    c.check(
        before["specs"].is_array(),
        format!("pdd status still returns `specs`: {before}"),
    );
    c.check(
        before["jev_spec_receipts"] == json!([]),
        format!("pdd status returns an empty `jev_spec_receipts` when none is recorded: {before}"),
    );

    run.broker
        .append_jev_receipt(&spec_receipt("jev_launch", JevPhase::Launch))
        .expect("launch receipt");
    // Recorded the way a run stored a spec receipt before specs and receipts were linked.
    run.broker
        .append_jev_receipt(&spec_receipt("jev_legacy", JevPhase::Spec))
        .expect("legacy spec receipt");
    for (spec_id, receipt_id) in [("s-a", "jev_a1"), ("s-b", "jev_b1"), ("s-a", "jev_a2")] {
        run.broker
            .record_jev_spec_receipt(spec_id, &spec_receipt(receipt_id, JevPhase::Spec))
            .expect("spec receipt");
    }

    let status = tool_json(
        &call(
            &router,
            &run.coord_token,
            "pdd",
            json!({ "action": "status" }),
        )
        .await,
    );
    let listed = status["jev_spec_receipts"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let ids: Vec<&str> = listed.iter().filter_map(|r| r["id"].as_str()).collect();
    c.check(
        ids == ["jev_legacy", "jev_a1", "jev_b1", "jev_a2"],
        format!(
            "`jev_spec_receipts` lists every t=spec receipt, oldest first, and no other: {status}"
        ),
    );
    let spec_ids: Vec<Option<&str>> = listed.iter().map(|r| r["spec_id"].as_str()).collect();
    c.check(
        spec_ids == [None, Some("s-a"), Some("s-b"), Some("s-a")],
        format!("each listed receipt names its spec; an unlinked one names none: {status}"),
    );
    c.check(
        !listed.is_empty()
            && listed
                .iter()
                .all(|r| r["phase"] == "spec" && r["fallback_used"].is_boolean()),
        format!("each listed receipt carries the receipt's own fields: {status}"),
    );
    c.check(
        run.broker
            .jev_spec_receipt("s-a")
            .expect("lookup")
            .is_some_and(|r| r.receipt.id == "jev_a2"),
        "the broker returns the newest receipt of `s-a`",
    );
    c.check(
        run.broker
            .jev_spec_receipt("s-none")
            .expect("lookup")
            .is_none(),
        "a spec with no receipt has none",
    );

    let (reopened, _) = SwarmBroker::open_with_models_config(
        run.repo.clone(),
        run.tmp.path().join("run"),
        ModelsConfig::default(),
    )
    .expect("reopen broker");
    let persisted = reopened
        .jev_spec_receipts()
        .expect("reopened spec receipts");
    let persisted_ids: Vec<&str> = persisted.iter().map(|r| r.receipt.id.as_str()).collect();
    let persisted_specs: Vec<Option<&str>> =
        persisted.iter().map(|r| r.spec_id.as_deref()).collect();
    c.check(
        persisted_ids == ["jev_legacy", "jev_a1", "jev_b1", "jev_a2"]
            && persisted_specs == [None, Some("s-a"), Some("s-b"), Some("s-a")],
        format!(
            "reopened broker must preserve linked t=spec receipts in run.db: ids={persisted_ids:?}, specs={persisted_specs:?}"
        ),
    );
    let summary_ids: Vec<String> = reopened
        .jev_status_summary()
        .expect("reopened jev summary")
        .map(|s| s.receipts.into_iter().map(|r| r.id).collect())
        .unwrap_or_default();
    c.check(
        summary_ids == ["jev_launch", "jev_legacy", "jev_a1", "jev_b1", "jev_a2"],
        format!(
            "reopened jev_status_summary() must keep all 5 receipts across run.db reopen: {summary_ids:?}"
        ),
    );
    c.finish();
}

// ---------------------------------------------------------------------------------------------
// B4: a spec author's default workspace
// ---------------------------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn b4_spec_author_gets_its_own_worktree_unless_inherit_is_asked_for() {
    let run = Run::open(&[]);
    let router = build_mcp_router(Arc::clone(&run.broker));
    let root = fs::canonicalize(&run.repo).expect("canonical repo");
    let mut c = Checks::default();

    for (name, role, workspace, want) in [
        ("sam-spec", "spec-author", None, WorkspaceMode::Share),
        (
            "sal-spec",
            "spec-author",
            Some(Value::Null),
            WorkspaceMode::Share,
        ),
        (
            "sid-spec",
            "spec-author",
            Some(json!("inherit")),
            WorkspaceMode::Inherit,
        ),
        (
            "sue-spec",
            "spec-author",
            Some(json!("share")),
            WorkspaceMode::Share,
        ),
        ("rita-reviewer", "reviewer", None, WorkspaceMode::Inherit),
    ] {
        let mut args = json!({ "action": "add", "name": name, "role": role, "brief": "write it" });
        if let Some(value) = &workspace {
            args["workspace"] = value.clone();
        }
        let asked = workspace.map_or_else(|| "omitted".to_owned(), |v| v.to_string());
        let resp = call(&router, &run.coord_token, "swarm", args).await;
        if is_error(&resp) {
            c.check(
                false,
                format!(
                    "adding `{name}` ({role}, workspace {asked}) failed: {}",
                    tool_text(&resp)
                ),
            );
            continue;
        }
        let record = run
            .broker
            .list_members()
            .expect("members")
            .into_iter()
            .find(|m| m.name.as_str() == name);
        let Some(record) = record else {
            c.check(false, format!("`{name}` was not added"));
            continue;
        };
        c.check(
            record.workspace_mode == want,
            format!(
                "`{name}` ({role}, workspace {asked}) must get {want:?}, got {:?}",
                record.workspace_mode
            ),
        );
        let path = fs::canonicalize(&record.workspace_path).unwrap_or_default();
        c.check(
            (path == root) == (want == WorkspaceMode::Inherit),
            format!(
                "`{name}` ({role}, workspace {asked}) must work in {}, got {}",
                if want == WorkspaceMode::Inherit {
                    "the repository root"
                } else {
                    "its own worktree"
                },
                record.workspace_path
            ),
        );
    }
    c.finish();
}

// ---------------------------------------------------------------------------------------------
// B5: the lock gate
// ---------------------------------------------------------------------------------------------

const PYTEST_NO_TESTS: &str = "============================= test session starts ==============================\ncollected 0 items\n\n============================ no tests ran in 0.01s =============================";
const PYTEST_USAGE: &str = "ERROR: usage: pytest [options] [file_or_dir] [file_or_dir] [...]\npytest: error: unrecognized arguments: --nope";
const PYTEST_COLLECTION: &str = "============================= test session starts ==============================\ncollected 0 items / 1 error\n\n==================================== ERRORS ====================================\n_____________________ ERROR collecting tests/test_export.py ____________________\nImportError while importing test module 'tests/test_export.py'.\nE   ModuleNotFoundError: No module named 'ledger'\n!!!!!!!!!!!!!!!!!!!! Interrupted: 1 error during collection !!!!!!!!!!!!!!!!!!!!";
const PYTEST_RED: &str = "============================= test session starts ==============================\ncollected 3 items\n\ntests/test_export.py F..                                                 [100%]\n\n=========================== 1 failed, 2 passed in 0.12s ===========================";

#[test]
fn b5_a_run_that_executed_no_test_could_not_run() {
    let mut c = Checks::default();

    let not_runnable: [(&str, i32, &str); 14] = [
        (
            "Rust compile error",
            101,
            "error[E0425]: cannot find function `export` in this scope\n --> tests/export_spec.rs:4:5",
        ),
        (
            "Rust crate that does not compile",
            101,
            "error: could not compile `ledger` (test \"export_spec\") due to 2 previous errors",
        ),
        (
            "Python syntax error",
            1,
            "  File \"tests/test_export.py\", line 3\n    def test_export(:\n                    ^\nSyntaxError: invalid syntax",
        ),
        (
            "Python indentation error",
            1,
            "IndentationError: unexpected indent",
        ),
        (
            "Python missing module",
            1,
            "ModuleNotFoundError: No module named 'ledger'",
        ),
        (
            "Python import error",
            1,
            "ImportError: cannot import name 'export' from 'ledger'",
        ),
        (
            "JavaScript syntax error",
            1,
            "SyntaxError: Unexpected token '}'\n    at wrapSafe (node:internal/modules/cjs/loader:1281:20)",
        ),
        (
            "JavaScript missing module",
            1,
            "Error: Cannot find module './export' from 'src/export.test.ts'",
        ),
        (
            "Vitest with no test file",
            1,
            "No test files found, exiting with code 1",
        ),
        (
            "Jest with no test",
            1,
            "No tests found, exiting with code 1",
        ),
        (
            "Rust run that executed nothing",
            1,
            "running 0 tests\n\ntest result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 4 filtered out; finished in 0.00s",
        ),
        ("pytest with no test collected", 5, PYTEST_NO_TESTS),
        ("pytest usage error", 4, PYTEST_USAGE),
        ("pytest collection error", 2, PYTEST_COLLECTION),
    ];
    for (what, code, output) in not_runnable {
        match classify_command_outcome(Some(code), output) {
            SpecCommandOutcome::CommandNotRunnable { code: got, reason } => c.check(
                got == Some(code) && !reason.trim().is_empty(),
                format!("{what}: CommandNotRunnable keeps exit {code} and gives a reason, got ({got:?}, {reason:?})"),
            ),
            other => c.check(
                false,
                format!("{what} (exit {code}) must be CommandNotRunnable, got {other:?}:\n{output}"),
            ),
        }
    }

    // A run in which tests ran and failed is a failing test, whatever its output mentions.
    let multi_target = "running 0 tests\n\ntest result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s\n\nrunning 3 tests\ntest export_is_lossless ... FAILED\n\ntest result: FAILED. 1 passed; 2 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.02s";
    let parser_test = "---- rejects_bad_input stdout ----\nassertion failed: expected `SyntaxError: unexpected token`, got `Ok`\n\ntest result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s";
    let pytest_import_in_test = "collected 3 items\n\n    def test_plugin():\n>       load_plugin('missing')\nE       ImportError: plugin 'missing' is not installed\n=========================== 1 failed, 2 passed in 0.12s ===========================";
    let jest_module_in_test = "  ● loader › reports a missing module\n    Cannot find module './nope' from 'loader.ts'\n\nTests:       1 failed, 2 passed, 3 total";
    let failed: [(&str, Option<i32>, &str); 12] = [
        ("plain failure", Some(1), ""),
        (
            "assertion failure",
            Some(101),
            "assertion `left == right` failed",
        ),
        ("pytest with failing tests", Some(1), PYTEST_RED),
        ("exit 2 with no pytest output", Some(2), "export differs"),
        ("exit 4 with no pytest output", Some(4), ""),
        ("exit 5 with no pytest output", Some(5), "5 rows differ"),
        ("cargo test over two targets", Some(101), multi_target),
        ("failing test of a parser", Some(101), parser_test),
        (
            "failing pytest test that imports",
            Some(1),
            pytest_import_in_test,
        ),
        (
            "failing Jest test about a module",
            Some(1),
            jest_module_in_test,
        ),
        ("killed by a signal", None, "error[E0425]: cut short"),
        ("killed by a signal, no output", None, ""),
    ];
    for (what, code, output) in failed {
        let got = classify_command_outcome(code, output);
        c.check(
            got == SpecCommandOutcome::TestFailed,
            format!("{what} ({code:?}) must stay TestFailed, got {got:?}:\n{output}"),
        );
    }

    // Exit 0 passed, whatever was printed.
    for output in [
        "",
        "running 0 tests",
        "collected 0 items",
        "error[E0425]: quoted in a log",
    ] {
        let got = classify_command_outcome(Some(0), output);
        c.check(
            got == SpecCommandOutcome::Passed,
            format!("exit 0 must stay Passed, got {got:?}:\n{output}"),
        );
    }
    c.finish();
}

fn summary(passed: u32, failed: u32, ignored: u32, framework: &str) -> SpecTestSummary {
    SpecTestSummary {
        passed,
        failed,
        ignored,
        framework: framework.to_owned(),
    }
}

#[test]
fn b5_test_summary_is_read_from_each_runners_output() {
    let mut c = Checks::default();

    let cases: [(&str, &str, SpecTestSummary); 13] = [
        (
            "Rust, failing",
            "running 6 tests\ntest a ... ok\n\ntest result: FAILED. 3 passed; 2 failed; 1 ignored; 0 measured; 0 filtered out; finished in 0.10s",
            summary(3, 2, 1, "rust"),
        ),
        (
            "Rust, passing",
            "test result: ok. 5 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.10s",
            summary(5, 0, 0, "rust"),
        ),
        (
            "Rust, summed over targets",
            "test result: ok. 2 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s\n\nrunning 6 tests\ntest result: FAILED. 1 passed; 2 failed; 3 ignored; 0 measured; 0 filtered out; finished in 0.02s",
            summary(3, 2, 3, "rust"),
        ),
        (
            "nextest, failing",
            "------------\n     Summary [   0.512s] 6 tests run: 3 passed, 2 failed, 1 skipped\n        FAIL [   0.004s] ledger::it export_is_lossless",
            summary(3, 2, 1, "nextest"),
        ),
        (
            "nextest, passing",
            "     Summary [   0.101s] 4 tests run: 4 passed, 0 skipped",
            summary(4, 0, 0, "nextest"),
        ),
        (
            "pytest, mixed",
            "=========== 2 failed, 3 passed, 1 skipped in 0.12s ===========",
            summary(3, 2, 1, "pytest"),
        ),
        (
            "pytest, passing",
            "============================== 4 passed in 0.03s ===============================",
            summary(4, 0, 0, "pytest"),
        ),
        (
            "pytest, failing only",
            "============================== 2 failed in 0.03s ===============================",
            summary(0, 2, 0, "pytest"),
        ),
        (
            "Jest, mixed",
            "Test Suites: 1 failed, 1 passed, 2 total\nTests:       2 failed, 1 skipped, 3 passed, 6 total\nSnapshots:   0 total",
            summary(3, 2, 1, "jest"),
        ),
        (
            "Jest, passing",
            "Test Suites: 1 passed, 1 total\nTests:       3 passed, 3 total",
            summary(3, 0, 0, "jest"),
        ),
        (
            "Vitest, failing",
            " Test Files  1 failed (1)\n      Tests  2 failed | 3 passed (5)\n   Start at  10:00:00",
            summary(3, 2, 0, "vitest"),
        ),
        (
            "Swift, the last line is the total",
            "Executed 3 tests, with 1 failure (0 unexpected) in 0.002 (0.003) seconds\nExecuted 5 tests, with 2 failures (0 unexpected) in 0.012 (0.014) seconds",
            summary(3, 2, 0, "swift"),
        ),
        (
            "Swift, one test",
            "Executed 1 test, with 0 failures (0 unexpected) in 0.001 (0.002) seconds",
            summary(1, 0, 0, "swift"),
        ),
    ];
    for (what, output, want) in cases {
        let got = parse_spec_test_summary(output);
        c.check(
            got.as_ref() == Some(&want),
            format!("{what}: expected {want:?}, got {got:?} from:\n{output}"),
        );
    }

    for output in [
        "",
        "assertion failed: export is lossless",
        "error[E0425]: cannot find function `export` in this scope",
        "============================ no tests ran in 0.01s =============================",
    ] {
        let got = parse_spec_test_summary(output);
        c.check(
            got.is_none(),
            format!("output with no summary line gives no summary, got {got:?} from:\n{output}"),
        );
    }

    let wire = serde_json::to_value(summary(3, 2, 1, "rust")).expect("summary json");
    c.check(
        wire == json!({ "passed": 3, "failed": 2, "ignored": 1, "framework": "rust" }),
        format!("a summary serializes as its four fields: {wire}"),
    );
    c.finish();
}

/// A shell command that prints `lines` and exits with `code`.
fn prints_then_exits(lines: &[&str], code: i32) -> String {
    let quoted: Vec<String> = lines.iter().map(|l| format!("'{l}'")).collect();
    format!("printf '%s\\n' {}; exit {code}", quoted.join(" "))
}

#[tokio::test(flavor = "multi_thread")]
async fn b5_lock_spec_refuses_a_run_with_no_test_and_returns_the_failing_counts() {
    let run = Run::open(&[]);
    run.add("sam-spec", RoleId::SpecAuthor, WorkspaceMode::Inherit);
    run.add("rita-reviewer", RoleId::Reviewer, WorkspaceMode::Inherit);
    let router = build_mcp_router(Arc::clone(&run.broker));
    let head = run.head();
    let mut c = Checks::default();
    let locked_commit = |id: &str| {
        run.broker
            .list_pdd_specs()
            .expect("specs")
            .into_iter()
            .find(|s| s.spec_id == id)
            .and_then(|s| s.locked_commit)
    };

    for (id, command) in [
        (
            "s-compile-error",
            prints_then_exits(
                &[
                    "error[E0425]: cannot find function export in this scope",
                    "error: could not compile ledger (test export_spec) due to 1 previous error",
                ],
                101,
            ),
        ),
        (
            "s-zero-tests",
            prints_then_exits(
                &[
                    "running 0 tests",
                    "test result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 4 filtered out",
                ],
                1,
            ),
        ),
        (
            "s-pytest-none",
            prints_then_exits(
                &[
                    "===== test session starts =====",
                    "collected 0 items",
                    "===== no tests ran in 0.01s =====",
                ],
                5,
            ),
        ),
        (
            "s-missing-module",
            prints_then_exits(&["ModuleNotFoundError: No module named ledger"], 1),
        ),
        (
            "s-jest-none",
            prints_then_exits(&["No tests found, exiting with code 1"], 1),
        ),
    ] {
        run.approved_spec("sam-spec", "rita-reviewer", id, &command);
        let resp = call(
            &router,
            &run.coord_token,
            "pdd",
            json!({ "action": "lock_spec", "spec_id": id, "commit_sha": head }),
        )
        .await;
        c.check(
            is_error(&resp) && tool_text(&resp).to_lowercase().contains("could not run"),
            format!(
                "`{id}`: a run that executed no test must be refused as \"could not run\", got: {}",
                tool_text(&resp)
            ),
        );
        c.check(
            locked_commit(id).is_none(),
            format!("`{id}` must stay unlocked"),
        );
    }

    // Tests that ran and failed lock the spec, and the counts come back.
    let cases: [(&str, String, Option<Value>); 3] = [
        (
            "s-red",
            prints_then_exits(
                &[
                    "running 6 tests",
                    "test result: FAILED. 3 passed; 2 failed; 1 ignored; 0 measured; 0 filtered out",
                ],
                101,
            ),
            Some(json!({ "passed": 3, "failed": 2, "ignored": 1, "framework": "rust" })),
        ),
        (
            "s-parser-red",
            prints_then_exits(
                &[
                    "assertion failed: expected SyntaxError: unexpected token",
                    "test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out",
                ],
                101,
            ),
            Some(json!({ "passed": 0, "failed": 1, "ignored": 0, "framework": "rust" })),
        ),
        (
            "s-plain-red",
            prints_then_exits(&["assertion failed: the export is lossless"], 1),
            None,
        ),
    ];
    for (id, command, want_summary) in cases {
        run.approved_spec("sam-spec", "rita-reviewer", id, &command);
        let resp = call(
            &router,
            &run.coord_token,
            "pdd",
            json!({ "action": "lock_spec", "spec_id": id, "commit_sha": head }),
        )
        .await;
        if is_error(&resp) {
            c.check(
                false,
                format!(
                    "`{id}`: failing tests must lock the spec, got: {}",
                    tool_text(&resp)
                ),
            );
            continue;
        }
        let body = tool_json(&resp);
        c.check(
            body["spec_id"] == id && body["locked_commit"] == head.as_str(),
            format!("`{id}`: lock_spec keeps the spec's fields at the top level: {body}"),
        );
        match want_summary {
            Some(want) => c.check(
                body["test_summary"] == want,
                format!("`{id}`: lock_spec returns `test_summary` {want}, got: {body}"),
            ),
            None => c.check(
                absent(&body, "test_summary"),
                format!("`{id}`: no summary line, no `test_summary`: {body}"),
            ),
        }
    }
    c.finish();
}

const CORE_LEGACY_RS: &str = "use crate::adapterlayer::io;\n\npub fn legacy() {}\n";
const CORE_OUTLINE_RS: &str = "use crate::adapterlayer::io;\n\npub fn export() {}\n";
const CORE_MANIFEST_CLEAN: &str =
    "[package]\nname = \"core\"\nversion = \"0.1.0\"\n\n[dependencies]\nserde = \"1\"\n";
const CORE_MANIFEST_IMPURE: &str = "[package]\nname = \"core\"\nversion = \"0.1.0\"\n\n[dependencies]\nserde = \"1\"\nreqwest = \"0.12\"\n";
const RED_TEST: &str = "echo 'assertion failed: the export is lossless'; exit 1";

/// A run on a repository whose `[boundaries]` an untouched file already breaks.
fn brownfield_run() -> Run {
    let run = Run::open(&[
        (".swarm.toml", SWARM_TOML_WITH_BOUNDARIES),
        ("src/core/legacy.rs", CORE_LEGACY_RS),
        ("src/core/clean.rs", "pub fn clean() {}\n"),
        ("src/core/Cargo.toml", CORE_MANIFEST_CLEAN),
        ("src/adapters/io.rs", "pub fn read() {}\n"),
    ]);
    run.add("sam-spec", RoleId::SpecAuthor, WorkspaceMode::Share);
    run.add("rita-reviewer", RoleId::Reviewer, WorkspaceMode::Inherit);
    run
}

#[test]
fn b5_lock_spec_checks_boundaries_on_the_files_the_run_touched_only() {
    // The fixture's violations are ones the boundary checks report.
    let boundaries = load_or_detect_project_config(brownfield_run().repo.as_path())
        .expect("config")
        .boundaries;
    let source = |path: &str, content: &str| SourceFile {
        path: path.to_owned(),
        content: content.to_owned(),
    };
    assert!(
        !check_layer_boundaries(&boundaries, &[source("src/core/legacy.rs", CORE_LEGACY_RS)])
            .is_empty()
            && !check_manifest_purity(
                &boundaries,
                &[source("src/core/Cargo.toml", CORE_MANIFEST_IMPURE)]
            )
            .is_empty(),
        "fixture: the layer edge and the manifest dependency are boundary violations"
    );
    let mut c = Checks::default();
    let lock = |run: &Run, id: &str, head: &str| {
        run.broker
            .lock_pdd_spec(&run.coord, id, Some(head.to_owned()))
            .map_err(|e| e.to_string())
    };

    // (a) A violation in a file the run did not touch does not block the lock.
    let run = brownfield_run();
    let head = commit(
        &run.workspace("sam-spec"),
        &[
            ("tests/export_spec.txt", "export is lossless\n"),
            (
                "src/core/clean.rs",
                "pub fn clean() {}\n\npub fn export() {}\n",
            ),
        ],
        "spec and outline",
    );
    run.approved_spec("sam-spec", "rita-reviewer", "s-clean", RED_TEST);
    let locked = lock(&run, "s-clean", &head);
    c.check(
        locked.as_ref().is_ok_and(|s| s.locked_commit.as_deref() == Some(head.as_str())),
        format!(
            "a boundary violation in the untouched `src/core/legacy.rs` must not block the lock, got: {locked:?}"
        ),
    );

    // (b) A violation in a file the spec commit touched does.
    let head = commit(
        &run.workspace("sam-spec"),
        &[("src/core/outline.rs", CORE_OUTLINE_RS)],
        "outline that breaks a layer rule",
    );
    run.approved_spec("sam-spec", "rita-reviewer", "s-edge", RED_TEST);
    match lock(&run, "s-edge", &head) {
        Ok(spec) => c.check(
            false,
            format!(
                "a forbidden layer edge in the touched `src/core/outline.rs` must refuse the lock, but `{}` locked at {:?}",
                spec.spec_id, spec.locked_commit
            ),
        ),
        Err(err) => {
            c.has(&err, "src/core/outline.rs", "refusal names the touched file");
            c.has(&err, "adapterlayer", "refusal names the layer rule broken");
            c.check(
                err.to_lowercase().contains("boundar"),
                format!("refusal says a boundary rule was broken: {err}"),
            );
            c.lacks(&err, "src/core/legacy.rs", "refusal leaves the untouched file out");
        }
    }

    // (c) A forbidden dependency added to a touched manifest does too.
    let run = brownfield_run();
    let head = commit(
        &run.workspace("sam-spec"),
        &[
            ("tests/export_spec.txt", "export is lossless\n"),
            ("src/core/Cargo.toml", CORE_MANIFEST_IMPURE),
        ],
        "spec with an impure manifest",
    );
    run.approved_spec("sam-spec", "rita-reviewer", "s-manifest", RED_TEST);
    match lock(&run, "s-manifest", &head) {
        Ok(spec) => c.check(
            false,
            format!(
                "a forbidden dependency in the touched `src/core/Cargo.toml` must refuse the lock, but `{}` locked at {:?}",
                spec.spec_id, spec.locked_commit
            ),
        ),
        Err(err) => {
            c.has(&err, "src/core/Cargo.toml", "refusal names the touched manifest");
            c.has(&err, "reqwest", "refusal names the forbidden dependency");
            c.lacks(&err, "src/core/legacy.rs", "refusal leaves the untouched file out");
        }
    }
    c.finish();
}

// ---------------------------------------------------------------------------------------------
// B6: jigs scoped to the files changed since `--base`
// ---------------------------------------------------------------------------------------------

/// Stand-in tools on a private `PATH`, each recording its name and arguments, one call per
/// line, so a jig test runs the same with or without the real tools installed.
struct Shims {
    dir: TempDir,
    log: PathBuf,
}

impl Shims {
    fn new(tools: &[&str]) -> Self {
        let dir = TempDir::new().expect("shim dir");
        let bin = dir.path().join("bin");
        fs::create_dir_all(&bin).expect("mkdir bin");
        let shims = Self {
            log: dir.path().join("calls.log"),
            dir,
        };
        for tool in tools {
            shims.add(&bin.join(tool), tool);
        }
        // The jigs ask git what changed; hand them the real one.
        let real_git = std::env::var_os("PATH")
            .map(|paths| std::env::split_paths(&paths).collect::<Vec<_>>())
            .unwrap_or_default()
            .into_iter()
            .map(|p| p.join("git"))
            .find(|p| p.is_file())
            .expect("git on PATH");
        let wrapper = format!("#!/bin/sh\nexec \"{}\" \"$@\"\n", real_git.display());
        Self::write_executable(&bin.join("git"), &wrapper);
        shims
    }

    fn write_executable(path: &Path, body: &str) {
        write_f(path, body);
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).expect("chmod");
    }

    /// Installs a stand-in for `name` at `path`. It exits 2 when `SHIM_FAIL` names it.
    fn add(&self, path: &Path, name: &str) {
        let body = format!(
            "#!/bin/sh\nline='{name}'\nfor a in \"$@\"; do line=\"$line$(printf '\\037')$a\"; done\nprintf '%s\\n' \"$line\" >> '{log}'\nif [ \"${{SHIM_FAIL:-}}\" = '{name}' ]; then echo '{name}: synthetic failure'; exit 2; fi\nexit 0\n",
            log = self.log.display()
        );
        Self::write_executable(path, &body);
    }

    fn path_env(&self) -> String {
        format!("{}:/usr/bin:/bin", self.dir.path().join("bin").display())
    }

    /// The argument list of every call of `tool` since the last jig run started.
    fn calls_of(&self, tool: &str) -> Vec<Vec<String>> {
        fs::read_to_string(&self.log)
            .unwrap_or_default()
            .lines()
            .map(|line| {
                line.split('\u{1f}')
                    .map(ToOwned::to_owned)
                    .collect::<Vec<_>>()
            })
            .filter(|parts| parts.first().is_some_and(|name| name == tool))
            .map(|parts| parts[1..].to_vec())
            .collect()
    }

    /// Whether `tool` was called with arguments that start with `prefix`.
    fn called_with(&self, tool: &str, prefix: &[&str]) -> bool {
        self.calls_of(tool)
            .iter()
            .any(|args| args.len() >= prefix.len() && args.iter().zip(prefix).all(|(a, p)| a == p))
    }

    /// Every call recorded, as text, for a failure message.
    fn transcript(&self) -> String {
        fs::read_to_string(&self.log)
            .unwrap_or_default()
            .replace('\u{1f}', " ")
    }
}

/// The built-in jig `check` script as a binary with no packs on disk resolves it: the embedded
/// copy, which must match `packs/jigs/<jig>/check`.
fn embedded_jig(c: &mut Checks, jig: &str) -> PathBuf {
    let tmp = TempDir::new().expect("tempdir");
    let target = tmp.path().join("empty-target");
    fs::create_dir_all(&target).expect("mkdir target");
    let script = PacksLoader::new(tmp.path().join("no-packs"))
        .resolve_jig_check_script(&target, &[], jig)
        .expect("embedded jig script");
    let on_disk = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("packs/jigs")
        .join(jig)
        .join("check");
    c.check(
        fs::read_to_string(&script).ok() == fs::read_to_string(on_disk).ok(),
        format!("the embedded `{jig}` jig must match packs/jigs/{jig}/check"),
    );
    script
}

/// A project in a fresh repository; `base` is its first commit.
struct JigRepo {
    _tmp: TempDir,
    dir: PathBuf,
    base: String,
}

fn jig_repo(files: &[(&str, &str)]) -> JigRepo {
    let tmp = TempDir::new().expect("tempdir");
    let dir = tmp.path().join("proj");
    let base = init_repo(&dir, files);
    JigRepo {
        _tmp: tmp,
        dir,
        base,
    }
}

/// The five ways a file changes after the base: a committed edit of `edited`, a committed new
/// file `added` (give it a space in its name), a committed deletion of `deleted`, an uncommitted
/// edit of `dirty` and an untracked new file `fresh`.
fn change_files(
    repo: &JigRepo,
    body: &str,
    edited: &str,
    added: &str,
    deleted: &str,
    dirty: &str,
    fresh: &str,
) {
    fs::remove_file(repo.dir.join(deleted)).expect("delete file");
    commit(&repo.dir, &[(edited, body), (added, body)], "change");
    write_f(&repo.dir.join(dirty), body);
    write_f(&repo.dir.join(fresh), body);
}

/// A repository like `files` in which only the README changed after the base.
fn docs_only_repo(files: &[(&str, &str)]) -> JigRepo {
    let repo = jig_repo(files);
    commit(&repo.dir, &[("README.md", "# fixture, edited\n")], "docs");
    repo
}

/// Runs a jig's `check` with the stand-ins only; returns its exit code and output.
fn run_jig(
    script: &Path,
    shims: &Shims,
    args: &[&str],
    dir: &Path,
    fail: Option<&str>,
) -> (Option<i32>, String) {
    let _ = fs::remove_file(&shims.log);
    let mut cmd = Command::new("/bin/sh");
    cmd.arg(script)
        .args(args)
        .arg(dir)
        .env("PATH", shims.path_env())
        .env_remove("SWARM_CHECK_MODE")
        .env_remove("SWARM_DISABLE_NEXTEST")
        .env_remove("SHIM_FAIL");
    if let Some(tool) = fail {
        cmd.env("SHIM_FAIL", tool);
    }
    let out = cmd.output().expect("run jig");
    let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
    text.push_str(&String::from_utf8_lossy(&out.stderr));
    (out.status.code(), text)
}

/// The files with one of `exts` among the arguments of `calls`, relative to `dir`.
fn file_args(dir: &Path, calls: &[Vec<String>], exts: &[&str]) -> BTreeSet<String> {
    let canonical = fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
    calls
        .iter()
        .flatten()
        .filter(|arg| {
            let name = Path::new(arg.as_str())
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            !arg.starts_with('-')
                && !name.starts_with('.')
                && exts.iter().any(|ext| name.ends_with(ext))
        })
        .map(|arg| {
            let path = Path::new(arg.as_str());
            path.strip_prefix(dir)
                .or_else(|_| path.strip_prefix(&canonical))
                .unwrap_or(path)
                .to_string_lossy()
                .trim_start_matches("./")
                .to_owned()
        })
        .collect()
}

fn set(items: &[&str]) -> BTreeSet<String> {
    items.iter().map(|s| (*s).to_owned()).collect()
}

/// Checks that the calls of `tool` named exactly the files of `want` (by `exts`), and never the
/// whole project (`.`).
fn check_scoped(
    c: &mut Checks,
    shims: &Shims,
    repo: &JigRepo,
    tool: &str,
    exts: &[&str],
    want: &[&str],
    what: &str,
) {
    let calls = shims.calls_of(tool);
    let got = file_args(&repo.dir, &calls, exts);
    c.check(
        got == set(want),
        format!(
            "{what}: `{tool}` must be given exactly the changed files {want:?}, got {got:?}; calls:\n{}",
            shims.transcript()
        ),
    );
    c.check(
        !calls.iter().flatten().any(|arg| arg == "."),
        format!(
            "{what}: `{tool}` must not be run on the whole project; calls:\n{}",
            shims.transcript()
        ),
    );
}

fn check_exit(c: &mut Checks, got: Option<i32>, want: i32, output: &str, what: &str) {
    c.check(
        got == Some(want),
        format!("{what}: expected exit {want}, got {got:?}; output:\n{output}"),
    );
}

const RS: &str = "pub fn f() -> u32 {\n    1\n}\n";
const RS_EDITED: &str = "pub fn f() -> u32 {\n    2\n}\n";

#[test]
fn b6_rust_jig_fast_with_base_formats_only_the_changed_files() {
    let mut c = Checks::default();
    let script = embedded_jig(&mut c, "rust");
    let shims = Shims::new(&["cargo", "rustfmt", "cargo-clippy", "cargo-nextest"]);
    let files = [
        (
            "Cargo.toml",
            "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        ),
        ("src/lib.rs", RS),
        ("src/untouched.rs", RS),
        ("src/gone.rs", RS),
        ("src/dirty.rs", RS),
    ];
    let changed = [
        "src/lib.rs",
        "src/with space.rs",
        "src/dirty.rs",
        "src/fresh.rs",
    ];

    // Changed Rust files: rustfmt checks those, and nothing formats the whole crate.
    let repo = jig_repo(&files);
    change_files(
        &repo,
        RS_EDITED,
        "src/lib.rs",
        "src/with space.rs",
        "src/gone.rs",
        "src/dirty.rs",
        "src/fresh.rs",
    );
    let fast_base = ["--mode", "fast", "--base", repo.base.as_str()];
    let (code, out) = run_jig(&script, &shims, &fast_base, &repo.dir, None);
    check_exit(&mut c, code, 0, &out, "rust fast --base, changed files");
    let rustfmt = shims.calls_of("rustfmt");
    c.check(
        !rustfmt.is_empty()
            && rustfmt
                .iter()
                .all(|args| args.iter().any(|a| a == "--check")),
        format!(
            "rust fast --base: `rustfmt --check` runs on the changed files; calls:\n{}",
            shims.transcript()
        ),
    );
    check_scoped(
        &mut c,
        &shims,
        &repo,
        "rustfmt",
        &[".rs"],
        &changed,
        "rust fast --base",
    );
    c.check(
        !shims.called_with("cargo", &["fmt"]),
        format!(
            "rust fast --base: `cargo fmt` must not scan the whole crate; calls:\n{}",
            shims.transcript()
        ),
    );
    c.check(
        shims.called_with("cargo", &["check", "--all-targets"]),
        format!(
            "rust fast --base: `cargo check --all-targets` still runs; calls:\n{}",
            shims.transcript()
        ),
    );

    // A failure of the scoped format check fails the jig.
    let (code, out) = run_jig(&script, &shims, &fast_base, &repo.dir, Some("rustfmt"));
    check_exit(
        &mut c,
        code,
        1,
        &out,
        "rust fast --base, rustfmt reports a diff",
    );

    // Nothing Rust changed: skip cleanly.
    let docs = docs_only_repo(&files);
    let (code, out) = run_jig(
        &script,
        &shims,
        &["--mode", "fast", "--base", docs.base.as_str()],
        &docs.dir,
        None,
    );
    check_exit(&mut c, code, 0, &out, "rust fast --base, no Rust change");
    c.check(
        shims.calls_of("cargo").is_empty() && shims.calls_of("rustfmt").is_empty(),
        format!(
            "rust fast --base, no Rust change: nothing runs; calls:\n{}",
            shims.transcript()
        ),
    );
    c.check(
        out.to_lowercase().contains("skip"),
        format!("rust fast --base, no Rust change: says it skipped; output:\n{out}"),
    );

    // Only the manifest changed: the crate is still type-checked, and nothing is formatted.
    let manifest = jig_repo(&files);
    commit(
        &manifest.dir,
        &[(
            "Cargo.toml",
            "[package]\nname = \"demo\"\nversion = \"0.2.0\"\nedition = \"2021\"\n",
        )],
        "bump",
    );
    let (code, out) = run_jig(
        &script,
        &shims,
        &["--mode", "fast", "--base", manifest.base.as_str()],
        &manifest.dir,
        None,
    );
    check_exit(&mut c, code, 0, &out, "rust fast --base, manifest change");
    c.check(
        shims.called_with("cargo", &["check", "--all-targets"])
            && !shims.called_with("cargo", &["fmt"])
            && shims.calls_of("rustfmt").is_empty(),
        format!(
            "rust fast --base, manifest change: `cargo check` only; calls:\n{}",
            shims.transcript()
        ),
    );

    // Unchanged: full mode checks everything, fast mode without a base formats the crate, and
    // a base that does not resolve is a usage error.
    let (code, out) = run_jig(
        &script,
        &shims,
        &["--mode", "full", "--base", repo.base.as_str()],
        &repo.dir,
        None,
    );
    check_exit(&mut c, code, 0, &out, "rust full --base");
    c.check(
        shims.called_with("cargo", &["fmt", "--check"])
            && shims.called_with("cargo", &["clippy", "--all-targets"])
            && shims.called_with("cargo", &["nextest", "run", "--workspace"]),
        format!(
            "rust full --base: whole-crate fmt, clippy and tests; calls:\n{}",
            shims.transcript()
        ),
    );
    let (code, out) = run_jig(&script, &shims, &["--mode", "fast"], &repo.dir, None);
    check_exit(&mut c, code, 0, &out, "rust fast, no base");
    c.check(
        shims.called_with("cargo", &["fmt", "--check"])
            && shims.called_with("cargo", &["check", "--all-targets"]),
        format!(
            "rust fast, no base: whole-crate fmt and check; calls:\n{}",
            shims.transcript()
        ),
    );
    let (code, out) = run_jig(
        &script,
        &shims,
        &[
            "--mode",
            "fast",
            "--base",
            "0000000000000000000000000000000000000000",
        ],
        &repo.dir,
        None,
    );
    check_exit(
        &mut c,
        code,
        2,
        &out,
        "rust fast, base that does not resolve",
    );

    c.finish();
}

const PY: &str = "def f() -> int:\n    return 1\n";
const PY_EDITED: &str = "def f() -> int:\n    return 2\n";

#[test]
fn b6_python_jig_fast_with_base_checks_only_the_changed_files() {
    let mut c = Checks::default();
    let script = embedded_jig(&mut c, "python");
    let shims = Shims::new(&["python3", "python", "ruff", "mypy", "pyright", "pytest"]);
    let files = [
        ("app/main.py", PY),
        ("app/untouched.py", PY),
        ("app/gone.py", PY),
        ("app/dirty.py", PY),
        ("pyrightconfig.json", "{}\n"),
    ];
    let changed = [
        "app/main.py",
        "app/with space.py",
        "app/dirty.py",
        "app/fresh.py",
    ];

    // Changed Python files: each tool is given those files.
    let repo = jig_repo(&files);
    change_files(
        &repo,
        PY_EDITED,
        "app/main.py",
        "app/with space.py",
        "app/gone.py",
        "app/dirty.py",
        "app/fresh.py",
    );
    let fast_base = ["--mode", "fast", "--base", repo.base.as_str()];
    let (code, out) = run_jig(&script, &shims, &fast_base, &repo.dir, None);
    check_exit(&mut c, code, 0, &out, "python fast --base, changed files");
    c.check(
        shims.called_with("ruff", &["check"]),
        format!(
            "python fast --base: `ruff check` runs; calls:\n{}",
            shims.transcript()
        ),
    );
    for tool in ["ruff", "mypy", "pyright"] {
        check_scoped(
            &mut c,
            &shims,
            &repo,
            tool,
            &[".py"],
            &changed,
            "python fast --base",
        );
    }
    c.check(
        shims.calls_of("pytest").is_empty(),
        format!(
            "python fast --base: no tests; calls:\n{}",
            shims.transcript()
        ),
    );

    // A finding in a changed file fails the jig.
    let (code, out) = run_jig(&script, &shims, &fast_base, &repo.dir, Some("ruff"));
    check_exit(
        &mut c,
        code,
        1,
        &out,
        "python fast --base, ruff reports a finding",
    );

    // Nothing Python changed: skip cleanly, running no tool over untouched files.
    let docs = docs_only_repo(&files);
    let (code, out) = run_jig(
        &script,
        &shims,
        &["--mode", "fast", "--base", docs.base.as_str()],
        &docs.dir,
        None,
    );
    check_exit(
        &mut c,
        code,
        0,
        &out,
        "python fast --base, no Python change",
    );
    c.check(
        ["ruff", "mypy", "pyright", "pytest"]
            .iter()
            .all(|tool| shims.calls_of(tool).is_empty()),
        format!(
            "python fast --base, no Python change: no tool runs; calls:\n{}",
            shims.transcript()
        ),
    );
    c.check(
        out.to_lowercase().contains("skip"),
        format!("python fast --base, no Python change: says it skipped; output:\n{out}"),
    );

    // Unchanged: full mode and fast mode without a base check the whole project.
    let (code, out) = run_jig(
        &script,
        &shims,
        &["--mode", "full", "--base", repo.base.as_str()],
        &repo.dir,
        None,
    );
    check_exit(&mut c, code, 0, &out, "python full --base");
    c.check(
        shims.called_with("ruff", &["check", "."])
            && shims.called_with("mypy", &["."])
            && shims.called_with("pytest", &["-q"]),
        format!(
            "python full --base: whole-project ruff, mypy and pytest; calls:\n{}",
            shims.transcript()
        ),
    );
    let (code, out) = run_jig(&script, &shims, &["--mode", "fast"], &repo.dir, None);
    check_exit(&mut c, code, 0, &out, "python fast, no base");
    c.check(
        shims.called_with("ruff", &["check", "."]) && shims.calls_of("pytest").is_empty(),
        format!(
            "python fast, no base: whole-project ruff, no tests; calls:\n{}",
            shims.transcript()
        ),
    );

    c.finish();
}

const TS: &str = "export const f = (): number => 1;\n";
const TS_EDITED: &str = "export const f = (): number => 2;\n";
const TS_EXTS: [&str; 4] = [".ts", ".tsx", ".js", ".jsx"];
const PACKAGE_JSON: &str = "{\n  \"name\": \"demo\",\n  \"scripts\": {\n    \"typecheck\": \"tsc --noEmit\",\n    \"lint\": \"eslint .\",\n    \"test\": \"vitest run\",\n    \"build\": \"vite build\"\n  }\n}\n";

/// A TypeScript project with its changes made; `linter` is installed in `node_modules/.bin`.
fn ts_repo(shims: &Shims, linter: Option<&str>, changed: bool) -> JigRepo {
    let files = [
        ("package.json", PACKAGE_JSON),
        ("tsconfig.json", "{}\n"),
        (".gitignore", "node_modules\n"),
        ("src/a.ts", TS),
        ("src/untouched.ts", TS),
        ("src/gone.ts", TS),
        ("src/dirty.tsx", TS),
    ];
    let repo = if changed {
        let repo = jig_repo(&files);
        change_files(
            &repo,
            TS_EDITED,
            "src/a.ts",
            "src/with space.jsx",
            "src/gone.ts",
            "src/dirty.tsx",
            "src/fresh.js",
        );
        repo
    } else {
        docs_only_repo(&files)
    };
    if let Some(name) = linter {
        shims.add(&repo.dir.join("node_modules/.bin").join(name), name);
    }
    repo
}

#[test]
fn b6_typescript_jig_fast_with_base_lints_only_the_changed_files() {
    let mut c = Checks::default();
    let script = embedded_jig(&mut c, "typescript");
    let shims = Shims::new(&["npm"]);
    let changed = [
        "src/a.ts",
        "src/with space.jsx",
        "src/dirty.tsx",
        "src/fresh.js",
    ];

    // A project with ESLint installed: ESLint is given the changed files; types are still
    // checked across the whole project.
    let repo = ts_repo(&shims, Some("eslint"), true);
    let fast_base = ["--mode", "fast", "--base", repo.base.as_str()];
    let (code, out) = run_jig(&script, &shims, &fast_base, &repo.dir, None);
    check_exit(&mut c, code, 0, &out, "typescript fast --base, eslint");
    check_scoped(
        &mut c,
        &shims,
        &repo,
        "eslint",
        &TS_EXTS,
        &changed,
        "typescript fast --base",
    );
    c.check(
        !shims.called_with("npm", &["run", "lint"]),
        format!(
            "typescript fast --base: the whole-project lint script is not run; calls:\n{}",
            shims.transcript()
        ),
    );
    c.check(
        shims.called_with("npm", &["run", "typecheck"])
            && !shims.called_with("npm", &["run", "test"])
            && !shims.called_with("npm", &["run", "build"]),
        format!(
            "typescript fast --base: whole-project typecheck, no test or build; calls:\n{}",
            shims.transcript()
        ),
    );

    // A finding in a changed file fails the jig.
    let (code, out) = run_jig(&script, &shims, &fast_base, &repo.dir, Some("eslint"));
    check_exit(
        &mut c,
        code,
        1,
        &out,
        "typescript fast --base, eslint reports a finding",
    );

    // A project with Biome installed instead.
    let biome = ts_repo(&shims, Some("biome"), true);
    let (code, out) = run_jig(
        &script,
        &shims,
        &["--mode", "fast", "--base", biome.base.as_str()],
        &biome.dir,
        None,
    );
    check_exit(&mut c, code, 0, &out, "typescript fast --base, biome");
    check_scoped(
        &mut c,
        &shims,
        &biome,
        "biome",
        &TS_EXTS,
        &changed,
        "typescript fast --base",
    );
    c.check(
        !shims.called_with("npm", &["run", "lint"]),
        format!(
            "typescript fast --base, biome: the lint script is not run; calls:\n{}",
            shims.transcript()
        ),
    );

    // No JS or TS file changed: nothing is linted.
    let docs = ts_repo(&shims, Some("eslint"), false);
    let (code, out) = run_jig(
        &script,
        &shims,
        &["--mode", "fast", "--base", docs.base.as_str()],
        &docs.dir,
        None,
    );
    check_exit(
        &mut c,
        code,
        0,
        &out,
        "typescript fast --base, no JS or TS change",
    );
    c.check(
        shims.calls_of("eslint").is_empty() && !shims.called_with("npm", &["run", "lint"]),
        format!(
            "typescript fast --base, no JS or TS change: no lint; calls:\n{}",
            shims.transcript()
        ),
    );

    // Unchanged: without a local linter the lint script runs; full mode runs every script.
    let plain = ts_repo(&shims, None, true);
    let (code, out) = run_jig(
        &script,
        &shims,
        &["--mode", "fast", "--base", plain.base.as_str()],
        &plain.dir,
        None,
    );
    check_exit(
        &mut c,
        code,
        0,
        &out,
        "typescript fast --base, no local linter",
    );
    c.check(
        shims.called_with("npm", &["run", "lint"]),
        format!(
            "typescript fast --base, no local linter: the lint script runs; calls:\n{}",
            shims.transcript()
        ),
    );
    let (code, out) = run_jig(
        &script,
        &shims,
        &["--mode", "full", "--base", repo.base.as_str()],
        &repo.dir,
        None,
    );
    check_exit(&mut c, code, 0, &out, "typescript full --base");
    c.check(
        ["typecheck", "lint", "test", "build"]
            .iter()
            .all(|script| shims.called_with("npm", &["run", script])),
        format!(
            "typescript full --base: every script runs; calls:\n{}",
            shims.transcript()
        ),
    );

    c.finish();
}

const SWIFT: &str = "func f() -> Int { 1 }\n";
const SWIFT_EDITED: &str = "func f() -> Int { 2 }\n";

fn swift_files(config: Option<&'static str>) -> Vec<(&'static str, &'static str)> {
    let mut files = vec![
        ("Package.swift", "// swift-tools-version:5.9\n"),
        ("Sources/App/main.swift", SWIFT),
        ("Sources/App/untouched.swift", SWIFT),
        ("Sources/App/gone.swift", SWIFT),
        ("Sources/App/dirty.swift", SWIFT),
    ];
    if let Some(name) = config {
        files.push((name, "disabled_rules: []\n"));
    }
    files
}

#[test]
fn b6_swift_jig_runs_swiftlint_when_installed_and_configured() {
    let mut c = Checks::default();
    let script = embedded_jig(&mut c, "swift");
    let shims = Shims::new(&["swift", "swiftlint"]);
    let lints = |shims: &Shims| {
        let calls = shims.calls_of("swiftlint");
        !calls.is_empty()
            && calls
                .iter()
                .all(|args| args.first().is_some_and(|a| a == "lint"))
    };

    // Full mode: the whole package is linted, then tested.
    let repo = jig_repo(&swift_files(Some(".swiftlint.yml")));
    change_files(
        &repo,
        SWIFT_EDITED,
        "Sources/App/main.swift",
        "Sources/App/with space.swift",
        "Sources/App/gone.swift",
        "Sources/App/dirty.swift",
        "Sources/App/fresh.swift",
    );
    let (code, out) = run_jig(&script, &shims, &["--mode", "full"], &repo.dir, None);
    check_exit(&mut c, code, 0, &out, "swift full, .swiftlint.yml");
    c.check(
        lints(&shims) && shims.called_with("swift", &["test"]),
        format!(
            "swift full, .swiftlint.yml: `swiftlint lint` and `swift test` run; calls:\n{}",
            shims.transcript()
        ),
    );

    // A lint violation fails the jig.
    let (code, out) = run_jig(
        &script,
        &shims,
        &["--mode", "full"],
        &repo.dir,
        Some("swiftlint"),
    );
    check_exit(
        &mut c,
        code,
        1,
        &out,
        "swift full, swiftlint reports a violation",
    );
    c.check(
        out.to_lowercase().contains("swiftlint"),
        format!("swift full, swiftlint reports a violation: the output names swiftlint:\n{out}"),
    );

    // Fast mode with a base: only the changed Swift files are linted.
    let (code, out) = run_jig(
        &script,
        &shims,
        &["--mode", "fast", "--base", repo.base.as_str()],
        &repo.dir,
        None,
    );
    check_exit(&mut c, code, 0, &out, "swift fast --base, changed files");
    c.check(
        lints(&shims) && shims.called_with("swift", &["build"]),
        format!(
            "swift fast --base: `swiftlint lint` and `swift build` run; calls:\n{}",
            shims.transcript()
        ),
    );
    check_scoped(
        &mut c,
        &shims,
        &repo,
        "swiftlint",
        &[".swift"],
        &[
            "Sources/App/main.swift",
            "Sources/App/with space.swift",
            "Sources/App/dirty.swift",
            "Sources/App/fresh.swift",
        ],
        "swift fast --base",
    );

    // Fast mode with a base and no Swift or Package manifest change: skipped completely.
    let docs = docs_only_repo(&swift_files(Some(".swiftlint.yml")));
    let (code, out) = run_jig(
        &script,
        &shims,
        &["--mode", "fast", "--base", docs.base.as_str()],
        &docs.dir,
        None,
    );
    check_exit(&mut c, code, 0, &out, "swift fast --base, no Swift change");
    c.check(
        shims.calls_of("swiftlint").is_empty() && shims.calls_of("swift").is_empty(),
        format!(
            "swift fast --base, no Swift change: nothing runs; calls:\n{}",
            shims.transcript()
        ),
    );
    c.check(
        out.to_lowercase().contains("skip"),
        format!("swift fast --base, no Swift change: says it skipped; output:\n{out}"),
    );

    // Only Package.swift changed: no SwiftLint run, `swift build` still runs.
    let manifest = jig_repo(&swift_files(Some(".swiftlint.yml")));
    commit(
        &manifest.dir,
        &[("Package.swift", "// swift-tools-version:5.10\n")],
        "bump swift tools",
    );
    let (code, out) = run_jig(
        &script,
        &shims,
        &["--mode", "fast", "--base", manifest.base.as_str()],
        &manifest.dir,
        None,
    );
    check_exit(&mut c, code, 0, &out, "swift fast --base, manifest change");
    c.check(
        shims.calls_of("swiftlint").is_empty() && shims.called_with("swift", &["build"]),
        format!(
            "swift fast --base, manifest change: no lint, `swift build` runs; calls:\n{}",
            shims.transcript()
        ),
    );

    // The `.yaml` spelling of the config counts too.
    let yaml = jig_repo(&swift_files(Some(".swiftlint.yaml")));
    let (code, out) = run_jig(&script, &shims, &["--mode", "full"], &yaml.dir, None);
    check_exit(&mut c, code, 0, &out, "swift full, .swiftlint.yaml");
    c.check(
        lints(&shims),
        format!(
            "swift full, .swiftlint.yaml: `swiftlint lint` runs; calls:\n{}",
            shims.transcript()
        ),
    );

    // Unchanged: no config, or no SwiftLint, and the jig passes without linting.
    let bare = jig_repo(&swift_files(None));
    let (code, out) = run_jig(&script, &shims, &["--mode", "full"], &bare.dir, None);
    check_exit(&mut c, code, 0, &out, "swift full, no SwiftLint config");
    c.check(
        shims.calls_of("swiftlint").is_empty() && shims.called_with("swift", &["test"]),
        format!(
            "swift full, no SwiftLint config: no lint; calls:\n{}",
            shims.transcript()
        ),
    );
    if !Path::new("/usr/bin/swiftlint").exists() && !Path::new("/bin/swiftlint").exists() {
        let no_lint = Shims::new(&["swift"]);
        let (code, out) = run_jig(&script, &no_lint, &["--mode", "full"], &repo.dir, None);
        check_exit(&mut c, code, 0, &out, "swift full, SwiftLint not installed");
        c.check(
            no_lint.called_with("swift", &["test"]),
            format!(
                "swift full, SwiftLint not installed: `swift test` runs; calls:\n{}",
                no_lint.transcript()
            ),
        );
    }

    c.finish();
}

// ---------------------------------------------------------------------------------------------
// B7: advisory output of `run_check` and `record_signoff`
// ---------------------------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn b7_run_check_returns_advisory_warnings_for_growth_and_unwired_exports() {
    let run = Run::open(&[
        (
            ".swarm.toml",
            "[project]\nname = \"ledger\"\n\n[blast_radius]\nmax_file_lines = 5\n",
        ),
        ("src/lib.rs", "pub mod big;\n"),
        ("src/big.rs", "pub fn a() {}\npub fn b() {}\n"),
    ]);
    let builder = run.add("bob-builder", RoleId::Builder, WorkspaceMode::Share);
    let reviewer = run.add("rita-reviewer", RoleId::Reviewer, WorkspaceMode::Inherit);
    commit(
        &run.workspace("bob-builder"),
        &[
            (
                "src/big.rs",
                "pub fn a() {}\npub fn b() {}\n// 3\n// 4\n// 5\n// 6\n// 7\n// 8\n",
            ),
            ("src/orphan.rs", "pub fn orphan_symbol_9911() {}\n"),
        ],
        "grow a file and add an unwired export",
    );
    let probe = run
        .broker
        .run_checks_with_mode(&builder, Some(&run.base_sha), false, None, CheckMode::Fast)
        .expect("builder check");
    assert!(
        probe
            .blast_radius
            .oversized_files_grown
            .iter()
            .any(|g| g.path == "src/big.rs")
            && probe
                .blast_radius
                .unwired_new_exports
                .iter()
                .any(|s| s.contains("orphan_symbol_9911")),
        "fixture: the builder's diff grows an oversized file and adds an unwired export: {:?}",
        probe.blast_radius
    );
    let router = build_mcp_router(Arc::clone(&run.broker));
    let mut c = Checks::default();

    let resp = call(
        &router,
        &run.token(builder.as_str()),
        "run_check",
        json!({ "mode": "fast", "run_jigs": false, "base_sha": run.base_sha }),
    )
    .await;
    assert!(!is_error(&resp), "run_check failed: {}", tool_text(&resp));
    let body = tool_json(&resp);
    let warnings: Vec<&str> = body["advisory_warnings"]
        .as_array()
        .map(|items| items.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    c.check(
        warnings.iter().any(|w| w.contains("src/big.rs")),
        format!("`advisory_warnings` names the oversized file that grew: {body}"),
    );
    c.check(
        warnings.iter().any(|w| w.contains("orphan_symbol_9911")),
        format!("`advisory_warnings` names the unwired new export: {body}"),
    );
    c.check(
        body["status"] == serde_json::to_value(probe.status).expect("status json")
            && body["blast_radius"]["oversized_files_grown"].is_array(),
        format!("the warnings are advisory: status and `blast_radius` are as before: {body}"),
    );

    // A check with neither carries no warnings.
    let resp = call(
        &router,
        &run.token(reviewer.as_str()),
        "run_check",
        json!({ "mode": "fast", "run_jigs": false, "base_sha": run.base_sha }),
    )
    .await;
    let body = tool_json(&resp);
    c.check(
        body["status"].is_string()
            && body
                .get("advisory_warnings")
                .is_none_or(|w| w == &json!([])),
        format!("a check with no growth and no unwired export has no `advisory_warnings`: {body}"),
    );
    c.finish();
}

#[tokio::test(flavor = "multi_thread")]
async fn b7_record_signoff_takes_findings_and_warns_without_blocking() {
    let run = Run::open(&[("src/lib.rs", "pub fn v() -> u32 { 1 }\n")]);
    run.add("rita-reviewer", RoleId::Reviewer, WorkspaceMode::Inherit);
    let router = build_mcp_router(Arc::clone(&run.broker));
    let token = run.token("rita-reviewer");
    let mut c = Checks::default();
    let signoff = |extra: Value| {
        let mut args = json!({ "action": "record_signoff", "whole_run": true });
        for (key, value) in extra.as_object().cloned().unwrap_or_default() {
            args[key] = value;
        }
        args
    };

    // The tool documents the argument.
    let tools = mcp(&router, &token, "tools/list", json!({})).await;
    let verify = tools
        .pointer("/result/tools")
        .and_then(Value::as_array)
        .and_then(|tools| tools.iter().find(|t| t["name"] == "verify"))
        .cloned()
        .unwrap_or(Value::Null);
    let item = &verify["inputSchema"]["properties"]["findings"]["items"];
    c.check(
        verify["inputSchema"]["properties"]["findings"]["type"] == "array"
            && [
                "severity",
                "file",
                "line",
                "issue",
                "suggested_fix",
                "regression_test",
            ]
            .iter()
            .all(|field| item["properties"].get(field).is_some()),
        format!(
            "the `verify` schema documents `findings` and each field of a finding: {}",
            verify["inputSchema"]["properties"]["findings"]
        ),
    );
    let required: Vec<&str> = item["required"]
        .as_array()
        .map(|r| r.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    c.check(
        ["severity", "file", "issue"]
            .iter()
            .all(|f| required.contains(f)),
        format!("a finding requires `severity`, `file` and `issue`, got {required:?}"),
    );

    // A rejection with findings: they come back and are kept in the run's ledger.
    let findings = json!([
        {
            "severity": "P1",
            "file": "src/lib.rs",
            "line": 1,
            "issue": "ISSUE-MARKER-6612: v() returns the old constant",
            "suggested_fix": "FIX-MARKER-6612: return 2",
            "regression_test": "TEST-MARKER-6612: assert_eq!(v(), 2)"
        },
        { "severity": "P2", "file": "README.md", "issue": "ISSUE-MARKER-6613: stale example" }
    ]);
    let resp = call(
        &router,
        &token,
        "verify",
        signoff(json!({ "approved": false, "summary": "changes needed", "findings": findings })),
    )
    .await;
    assert!(
        !is_error(&resp),
        "record_signoff failed: {}",
        tool_text(&resp)
    );
    let body = tool_json(&resp);
    c.check(
        body["findings"] == findings,
        format!("record_signoff returns the findings as given: {body}"),
    );
    c.check(
        absent(&body, "advisory_warning"),
        format!("a rejection with findings carries no `advisory_warning`: {body}"),
    );
    let ledger = serde_json::to_string(&run.broker.get_verification_ledger().expect("ledger"))
        .expect("ledger json");
    for marker in [
        "ISSUE-MARKER-6612",
        "FIX-MARKER-6612",
        "TEST-MARKER-6612",
        "ISSUE-MARKER-6613",
    ] {
        c.has(&ledger, marker, "the run's ledger keeps the findings");
    }
    let (reopened, _) = SwarmBroker::open_with_models_config(
        run.repo.clone(),
        run.tmp.path().join("run"),
        ModelsConfig::default(),
    )
    .expect("reopen broker");
    let reloaded = serde_json::to_string(&reopened.get_verification_ledger().expect("ledger"))
        .expect("ledger json");
    c.has(
        &reloaded,
        "TEST-MARKER-6612",
        "the findings survive reopening the run",
    );

    // A sign-off that says too little is recorded, with a note.
    let resp = call(
        &router,
        &token,
        "verify",
        signoff(
            json!({ "approved": false, "summary": "changes needed", "evidence": "read the diff" }),
        ),
    )
    .await;
    let body = tool_json(&resp);
    c.check(
        body["approved"] == false && body["advisory_warning"].as_str().is_some_and(|w| w.contains("findings")),
        format!("a rejection with no findings is recorded with an `advisory_warning` about findings: {body}"),
    );
    for evidence in [json!(""), json!("   "), Value::Null] {
        let resp = call(
            &router,
            &token,
            "verify",
            signoff(json!({ "approved": true, "summary": "looks right", "evidence": evidence })),
        )
        .await;
        let body = tool_json(&resp);
        c.check(
            body["approved"] == true
                && body["advisory_warning"].as_str().is_some_and(|w| w.contains("evidence")),
            format!(
                "an approval with evidence {evidence} is recorded with an `advisory_warning` about evidence: {body}"
            ),
        );
    }
    let resp = call(
        &router,
        &token,
        "verify",
        signoff(json!({ "approved": true, "summary": "looks right", "evidence": "ran the export by hand" })),
    )
    .await;
    let body = tool_json(&resp);
    c.check(
        body["approved"] == true && absent(&body, "advisory_warning") && absent(&body, "findings"),
        format!(
            "an approval with evidence carries no `advisory_warning` and no `findings`: {body}"
        ),
    );

    // Findings of the wrong shape are refused, naming the argument.
    for bad in [
        json!("src/lib.rs is wrong"),
        json!([{ "severity": "P1", "file": "src/lib.rs" }]),
    ] {
        let resp = call(
            &router,
            &token,
            "verify",
            signoff(json!({ "approved": false, "summary": "changes needed", "findings": bad })),
        )
        .await;
        c.check(
            is_error(&resp) && tool_text(&resp).contains("findings"),
            format!(
                "findings {bad} must be refused, naming `findings`: {}",
                tool_text(&resp)
            ),
        );
    }

    // A sign-off stored before findings existed still loads, and one without findings is
    // stored as before.
    let legacy = json!({
        "verifier": "rita-reviewer",
        "role": "reviewer",
        "approved": true,
        "summary": "looks right",
        "recorded_at_utc": "2026-12-01T00:00:00Z"
    });
    let loaded: Result<QaSignOff, _> = serde_json::from_value(legacy);
    c.check(
        loaded.as_ref().is_ok_and(|s| s.findings.is_empty()),
        format!("a sign-off stored without `findings` loads with none: {loaded:?}"),
    );
    if let Ok(signoff) = loaded {
        c.check(
            serde_json::to_value(&signoff).is_ok_and(|v| v.get("findings").is_none()),
            "a sign-off with no findings is serialized without the key",
        );
    }
    c.finish();
}

// ---------------------------------------------------------------------------------------------
// B8: role files
// ---------------------------------------------------------------------------------------------

/// A role file as a binary with no packs on disk loads it (the embedded copy), checked against
/// `packs/roles/<file>`, a size budget and the ban on project names.
fn role_file(c: &mut Checks, role: Option<RoleId>, file: &str, max_bytes: usize) -> String {
    let tmp = TempDir::new().expect("tempdir");
    let target = tmp.path().join("empty-target");
    fs::create_dir_all(&target).expect("mkdir target");
    let loader = PacksLoader::new(tmp.path().join("no-packs"));
    let embedded = match role {
        Some(role) => loader.load_role_persona(&target, role),
        None => loader.load_council_judge_persona(&target),
    };
    let on_disk = fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("packs/roles")
            .join(file),
    )
    .expect("role file on disk");
    c.check(
        embedded.replace("\r\n", "\n") == on_disk.replace("\r\n", "\n"),
        format!("the embedded copy of {file} must match packs/roles/{file}"),
    );
    c.check(
        embedded.len() <= max_bytes,
        format!(
            "{file} must stay lean: at most {max_bytes} bytes, got {}",
            embedded.len()
        ),
    );
    c.check(
        !embedded.to_lowercase().contains("vorta"),
        format!("{file} must not name a project"),
    );
    embedded
}

/// The body of the `## <heading>` section of a role file.
fn h2_section(doc: &str, heading: &str) -> String {
    let mut lines = Vec::new();
    let mut inside = false;
    for line in doc.lines() {
        if line.trim() == format!("## {heading}") {
            inside = true;
        } else if inside && (line.starts_with("## ") || line.starts_with("# ")) {
            break;
        } else if inside {
            lines.push(line);
        }
    }
    lines.join("\n")
}

/// Checks that `tokens` appear in `text` in the order given.
fn check_in_order(c: &mut Checks, text: &str, tokens: &[&str], what: &str) {
    let mut from = 0;
    for token in tokens {
        let Some(at) = text[from..].find(token) else {
            c.check(
                false,
                format!("{what}: expected {tokens:?} in this order; `{token}` is missing or out of order in:\n{text}"),
            );
            return;
        };
        from += at + token.len();
    }
}

#[test]
fn b8_coordinator_file_walks_the_blind_council_lifecycle() {
    let mut c = Checks::default();
    let doc = role_file(&mut c, Some(RoleId::Coordinator), "coordinator.md", 14_100);
    let section = h2_section(&doc, "Blind council");
    c.check(
        !section.trim().is_empty(),
        "coordinator.md must have a `## Blind council` section",
    );
    check_in_order(
        &mut c,
        &section,
        &[
            "council_submit{stage:\"start\"",
            "status",
            "trace_audit",
            "appeal",
            "start_fix_round",
            "fix_verify",
            "downgrade",
        ],
        "`## Blind council`",
    );
    let lower = section.to_lowercase();
    for (token, why) in [
        ("merge", "start only after every builder is merged"),
        ("clean", "start only when the root `HEAD` is clean"),
        (
            "independent",
            "Stage 2 is audited by an independent reviewer",
        ),
        ("@reviewer", "Stage 2 is audited by `@reviewer`"),
        ("regression test", "a fix round needs a regression test"),
    ] {
        c.check(
            lower.contains(token),
            format!("`## Blind council` must say: {why} (`{token}`):\n{section}"),
        );
    }
    let lines = section.lines().filter(|l| !l.trim().is_empty()).count();
    c.check(
        lines <= 8 && section.len() <= 1500,
        format!(
            "`## Blind council` must be short: at most 8 lines and 1500 bytes, got {lines} lines and {} bytes",
            section.len()
        ),
    );
    c.finish();
}

#[test]
fn b8_spec_author_file_says_read_first_and_lock_the_public_seam() {
    let mut c = Checks::default();
    let doc = role_file(&mut c, Some(RoleId::SpecAuthor), "spec-author.md", 6_000);
    let how = h2_section(&doc, "How to write it").to_lowercase();
    for (token, why) in [
        ("sibling", "read one or two sibling files first"),
        (
            "authoritative_specs",
            "read the configured `[project].authoritative_specs` first",
        ),
        ("public seam", "lock behavior on the public seam"),
        ("internal helper", "never lock internal helpers"),
        ("proportion", "keep a small fix's spec proportional"),
    ] {
        c.check(
            how.contains(token),
            format!("`## How to write it` in spec-author.md must say: {why} (`{token}`):\n{how}"),
        );
    }
    c.finish();
}

#[test]
fn b8_builder_file_says_read_scan_and_self_audit() {
    let mut c = Checks::default();
    let doc = role_file(&mut c, Some(RoleId::Builder), "builder.md", 4_200);
    let how = h2_section(&doc, "How to build").to_lowercase();
    for (token, why) in [
        ("sibling", "read one or two sibling files before writing"),
        (
            "impact_scan",
            "call `impact_scan` before editing a shared symbol or contract",
        ),
        ("self-audit", "self-audit the diff before handing off"),
        (
            "advisory_warnings",
            "check the `advisory_warnings` of `run_check`",
        ),
    ] {
        c.check(
            doc.to_lowercase().contains(token),
            format!("builder.md must say: {why} (`{token}`)"),
        );
    }
    c.check(
        how.contains("sibling") && how.contains("impact_scan"),
        format!("`## How to build` holds the read-first and `impact_scan` rules:\n{how}"),
    );
    c.check(
        line_with(&doc, &["[spec-dispute]", "convention", "sibling", "file:line"]),
        "builder.md: `[spec-dispute]` also covers a locked API that fights the repository's conventions, citing a sibling `file:line`",
    );
    c.finish();
}

#[test]
fn b8_reviewer_file_asks_for_repo_fit_and_structured_findings() {
    let mut c = Checks::default();
    let doc = role_file(&mut c, Some(RoleId::Reviewer), "reviewer.md", 7_900);
    let specs = h2_section(&doc, "Reviewing and challenging specs").to_lowercase();
    for (token, why) in [
        (
            "public seam",
            "challenge a spec that locks anything but the public seam",
        ),
        (
            "convention",
            "challenge a spec that fights the repository's conventions",
        ),
    ] {
        c.check(
            specs.contains(token),
            format!("`## Reviewing and challenging specs` must say: {why} (`{token}`):\n{specs}"),
        );
    }
    let findings = h2_section(&doc, "Findings").to_lowercase();
    for (token, why) in [
        ("suggested fix", "each finding carries a suggested fix"),
        (
            "regression test",
            "each finding names the regression test to add",
        ),
    ] {
        c.check(
            findings.contains(token),
            format!("`## Findings` must say: {why} (`{token}`):\n{findings}"),
        );
    }
    c.check(
        line_with(&doc, &["findings", "record_signoff"]),
        "reviewer.md: pass the structured `findings` to `record_signoff`",
    );
    c.finish();
}

#[test]
fn b8_council_judge_file_names_impact_scan_and_the_diff_artifacts() {
    let mut c = Checks::default();
    let doc = role_file(&mut c, None, "council-judge.md", 2_700);
    for token in ["impact_scan", "DIFF_STAT.txt", "CHECK_RESULTS.txt"] {
        c.has(&doc, token, "council-judge.md");
    }
    c.check(
        doc.contains(".council-diff/base/") || line_with(&doc, &[".council-diff/", "base/"]),
        "council-judge.md names the `base/` folder of `.council-diff/`",
    );
    // A blind judge is told about them through its standing prompt.
    let run = Run::open(&[]);
    let prompt = build_member_system_prompt(&run.broker, &member(J1), RoleId::Reviewer);
    c.has(&prompt, "DIFF_STAT.txt", "standing prompt of a blind judge");
    c.finish();
}
