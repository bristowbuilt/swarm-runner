//! Shared E2E fixtures: a real temp git repo with a shell jig, a temp Hub home, and a
//! `MockDriverExecutor` whose handler plays every role by editing real files.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use swarm_checks::{FormalCheck, ProjectCheckRegistry};
use swarm_core::ids::{RepoId, RunId};
use swarm_core::ports::{DriverKind, TurnOutcome, TurnRequest};
use swarm_core::scheduler::RunSnapshot;
use swarm_core::types::{Rigour, RoleId, UsageMetrics, VerifierLens};
use swarm_drivers::recovery::RecoveryPolicy;
use swarm_drivers::{DriverError, MockDriverExecutor};
use swarm_engine::{EngineManager, EngineOptions, LaunchSpec};
use swarm_store::HubRepoEntry;
use tempfile::TempDir;

pub(crate) type Res<T> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

/// Generous: every turn is instant, but checks and git really run.
pub(crate) const WAIT: Duration = Duration::from_secs(120);

/// Fails the fast/full check when two `src/*.flag` files coexist or a conflict marker exists.
const JIG: &str = "#!/bin/sh\n\
flags=$(ls src/*.flag 2>/dev/null | wc -l)\n\
if [ \"$flags\" -ge 2 ]; then echo \"incompatible flags: $flags\"; exit 1; fi\n\
if grep -rq '^<<<<<<<' src 2>/dev/null; then echo 'conflict markers'; exit 1; fi\n\
exit 0\n";

/// Runs every `tests/*.sh` and prints TAP.
pub(crate) const TEST_CMD: &str = "n=0; for f in tests/*.sh; do [ -f \"$f\" ] && n=$((n+1)); done; \
echo \"1..$n\"; i=0; rc=0; for f in tests/*.sh; do [ -f \"$f\" ] || continue; i=$((i+1)); \
if sh \"$f\" >/dev/null 2>&1; then echo \"ok $i\"; else echo \"not ok $i\"; rc=1; fi; done; exit $rc";

const TWO_FAMILIES: &str = "[sandbox]\nmode = \"off\"\n\n\
[models.default]\ndriver = \"claude_cli\"\nprovider = \"anthropic\"\nmodel = \"claude-sonnet\"\n\n\
[models.roles.verifier]\ndriver = \"acp\"\nprovider = \"antigravity\"\nmodel = \"gemini-pro\"\n";

const ONE_FAMILY: &str = "[sandbox]\nmode = \"off\"\n\n\
[models.default]\ndriver = \"claude_cli\"\nprovider = \"anthropic\"\nmodel = \"claude-sonnet\"\n";

pub(crate) fn git(dir: &Path, args: &[&str]) -> Res<String> {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .stdin(Stdio::null())
        .output()?;
    if !out.status.success() {
        return Err(format!("git {args:?}: {}", String::from_utf8_lossy(&out.stderr)).into());
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

pub(crate) fn write(dir: &Path, rel: &str, body: &str) -> Res<()> {
    let path = dir.join(rel);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(path, body)?;
    Ok(())
}

pub(crate) fn commit_all(dir: &Path, msg: &str) -> Res<()> {
    git(dir, &["add", "-A"])?;
    git(dir, &["commit", "-q", "-m", msg])?;
    Ok(())
}

/// A launch of `goal` (tickets in the `tickets:` line) on `repo`.
pub(crate) fn spec(
    repo: &RepoId,
    title: &str,
    goal: &str,
    rigour: Rigour,
    max_cost_usd: Option<f64>,
) -> LaunchSpec {
    LaunchSpec {
        repo_id: repo.clone(),
        title: title.to_owned(),
        goal: goal.to_owned(),
        rigour,
        max_cost_usd,
        opt_in_flags: std::collections::BTreeSet::new(),
        models: None,
    }
}

/// Test-specific behaviour layered on the default role play.
#[derive(Clone, Default)]
pub(crate) struct Script {
    /// Cost of every turn (drives budget pauses).
    pub cost_per_turn: f64,
    /// `judge-1-1` reports one P1 in council round 1.
    pub p1_in_first_council: bool,
    /// The first diff review of each ticket answers in prose (no JSON).
    pub garbled_first_review: bool,
    /// Commits a passing `.swarm/bench/check` on the base.
    pub bench_on_base: bool,
    /// `(member, MCP token)` of every turn, read from the member's MCP config.
    pub tokens: Arc<Mutex<Vec<(String, String)>>>,
    /// Diff review rejects `t1` until `@coordinator` answers `ReviewRoundsExceeded` with
    /// `respec_ticket` and this reason; the second spec-author turn writes a v2 spec.
    pub respec_reason: Option<&'static str>,
    /// `(tests/<id>.sh exists, src/<id>.txt exists)` as each spec-author turn found them.
    pub spec_views: Arc<Mutex<Vec<(bool, bool)>>>,
    /// `@coordinator` answers a failed final check by appending a ticket with this id (after
    /// a pause, so sibling final checks report first).
    pub final_fix: Option<&'static str>,
    /// `VerifierLens::PlanReview` returns `Revise` with this feedback once.
    pub revise_plan_feedback: Option<&'static str>,
    /// Optional `blocking` field emitted with `revise_plan_feedback`.
    pub revise_plan_blocking: Option<bool>,
}

/// The MCP token in the config file a turn was handed.
fn turn_token(req: &TurnRequest) -> Option<String> {
    let path = req.env.get(swarm_drivers::mcp::MCP_CONFIG_ENV)?;
    let doc: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()?;
    doc["mcpServers"]["swarm"]["env"]["SWARM_MCP_TOKEN"]
        .as_str()
        .map(str::to_owned)
}

/// One engine on a fresh repo and Hub home.
pub(crate) struct Harness {
    _tmp: TempDir,
    pub repo: PathBuf,
    pub home: PathBuf,
    pub mock: Arc<MockDriverExecutor>,
    pub engine: EngineManager,
    pub repo_entry: HubRepoEntry,
}

impl Harness {
    pub(crate) async fn new(two_families: bool, script: Script) -> Res<Self> {
        Self::with_checks(two_families, script, ProjectCheckRegistry::new()).await
    }

    pub(crate) async fn with_checks(
        two_families: bool,
        script: Script,
        checks: ProjectCheckRegistry,
    ) -> Res<Self> {
        let bench = script.bench_on_base;
        let handler = move |req: &TurnRequest| respond(req, &script);
        let h = Self::with_handler(two_families, checks, handler, |_| {}).await?;
        if bench {
            write(&h.repo, ".swarm/bench/check", "#!/bin/sh\nexit 0\n")?;
            commit_all(&h.repo, "bench")?;
        }
        Ok(h)
    }

    /// As [`Self::with_checks`], with every turn answered by `handler` (which may wrap
    /// [`respond`]) and `tweak` applied to the engine options.
    pub(crate) async fn with_handler(
        two_families: bool,
        mut checks: ProjectCheckRegistry,
        handler: impl Fn(&TurnRequest) -> Result<TurnOutcome, DriverError> + Send + Sync + 'static,
        tweak: impl FnOnce(&mut EngineOptions),
    ) -> Res<Self> {
        if checks.get("formal").is_none() {
            checks.register(Arc::new(FormalCheck::default()))?;
        }
        let tmp = tempfile::tempdir()?;
        let repo = tmp.path().join("repo");
        let home = tmp.path().join("hub");
        std::fs::create_dir_all(&repo)?;
        git(&repo, &["init", "-q", "-b", "main"])?;
        for (k, v) in [
            ("user.name", "Owner"),
            ("user.email", "owner@example.com"),
            ("commit.gpgsign", "false"),
            ("core.autocrlf", "false"),
        ] {
            git(&repo, &["config", k, v])?;
        }
        write(&repo, ".swarm.toml", "[project]\njigs = [\"sh\"]\n")?;
        write(&repo, ".swarm/jigs/sh/check", JIG)?;
        write(&repo, ".swarm/formal/check", "#!/bin/sh\nexit 0\n")?;
        write(&repo, "src/base.txt", "base\n")?;
        commit_all(&repo, "initial")?;
        let config = home.join("owner-config.toml");
        let cfg = if two_families {
            TWO_FAMILIES
        } else {
            ONE_FAMILY
        };
        write(&home, "owner-config.toml", cfg)?;
        let mock = Arc::new(MockDriverExecutor::with_handler(handler));
        let mut opts = engine_options(&home, &config);
        tweak(&mut opts);
        let engine = EngineManager::open(opts, Arc::clone(&mock) as _, checks).await?;
        let repo_entry = engine.register_repo(&repo, None).await?;
        Ok(Self {
            _tmp: tmp,
            repo,
            home,
            mock,
            engine,
            repo_entry,
        })
    }

    /// Requests of `role` seen so far.
    pub(crate) fn requests_of(&self, role: RoleId) -> Vec<TurnRequest> {
        self.mock
            .requests()
            .into_iter()
            .filter(|r| r.role == role)
            .collect()
    }

    /// Polls the snapshot until `pred` holds.
    pub(crate) async fn wait_until(
        &self,
        run: &RunId,
        pred: impl Fn(&RunSnapshot) -> bool,
    ) -> Res<RunSnapshot> {
        let start = Instant::now();
        loop {
            let snap = self.engine.snapshot(run).await?;
            if pred(&snap) {
                return Ok(snap);
            }
            if start.elapsed() > WAIT {
                return Err(format!("timed out; state {:?}", snap.state).into());
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
}

/// An engine over `home` with a fixed driver set and fast recovery.
pub(crate) async fn open_engine(
    home: &Path,
    config: &Path,
    mock: Arc<MockDriverExecutor>,
) -> Res<EngineManager> {
    let opts = engine_options(home, config);
    Ok(EngineManager::open(opts, mock, ProjectCheckRegistry::new()).await?)
}

/// The options `open_engine` uses.
pub(crate) fn engine_options(home: &Path, config: &Path) -> EngineOptions {
    let mut opts = EngineOptions::new(home);
    opts.global_config_path = Some(config.to_path_buf());
    opts.available_drivers = Some(vec![DriverKind::ClaudeCli, DriverKind::Acp]);
    opts.turn_timeout = Duration::from_secs(30);
    opts.check_timeout = Duration::from_secs(60);
    opts.recovery = RecoveryPolicy {
        retry_backoff: Duration::from_millis(5),
        rate_limit_backoff: Duration::from_millis(5),
        max_rate_limit_retries: 1,
    };
    opts.spec_test_command = Some(vec!["sh".to_owned(), "-c".to_owned(), TEST_CMD.to_owned()]);
    opts.mcp_bridge_command = Some(vec!["/bin/false".to_owned()]);
    opts
}

fn usage(cost: f64) -> UsageMetrics {
    UsageMetrics {
        input_tokens: 100,
        output_tokens: 10,
        cost_usd: (cost > 0.0).then_some(cost),
        ..UsageMetrics::default()
    }
}

fn reply(req: &TurnRequest, script: &Script, text: &str) -> TurnOutcome {
    let session = req
        .session_id
        .clone()
        .unwrap_or_else(|| format!("sess-{}", req.member));
    MockDriverExecutor::completed(&session, text, usage(script.cost_per_turn))
}

/// Kickoff goals carry `tickets: a1 a2:flag a3:conflict`; each ticket owns `src/<id>.*` and
/// its spec test `tests/<id>.sh` (a `bench` ticket also owns `.swarm/bench/**`). A goal with
/// `kickoff: refuse` never gets a plan; exceptions are always escalated.
fn plan(prompt: &str) -> String {
    if prompt.contains("# Exception") {
        return r#"{"action":"escalate","reason":"mock coordinator escalates"}"#.to_owned();
    }
    if prompt.contains("kickoff: refuse") {
        return "I would rather not plan this.".to_owned();
    }
    if prompt.contains("tool `submit_spec_brief`") {
        return crate::support::spec_brief_json();
    }
    let find = |p: &str| prompt.lines().find_map(|l| l.trim().strip_prefix(p));
    let revised = prompt.contains("Cross-family plan review requested 1 revision");
    let line = revised
        .then(|| find("revised:"))
        .flatten()
        .or_else(|| find("tickets:"))
        .unwrap_or("t1");
    let tickets: Vec<String> = line
        .split_whitespace()
        .map(|tok| {
            let (id, mode) = tok.split_once(':').unwrap_or((tok, "plain"));
            let bench = if mode == "bench" {
                r#",".swarm/bench/**""#
            } else {
                ""
            };
            format!(
                r#"{{"id":"{id}","title":"Ticket {id}","goal":"MODE:{mode} build {id}","owned_paths":["src/{id}.*","tests/{id}.sh"{bench}],"covers_requirements":["R1"],"must_haves":["must-{id}-1","must-{id}-2"],"acceptance_scenarios":["scenario-{id}-happy","scenario-{id}-offline","scenario-{id}-nav"]}}"#
            )
        })
        .collect();
    format!(r#"{{"tickets":[{}]}}"#, tickets.join(","))
}

fn io(err: impl std::fmt::Display) -> DriverError {
    DriverError::Protocol(format!("mock fs: {err}"))
}

/// Builder work: plain, flag (incompatible with another flag) or conflict (drifts run-root once).
fn build(req: &TurnRequest, id: &str) -> Result<(), DriverError> {
    let ws = Path::new(&req.workspace_path);
    let src = ws.join("src");
    std::fs::create_dir_all(&src).map_err(io)?;
    if req.prompt.contains("MODE:flag") {
        let own = src.join(format!("{id}.flag"));
        let other = std::fs::read_dir(&src).map_err(io)?.flatten().any(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            Path::new(&name).extension().is_some_and(|x| x == "flag")
                && name != format!("{id}.flag")
        });
        if other {
            if own.exists() {
                std::fs::remove_file(&own).map_err(io)?;
            }
            return std::fs::write(src.join(format!("{id}.txt")), format!("done-{id}\n"))
                .map_err(io);
        }
        return std::fs::write(own, "flag\n").map_err(io);
    }
    if req.prompt.contains("MODE:stray") {
        write(ws, &format!("other/{id}.txt"), "outside\n").map_err(io)?;
    }
    if req.prompt.contains("MODE:delspec") {
        let spec = ws.join("tests").join(format!("{id}.sh"));
        if spec.exists() {
            std::fs::remove_file(spec).map_err(io)?;
        }
    }
    if req.prompt.contains("MODE:bench") {
        write(ws, ".swarm/bench/data.txt", "faster\n").map_err(io)?;
    }
    if req.prompt.contains("MODE:conflict") {
        let file = src.join(format!("{id}.txt"));
        let run_root = ws
            .parent()
            .and_then(Path::parent)
            .map(|d| d.join("run-root"))
            .ok_or_else(|| io("no run dir"))?;
        let drift = run_root.join("src").join(format!("{id}.txt"));
        if !drift.exists() {
            // Out-of-band run-root advance on the same file: the merge must conflict.
            std::fs::write(&drift, "drift\n").map_err(io)?;
            commit_all(&run_root, "drift").map_err(io)?;
            return std::fs::write(file, "ticket\n").map_err(io);
        }
        return std::fs::write(file, format!("done-{id}\n")).map_err(io);
    }
    crate::support::maybe_write_scenario_test(req, ws, id)?;
    std::fs::write(src.join(format!("{id}.txt")), format!("done-{id}\n")).map_err(io)
}

fn spec_author_reply(ws: &Path, member: &str, script: &Script) -> Result<String, DriverError> {
    let id = member.trim_start_matches("spec-");
    let spec = format!("tests/{id}.sh");
    let view = (
        ws.join(&spec).exists(),
        ws.join(format!("src/{id}.txt")).exists(),
    );
    let mut views = script
        .spec_views
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    views.push(view);
    let version = if views.len() > 1 { "# v2\n" } else { "" };
    write(ws, &spec, &crate::support::scenario_test_body(id, version)).map_err(io)?;
    Ok(serde_json::json!({"test_paths":[spec],"scenario_tests":crate::support::scenario_tests_json(id)}).to_string())
}

/// Plays every role.
pub(crate) fn respond(req: &TurnRequest, script: &Script) -> Result<TurnOutcome, DriverError> {
    let member = req.member.as_str();
    if let Some(token) = turn_token(req) {
        let mut tokens = script.tokens.lock().unwrap_or_else(PoisonError::into_inner);
        tokens.push((member.to_owned(), token));
    }
    let ws = Path::new(&req.workspace_path);
    let text = match (req.role, req.lens) {
        (RoleId::Coordinator, _) if req.prompt.contains("review_rounds_exceeded") => {
            match script.respec_reason {
                Some(reason) => serde_json::json!({
                    "action": "respec_ticket",
                    "ticket_id": "t1",
                    "reason": reason,
                })
                .to_string(),
                None => plan(&req.prompt),
            }
        }
        (RoleId::Coordinator, _) if req.prompt.contains("final_check_failed") => {
            match script.final_fix {
                Some(id) => {
                    std::thread::sleep(Duration::from_millis(500));
                    serde_json::json!({
                        "action": "append_tickets",
                        "tickets": [{
                            "id": id,
                            "title": "Fix",
                            "goal": format!("MODE:plain build {id}"),
                            "owned_paths": [format!("src/{id}.*")],
                        }],
                    })
                    .to_string()
                }
                None => plan(&req.prompt),
            }
        }
        (RoleId::Coordinator, _) => plan(&req.prompt),
        (RoleId::SpecAuthor, _) => spec_author_reply(ws, member, script)?,
        (RoleId::Builder, _) if member.starts_with("fix-") => {
            write(ws, "src/fix.txt", "fixed\n").map_err(io)?;
            r#"{"summary":"fixed the P1"}"#.to_owned()
        }
        (RoleId::Builder, _) => {
            let id = member.trim_start_matches("build-");
            build(req, id)?;
            serde_json::json!({"summary":"built","scenario_tests":crate::support::scenario_tests_json(id)}).to_string()
        }
        (RoleId::Verifier, Some(VerifierLens::PlanReview)) => match script.revise_plan_feedback {
            Some(feedback) => {
                let mut v = serde_json::json!({ "verdict": "revise", "feedback": feedback });
                if let Some(b) = script.revise_plan_blocking {
                    v["blocking"] = serde_json::json!(b);
                }
                v.to_string()
            }
            None => r#"{"verdict":"approve"}"#.to_owned(),
        },
        (RoleId::Verifier, Some(VerifierLens::SpecReview)) => serde_json::json!({
            "correctness": "pass",
            "simplicity": "pass",
            "scope_fit": "pass",
            "reviewed_files": manifest_review_files(&req.prompt),
        })
        .to_string(),
        (RoleId::Verifier, Some(VerifierLens::BlindJudge)) => {
            let findings = if script.p1_in_first_council && member == "judge-1-1" {
                serde_json::json!([{"severity": "P1", "file_path": "src/fix.txt", "summary": "missing fix"}])
            } else {
                serde_json::json!([])
            };
            serde_json::json!({ "findings": findings, "reviewed_files": manifest_review_files(&req.prompt) }).to_string()
        }
        (RoleId::Verifier, Some(VerifierLens::TraceAudit)) => {
            r#"{"verdicts":[{"finding_id":1,"verdict":"confirmed","note":"traced"}]}"#.to_owned()
        }
        (RoleId::Verifier, _)
            if script.garbled_first_review
                && !req.prompt.contains("previous reply was rejected") =>
        {
            "Looks right to me {} - ship it.".to_owned()
        }
        (RoleId::Verifier, _)
            if script.respec_reason.is_some()
                && script
                    .spec_views
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .len()
                    < 2 =>
        {
            r#"{"approved":false,"summary":"the locked spec cannot be satisfied"}"#.to_owned()
        }
        (RoleId::Verifier, _) => serde_json::json!({
            "approved": true,
            "summary": "looks right",
            "reviewed_files": manifest_review_files(&req.prompt),
        })
        .to_string(),
    };
    Ok(reply(req, script, &text))
}

pub(crate) use crate::support::manifest_review_files;
