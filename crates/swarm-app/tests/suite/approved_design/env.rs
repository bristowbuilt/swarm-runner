//! A Hub over two approved issues, and workers that can each misbehave once.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use serde_json::{Value, json};
use swarm_app::{AppService, HubMcpTarget};
use swarm_checks::{FormalCheck, FormalToolchain, ProjectCheckRegistry};
use swarm_core::{
    ids::RunId,
    ports::{DriverKind, TurnOutcome, TurnRequest},
    scheduler::{RunSnapshot, RunState},
    types::{RoleId, UsageMetrics, VerifierLens},
};
use swarm_drivers::{DriverError, MockDriverExecutor};
use swarm_github::MockGithubClient;
use swarm_store::{RunStore, execution::Binding};
use tempfile::TempDir;

use crate::common::{
    Res, base_engine_opts, executable, fake_tlc_path, git, wait_snapshot, write, write_fake_tlc,
};
use crate::execution::stream;

pub(super) const ISSUE_A: &str = "11111111-1111-4111-8111-111111111111";
pub(super) const ISSUE_B: &str = "22222222-2222-4222-8222-222222222222";
pub(super) const UNRELATED: &str = "33333333-3333-4333-8333-333333333333";
const WORKSPACE: &str = "vorta-rebuild";
const TOKEN: &str = "vorta-rebuild-eng-0123456789abcdef";
pub(super) const KEPT: &str = "Keep the pending row until the server acknowledges it.";
pub(super) const ONCE: &str = "Send a retried row exactly once.";
pub(super) const EMPTY: &str = "Show the empty state when no row is pending.";
pub(super) const GOAL_TAIL: &str = "END-OF-THE-LONG-RUN-GOAL";
const TEST_CMD: &str = "n=0; for f in tests/*.sh; do [ -f \"$f\" ] && n=$((n+1)); done; \
echo \"1..$n\"; i=0; rc=0; for f in tests/*.sh; do [ -f \"$f\" ] || continue; i=$((i+1)); \
if sh \"$f\" >/dev/null 2>&1; then echo \"ok $i\"; else echo \"not ok $i\"; rc=1; fi; done; exit $rc";
const OWNER_CONFIG: &str = "[sandbox]\nmode=\"off\"\n[budget]\nmax_cost_usd=10.0\n\
[models.default]\ndriver=\"claude_cli\"\nprovider=\"anthropic\"\nmodel=\"claude-sonnet\"\n\
[models.roles.verifier]\ndriver=\"acp\"\nprovider=\"antigravity\"\nmodel=\"gemini-pro\"\n";

pub(super) type Edit = fn(&mut Value);

/// Worker misbehaviour to play once each, before the faithful reply.
#[derive(Default)]
pub(super) struct Faults {
    pub(super) briefs: VecDeque<Value>,
    pub(super) plans: VecDeque<Value>,
    /// The first spec for ticket `b` proves the approved requirement with another test.
    pub(super) wrong_test: bool,
    /// The first builder turn of ticket `b` runs out of quota.
    pub(super) quota: bool,
    /// Judge one reports a P1; the first fix adds an unapproved store.
    pub(super) council: bool,
}

type Shared = Arc<Mutex<Faults>>;

pub(super) struct Env {
    _tmp: TempDir,
    pub(super) repo: PathBuf,
    pub(super) home: PathBuf,
    pub(super) repo_id: String,
    pub(super) base: String,
    pub(super) driver: Arc<MockDriverExecutor>,
    faults: Shared,
    pub(super) svc: Arc<AppService>,
}

fn proof(invariant: &str, expected: &str) -> Value {
    json!({"invariant": invariant, "before": "Record the base output.", "check": "sh tests",
           "expected": expected, "recovery": "Retry the same row."})
}

fn proofs() -> Value {
    json!({
        "A-R1": proof("A failed send keeps the row.", "The row is still pending after a failure."),
        "A-R2": proof("One row is sent once.", "The server receives one row."),
        "B-R1": proof("An empty list is never blank.", "The empty state is visible.")
    })
}

/// The exact `acceptance_scenarios` and `must_haves` lines a ticket carries for `id`.
fn line(id: &str, field: &str) -> String {
    format!("{id}: {}", proofs()[id][field].as_str().unwrap_or_default())
}

pub(super) fn brief() -> Value {
    let requirement =
        |id: &str, text: &str, key: &str| json!({"id": id, "summary": text, "source": key});
    let invariant =
        |id: &str, key: &str| json!({"id": id, "rule": proofs()[id]["invariant"], "source": key});
    json!({
        "requirements": [requirement("A-R1", KEPT, "EX-1"), requirement("A-R2", ONCE, "EX-1"),
                         requirement("B-R1", EMPTY, "EX-2")],
        "invariants": [invariant("A-R1", "EX-1"), invariant("A-R2", "EX-1"), invariant("B-R1", "EX-2")],
        "existing_patterns": [], "non_goals": ["No new storage."]
    })
}

fn ticket(name: &str, covers: &[&str], deps: &[&str]) -> Value {
    let all = |field: &str, kind: &str| -> Vec<String> {
        let approved = covers.iter().map(|id| line(id, field));
        let own = ["one", "two"].map(|n| format!("{name} {kind} {n}"));
        approved.chain(own).collect()
    };
    json!({
        "id": name, "title": format!("Ticket {name}"), "goal": format!("build {name}"),
        "owned_paths": [format!("src/{name}.txt"), format!("tests/{name}.sh")],
        "covers_requirements": covers, "depends_on": deps,
        "must_haves": all("invariant", "must"),
        "acceptance_scenarios": all("expected", "case")
    })
}

/// Ticket `b` consumes what ticket `a` provides.
pub(super) fn plan() -> Value {
    json!({"tickets": [ticket("a", &["A-R1", "A-R2"], &[]), ticket("b", &["B-R1"], &["a"])]})
}

pub(super) fn edited(mut value: Value, edit: Edit) -> Value {
    edit(&mut value);
    value
}

fn scenario_tests(name: &str) -> Value {
    let approved: &[(&str, &str)] = match name {
        "a" => &[("A-R1", "test_keeps_row"), ("A-R2", "test_sends_once")],
        _ => &[("B-R1", "test_shows_empty")],
    };
    let mut all: Vec<Value> = approved
        .iter()
        .map(|(id, test)| json!({"scenario": line(id, "expected"), "test": test}))
        .collect();
    for (n, word) in ["one", "two"].iter().enumerate() {
        all.push(
            json!({"scenario": format!("{name} case {word}"), "test": format!("test_{name}_{n}")}),
        );
    }
    json!(all)
}

fn spec_body(name: &str, tests: &Value) -> String {
    let mut body = format!("check() {{ grep -q done-{name} src/{name}.txt; }}\n");
    for item in tests.as_array().into_iter().flatten() {
        let test = item["test"].as_str().unwrap_or_default();
        body = body + test + "() { check; }\n";
    }
    body + "check\n"
}

fn reviewed_files(prompt: &str) -> Vec<&str> {
    let Some((_, rest)) = prompt.split_once("### Hand-written files to review") else {
        return Vec::new();
    };
    rest.lines()
        .skip(1)
        .take_while(|l| !l.starts_with('#') && !l.trim().is_empty())
        .filter_map(|l| l.strip_prefix("- `")?.split_once('`').map(|(path, _)| path))
        .collect()
}

fn respond(req: &TurnRequest, faults: &Shared) -> Result<TurnOutcome, DriverError> {
    let mut faults = faults.lock().unwrap_or_else(PoisonError::into_inner);
    let ws = Path::new(&req.workspace_path);
    let io = |e: Box<dyn std::error::Error + Send + Sync>| DriverError::Protocol(e.to_string());
    let member = req.member.as_str();
    let name = member.rsplit('-').next().unwrap_or_default();
    let files = reviewed_files(&req.prompt);
    let reply = match (req.role, req.lens) {
        (RoleId::Coordinator, _) if req.prompt.contains("tool `submit_spec_brief`") => {
            faults.briefs.pop_front().unwrap_or_else(brief)
        }
        (RoleId::Coordinator, _) if req.prompt.contains("# Exception") => {
            json!({"action": "escalate", "reason": "not planned here"})
        }
        (RoleId::Coordinator, _) => faults.plans.pop_front().unwrap_or_else(plan),
        (RoleId::SpecAuthor, _) => {
            let mut tests = scenario_tests(name);
            if name == "b" && std::mem::take(&mut faults.wrong_test) {
                tests[0]["test"] = json!("test_b_0");
            }
            let path = format!("tests/{name}.sh");
            write(ws, &path, &spec_body(name, &tests)).map_err(io)?;
            json!({"test_paths": [path], "scenario_tests": tests})
        }
        (RoleId::Builder, _) if member.starts_with("fix-") => {
            let refused = req.prompt.contains("previous fix attempt did not land");
            let path = if refused {
                "src/b.txt"
            } else {
                "src/cache.txt"
            };
            write(ws, path, "done-b fixed\n").map_err(io)?;
            json!({"summary": "fixed"})
        }
        (RoleId::Builder, _) => {
            if name == "b" && std::mem::take(&mut faults.quota) {
                let mut spent = MockDriverExecutor::quota_exhausted();
                spent.usage.cost_usd = Some(0.01);
                return Ok(spent);
            }
            write(ws, &format!("src/{name}.txt"), &format!("done-{name}\n")).map_err(io)?;
            let (path, tests) = (format!("tests/{name}.sh"), scenario_tests(name));
            if !ws.join(&path).exists() {
                write(ws, &path, &spec_body(name, &tests)).map_err(io)?;
            }
            json!({"summary": "built", "scenario_tests": tests})
        }
        (RoleId::Verifier, Some(VerifierLens::PlanReview)) => json!({"verdict": "approve"}),
        (RoleId::Verifier, Some(VerifierLens::SpecReview)) => {
            json!({"correctness": "pass", "simplicity": "pass", "scope_fit": "pass", "reviewed_files": files})
        }
        (RoleId::Verifier, Some(VerifierLens::BlindJudge)) => {
            let found = member == "judge-1-1" && faults.council;
            let finding =
                json!({"severity": "P1", "file_path": "src/b.txt", "summary": "blank list"});
            let mut report = json!({"findings": if found { vec![finding] } else { vec![] }, "reviewed_files": files});
            if req.prompt.contains("Every reply must include \"quality\"") {
                report["quality"] = json!({
                    "maintainability":"approved", "reuse":"approved",
                    "regression":if found {"blocked"} else {"approved"}
                });
            }
            report
        }
        (RoleId::Verifier, Some(VerifierLens::TraceAudit)) => {
            json!({"verdicts": [{"finding_id": 1, "verdict": "confirmed", "note": "traced"}]})
        }
        _ => json!({"approved": true, "summary": "ok", "reviewed_files": files}),
    };
    let usage = UsageMetrics {
        input_tokens: 100,
        output_tokens: 10,
        cost_usd: Some(0.01),
        ..UsageMetrics::default()
    };
    let session = format!("sess-{member}");
    Ok(MockDriverExecutor::completed(
        &session,
        &reply.to_string(),
        usage,
    ))
}

impl Env {
    pub(super) async fn open() -> Res<Self> {
        let tmp = tempfile::tempdir()?;
        let (repo, home) = (tmp.path().join("repo"), tmp.path().join("hub"));
        write(
            &repo,
            ".swarm.toml",
            "[project]\njigs=[\"sh\"]\nrigour=\"standard\"\n",
        )?;
        write(&repo, ".swarm/jigs/sh/check", "#!/bin/sh\nexit 0\n")?;
        write(
            &repo,
            ".swarm/formal/Rows.tla",
            "---- MODULE Rows ----\n====\n",
        )?;
        write(&repo, ".swarm/formal/Rows.cfg", "INIT Init\n")?;
        // An ordinary Formal launch has no approved target and falls back to this script.
        executable(&repo.join(".swarm/formal/check"), "#!/bin/sh\nexit 0\n")?;
        write(&repo, "src/base.txt", "base\n")?;
        for c in "init -q -b main;config user.name O;config user.email o@e.org;config commit.gpgsign false;config core.autocrlf false;add -A;commit -q -m base".split(';') {
            git(&repo, &c.split(' ').collect::<Vec<_>>())?;
        }
        let base = git(&repo, &["rev-parse", "HEAD"])?;
        write(&home, "owner-config.toml", OWNER_CONFIG)?;
        write_fake_tlc(&home, None)?;
        let faults = Shared::default();
        let played = Arc::clone(&faults);
        let driver = Arc::new(MockDriverExecutor::with_handler(move |req| {
            respond(req, &played)
        }));
        let svc = Self::open_svc(&home, Arc::clone(&driver)).await?;
        let repo_id = svc
            .engine()
            .register_repo(&repo, None)
            .await?
            .id
            .to_string();
        let env = Self {
            _tmp: tmp,
            repo,
            home,
            repo_id,
            base,
            driver,
            faults,
            svc,
        };
        env.save_secrets()?;
        env.provision(&env.entry())?;
        Ok(env)
    }

    async fn open_svc(home: &Path, driver: Arc<MockDriverExecutor>) -> Res<Arc<AppService>> {
        let mut opts = base_engine_opts(home, vec![DriverKind::ClaudeCli, DriverKind::Acp]);
        opts.spec_test_command = Some(vec!["sh".into(), "-c".into(), TEST_CMD.into()]);
        let mut checks = ProjectCheckRegistry::new();
        checks.register(Arc::new(FormalCheck::with_toolchain(FormalToolchain {
            tlc: Some(fake_tlc_path(home)),
            ..FormalToolchain::default()
        })))?;
        let github = Arc::new(MockGithubClient::new());
        Ok(Arc::new(
            AppService::open(opts, driver, checks, github).await?,
        ))
    }

    /// Return immediately so decision reads exercise the startup race.
    pub(super) async fn restart(&mut self) -> Res<()> {
        self.svc.shutdown().await;
        self.svc = Self::open_svc(&self.home, Arc::clone(&self.driver)).await?;
        Ok(())
    }

    /// Reopens the Hub over a run whose stored snapshot is `state`.
    pub(super) async fn reopen_with(&mut self, id: &RunId, state: &RunSnapshot) -> Res<()> {
        self.svc.shutdown().await;
        let path = self.home.join("runs").join(id.as_str()).join("run.db");
        RunStore::open(path).await?.save_snapshot(state).await?;
        self.svc = Self::open_svc(&self.home, Arc::clone(&self.driver)).await?;
        Ok(())
    }

    fn policy() -> Value {
        json!({"policy_version": "v1", "max_retries": 2, "max_concurrent": 2,
               "actions": ["retry"], "minimum_rigour": "standard"})
    }

    fn save_secrets(&self) -> Res<()> {
        let responder = |name: &str| json!({"principal": name, "token": format!("{name}-tok-0123456789abcdef0123456789")});
        let path = self.home.join("secrets.json");
        let body = json!({
            "enabled": true, "workspace_id": WORKSPACE, "repo_id": self.repo_id, "proofs": [],
            "policy": Self::policy(), "dispatcher": {"principal": "engineer", "token": TOKEN},
            "responders": [responder("engineer-a"), responder("engineer-b")]
        });
        std::fs::write(&path, body.to_string())?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
        }
        Ok(())
    }

    pub(super) fn source(&self) -> Value {
        json!({
            "batch": "batch-1", "repo": self.repo_id, "base": self.base,
            "spec_revision": "spec-1", "policy_revision": "v1", "minimum_mode": "formal",
            "allowed_paths": ["src/a.txt", "tests/a.sh", "src/b.txt", "tests/b.sh"],
            "issues": {
                ISSUE_A: {"key": "EX-1", "requirements": {"A-R1": KEPT, "A-R2": ONCE}},
                ISSUE_B: {"key": "EX-2", "requirements": {"B-R1": EMPTY}}
            }
        })
    }

    /// What the owner stores under `approved_designs.apr-1`.
    pub(super) fn entry(&self) -> Value {
        let all = json!(["src/a.txt", "tests/a.sh", "src/b.txt", "tests/b.sh"]);
        json!({"source": self.source(), "design": {
            "schema": "astra-design/v1", "source": self.source(), "mode": "formal",
            "rationale": "Replay must not lose rows.", "scope": all,
            "reuse": ["src/base.txt holds the list."], "complexity": "One state owner.",
            "infrastructure": [], "non_goals": ["No new storage."],
            "steps": [
                {"owner": "rows", "paths": ["src/a.txt", "tests/a.sh"], "requires": ["A-R1", "A-R2"], "change": "Hold the row."},
                {"owner": "screen", "paths": ["src/b.txt", "tests/b.sh"], "requires": ["B-R1"], "change": "Render it."},
                {"owner": "integration reviewer", "paths": all, "requires": ["A-R1", "A-R2", "B-R1"], "change": "Review only. Compare both."}
            ],
            "proofs": proofs(), "review": "Look for a second copy of the row.",
            "stop": ["Ownership of the row changes."], "rollback": "Revert the merge.",
            "formal": {
                "proof": "TLC checks .swarm/formal/Rows.{tla,cfg}.", "red_test": "Locked first.",
                "counterexample": "Drop the row.", "route": "Admission and recovery.",
                "binding": {"A-R1": "test_keeps_row", "B-R1": "test_shows_empty"}
            }
        }})
    }

    #[cfg_attr(
        not(unix),
        allow(clippy::unnecessary_wraps, reason = "unix reads mount metadata")
    )]
    pub(super) fn inventory(&self) -> Res<Value> {
        #[cfg(unix)]
        let id = {
            use std::os::unix::fs::MetadataExt as _;
            let m = self.home.metadata()?;
            (m.dev(), m.ino())
        };
        #[cfg(not(unix))]
        let id = (0_u64, 0_u64);
        let slots = json!({"provider": 2, "xcode": 0, "simulator": 0});
        Ok(json!({
            "capacity": slots,
            "repos": {self.repo_id.as_str(): {
                "paths": ["."], "max_cost_usd": 10.0, "large_build": false, "prerequisites": [],
                "policy": Self::policy(), "mount": self.home, "mount_identity": id,
                "slots": {"provider": 1, "xcode": 0, "simulator": 0},
                "recovery": {
                    "models": ["anthropic/claude-sonnet", "antigravity/gemini-pro"],
                    "owned_paths": self.source()["allowed_paths"], "max_cost_usd": 10.0,
                    "direct_principal": "engineer", "private_inbound": "engineer-a",
                    "private_outbound": "engineer-b"
                }
            }},
            "approvals": {"apr-1": {
                "approval_ref": "apr-1", "repo_id": self.repo_id, "workspace_id": WORKSPACE,
                "policy_version": "v1", "active": true,
                "base_sha": self.base, "design_revision": "rev-1", "design_floor": "formal",
                "formal_proof": {"kind": "tla_pair", "tla_path": ".swarm/formal/Rows.tla", "cfg_path": ".swarm/formal/Rows.cfg"}
            }}
        }))
    }

    pub(super) fn save_inventory(&self, value: &Value) -> Res<()> {
        Ok(std::fs::write(
            self.home.join("resources.json"),
            value.to_string(),
        )?)
    }

    pub(super) fn with_design(&self, entry: &Value) -> Res<Value> {
        let mut all = self.inventory()?;
        all["approved_designs"] = json!({"apr-1": entry});
        all["approvals"]["apr-1"]["delivery_scope"] = json!({
            "base_sha": self.base, "policy_version": "v1", "design_revision": "rev-1",
            "issues": {ISSUE_A: ["A-R1","A-R2"], ISSUE_B: ["B-R1"]},
            "verification": {"kind": "feature"}
        });
        Ok(all)
    }

    pub(super) fn provision(&self, entry: &Value) -> Res<()> {
        self.save_inventory(&self.with_design(entry)?)
    }

    pub(super) fn context(&self, issue: &str) -> Value {
        json!({"workspace_id": WORKSPACE, "repo_id": self.repo_id, "policy_version": "v1",
               "attempt": 1, "issue_uuid": issue, "brief_revision": "rev-1",
               "base_sha": self.base, "correlation_id": "corr-1"})
    }

    /// The request not-Hermes sends today; it carries identifiers and no design content.
    pub(super) fn request(&self) -> Value {
        let mut req = self.context(ISSUE_A);
        req["title"] = json!("Rows");
        req["goal"] = json!(format!(
            "Deliver the batch. {} {GOAL_TAIL}",
            "Detail. ".repeat(200)
        ));
        req["rigour"] = json!("formal");
        req["approval_ref"] = json!("apr-1");
        req["design_revision"] = json!("rev-1");
        req["issue_requirements"] = json!({ISSUE_A: ["A-R1", "A-R2"], ISSUE_B: ["B-R1"]});
        req
    }

    pub(super) fn local(&self) -> HubMcpTarget {
        HubMcpTarget::Local(Arc::clone(&self.svc))
    }
    pub(super) async fn call(&self, name: &str, args: Value) -> Res<Value> {
        stream(
            &self.local(),
            name,
            args,
            &format!("SwarmDispatcher {TOKEN}"),
        )
        .await
    }
    pub(super) async fn admit(&self, args: Value) -> Res<RunId> {
        let out = self.call("admit_run_v1", args).await?;
        Ok(RunId::parse(out["run_id"].as_str().ok_or("not admitted")?)?)
    }
    pub(super) async fn refused(&self, args: Value) -> Res<bool> {
        let out = self.call("admit_run_v1", args).await?;
        let runs = self.svc.engine().hub().list_runs(None).await?.len();
        Ok(out.is_null() && runs == 0)
    }
    pub(super) async fn wait(&self, id: &RunId, state: RunState) -> Res<RunSnapshot> {
        let halted = |s: &RunSnapshot| s.state == RunState::Paused || s.state.is_terminal();
        let done = wait_snapshot(&self.svc, id, halted).await?.snapshot;
        assert_eq!(done.state, state, "{:?}", done.decisions);
        Ok(done)
    }
    pub(super) async fn binding(&self, id: &RunId) -> Res<Binding> {
        let id = id.clone();
        let hub = self.svc.engine().hub();
        let record = hub.execution_read(move |r| r.by_run(&id)).await?;
        Ok(record.ok_or("claim")?.binding)
    }
    pub(super) fn play(&self, faults: Faults) {
        *self.faults.lock().unwrap_or_else(PoisonError::into_inner) = faults;
    }
    pub(super) fn prompts(&self, member: &str) -> Vec<String> {
        let sent = self.driver.requests().into_iter();
        sent.filter(|r| r.member.as_str() == member)
            .map(|r| r.prompt)
            .collect()
    }
}
