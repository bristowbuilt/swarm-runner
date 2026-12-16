//! Shared E2E fixtures: a real temp git repo with a shell jig, a temp Hub home, and a
//! `MockDriverExecutor` whose handler plays every role by editing real files.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use swarm_checks::ProjectCheckRegistry;
use swarm_core::ids::RunId;
use swarm_core::ports::{DriverKind, TurnOutcome, TurnRequest};
use swarm_core::scheduler::RunSnapshot;
use swarm_core::types::{RoleId, UsageMetrics, VerifierLens};
use swarm_drivers::recovery::RecoveryPolicy;
use swarm_drivers::{DriverError, MockDriverExecutor};
use swarm_engine::{EngineManager, EngineOptions};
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
const TEST_CMD: &str = "n=0; for f in tests/*.sh; do [ -f \"$f\" ] && n=$((n+1)); done; \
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

/// Test-specific behaviour layered on the default role play.
#[derive(Clone, Default)]
pub(crate) struct Script {
    /// Cost of every turn (drives budget pauses).
    pub cost_per_turn: f64,
    /// `judge-1-1` reports one P1 in council round 1.
    pub p1_in_first_council: bool,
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
        let tmp = tempfile::tempdir()?;
        let repo = tmp.path().join("repo");
        let home = tmp.path().join("hub");
        std::fs::create_dir_all(&repo)?;
        git(&repo, &["init", "-q", "-b", "main"])?;
        for (k, v) in [
            ("user.name", "Owner"),
            ("user.email", "owner@example.com"),
            ("commit.gpgsign", "false"),
        ] {
            git(&repo, &["config", k, v])?;
        }
        write(&repo, ".swarm.toml", "[project]\njigs = [\"sh\"]\n")?;
        write(&repo, ".swarm/jigs/sh/check", JIG)?;
        write(&repo, "src/base.txt", "base\n")?;
        commit_all(&repo, "initial")?;
        let config = home.join("owner-config.toml");
        write(
            &home,
            "owner-config.toml",
            if two_families {
                TWO_FAMILIES
            } else {
                ONE_FAMILY
            },
        )?;
        let mock = Arc::new(MockDriverExecutor::with_handler(move |req| {
            respond(req, &script)
        }));
        let engine = open_engine(&home, &config, Arc::clone(&mock)).await?;
        let repo_entry = engine.register_repo(&repo).await?;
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
    Ok(EngineManager::open(opts, mock, ProjectCheckRegistry::new()).await?)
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

/// Kickoff goals carry `tickets: a1 a2:flag a3:conflict`; each ticket owns `src/<id>.*`.
fn plan(prompt: &str) -> String {
    let line = prompt
        .lines()
        .find_map(|l| l.trim().strip_prefix("tickets:"))
        .unwrap_or("t1");
    let tickets: Vec<String> = line
        .split_whitespace()
        .map(|tok| {
            let (id, mode) = tok.split_once(':').unwrap_or((tok, "plain"));
            format!(
                r#"{{"id":"{id}","title":"Ticket {id}","goal":"MODE:{mode} build {id}","owned_paths":["src/{id}.*"]}}"#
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
    std::fs::write(src.join(format!("{id}.txt")), format!("done-{id}\n")).map_err(io)
}

/// Plays every role.
pub(crate) fn respond(req: &TurnRequest, script: &Script) -> Result<TurnOutcome, DriverError> {
    let member = req.member.as_str();
    let ws = Path::new(&req.workspace_path);
    let text = match (req.role, req.lens) {
        (RoleId::Coordinator, _) => plan(&req.prompt),
        (RoleId::SpecAuthor, _) => {
            let id = member.trim_start_matches("spec-");
            let body =
                format!("check() {{ grep -q \"$2\" \"$1\"; }}\ncheck src/{id}.txt done-{id}\n");
            write(ws, &format!("tests/{id}.sh"), &body).map_err(io)?;
            format!(r#"{{"test_paths":["tests/{id}.sh"]}}"#)
        }
        (RoleId::Builder, _) if member.starts_with("fix-") => {
            write(ws, "src/fix.txt", "fixed\n").map_err(io)?;
            r#"{"summary":"fixed the P1"}"#.to_owned()
        }
        (RoleId::Builder, _) => {
            build(req, member.trim_start_matches("build-"))?;
            r#"{"summary":"built"}"#.to_owned()
        }
        (RoleId::Verifier, Some(VerifierLens::SpecReview)) => {
            r#"{"correctness":"pass","simplicity":"pass","scope_fit":"pass"}"#.to_owned()
        }
        (RoleId::Verifier, Some(VerifierLens::BlindJudge)) => {
            if script.p1_in_first_council && member == "judge-1-1" {
                r#"{"findings":[{"severity":"P1","file_path":"src/fix.txt","summary":"missing fix"}]}"#
                    .to_owned()
            } else {
                r#"{"findings":[]}"#.to_owned()
            }
        }
        (RoleId::Verifier, Some(VerifierLens::TraceAudit)) => {
            r#"{"verdicts":[{"finding_id":1,"verdict":"confirmed","note":"traced"}]}"#.to_owned()
        }
        (RoleId::Verifier, _) => r#"{"approved":true,"summary":"looks right"}"#.to_owned(),
        (RoleId::Scout, _) => "{}".to_owned(),
    };
    Ok(reply(req, script, &text))
}
