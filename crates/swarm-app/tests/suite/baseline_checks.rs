//! Real-path baseline check, red-baseline inheritance, cache reuse, and declared-environment
//! drills through the real `AppService`, `RunManager`, `CheckRunner`, `CheckCache`,
//! `swarm-sandbox`, `LiveDriverExecutor`, and SQLite stores. Only the agent CLI is a stand-in
//! shell script.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use swarm_core::controls::Actor;

use swarm_app::{
    AppQueryResult, AppService, LaunchRunRequest, RegisterRepoRequest, ResolveDecisionRequest,
    StepRecord,
};
use swarm_checks::ProjectCheckRegistry;
use swarm_core::baseline::{BASELINE_PROCEED_CHOICE, BASELINE_RED_GATE_ID, BASELINE_RERUN_CHOICE};
use swarm_core::gates::{DecisionCard, DecisionKind, ProofKind};
use swarm_core::ids::{RepoId, RunId};
use swarm_core::ports::{AppQuery, CheckStatus, DriverKind};
use swarm_core::scheduler::{PauseReason, RunState};
use swarm_core::types::Rigour;
use swarm_drivers::LiveDriverExecutor;
use swarm_drivers::recovery::RecoveryPolicy;
use swarm_engine::EngineOptions;
use swarm_github::MockGithubClient;

use crate::common::{Res, WAIT, git, write};

/// Stand-in `pi --mode rpc` that logs coordinator prompts, records env vars it observed, and
/// optionally writes a bug marker on build #1 (`<drill>/inject_bug_once`).
fn stand_in(drill: &Path) -> String {
    format!(
        r#"#!/bin/sh
drill='{drill}'; sid="drill-$$"; n=0
printf 'LEAKED=%s\nALLOWED=%s\n' "${{CARGO_PKG_NAME:-}}" "${{CARGO_MANIFEST_DIR:-}}" >> "$drill/agent-env.txt"
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":"\([^"]*\)".*/\1/p')
  case "$line" in
    *'"type":"get_state"'*)
      printf '{{"type":"response","id":"%s","command":"get_state","success":true,"data":{{"sessionId":"%s"}}}}\n' "$id" "$sid" ;;
    *'"type":"new_session"'*|*'"type":"switch_session"'*)
      printf '{{"type":"response","id":"%s","success":true}}\n' "$id" ;;
    *'"type":"prompt"'*)
      n=$((n+1))
      printf '{{"type":"response","id":"%s","command":"prompt","success":true}}\n' "$id"
      case "$line" in
        *'final_check_failed'*)
          kind=exception
          printf '%s\n' "$line" >> "$drill/exception-prompts.txt"
          reply='{{\"action\":\"append_tickets\",\"summary\":\"fix new regression\",\"tickets\":[{{\"id\":\"fix1\",\"title\":\"Fix regression\",\"goal\":\"remove new bug\",\"owned_paths\":[\"src/*\"]}}]}}' ;;
        *'tool `submit_plan_review`'*) kind=plan_review; reply='{{\"verdict\":\"approve\"}}' ;;
        *'tool `submit_plan`'*)
          kind=plan
          printf '%s\n' "$line" >> "$drill/plan-prompts.txt"
          reply='{{\"tickets\":[{{\"id\":\"t1\",\"title\":\"T1\",\"goal\":\"build t1\",\"owned_paths\":[\"src/*\"]}}]}}' ;;
        *'tool `submit_build`'*)
          kind=build
          if [ -f "$drill/inject_bug_once" ]; then
            rm -f "$drill/inject_bug_once"
            echo "bug" > "src/new_bug.txt"
          else
            rm -f "src/new_bug.txt"
            echo "ok $n" > "src/work-$n.txt"
          fi
          reply='{{\"summary\":\"built\"}}' ;;
        *'tool `submit_diff_signoff`'*) kind=signoff; reply='{{\"approved\":true,\"summary\":\"ok\",\"reviewed_files\":[\"src/work-1.txt\",\"src/work-2.txt\",\"src/work-3.txt\",\"src/new_bug.txt\"]}}' ;;
        *'tool `submit_blind_findings`'*) kind=judge; reply='{{\"findings\":[],\"reviewed_files\":[\"src/work-1.txt\",\"src/work-2.txt\",\"src/work-3.txt\",\"src/new_bug.txt\"]}}' ;;
        *) kind=other; reply='{{}}' ;;
      esac
      echo "$kind" >> "$drill/turns.log"
      printf '{{"type":"message_end","message":{{"role":"assistant","content":[{{"type":"text","text":"%s"}}],"usage":{{"input":5,"output":3}}}}}}\n' "$reply"
      printf '{{"type":"agent_end","messages":[]}}\n' ;;
  esac
done
"#,
        drill = drill.display()
    )
}

struct BaselineDrill {
    _tmp: tempfile::TempDir,
    dir: PathBuf,
    tools: PathBuf,
    repo_id: RepoId,
    service: AppService,
}

impl BaselineDrill {
    async fn new(jig: &str, passthrough: &[&str]) -> Res<Self> {
        Self::with_repo(Some(jig), passthrough).await
    }

    async fn with_repo(custom_jig: Option<&str>, passthrough: &[&str]) -> Res<Self> {
        let tmp = tempfile::tempdir()?;
        let dir = tmp.path().to_path_buf();
        let (repo, home, tools) = (dir.join("repo"), dir.join("hub"), dir.join("tools"));
        std::fs::create_dir_all(&repo)?;
        std::fs::create_dir_all(&tools)?;
        git(&repo, &["init", "-q", "-b", "main"])?;
        for (k, v) in [
            ("user.name", "Owner"),
            ("user.email", "owner@example.com"),
            ("commit.gpgsign", "false"),
        ] {
            git(&repo, &["config", k, v])?;
        }
        if let Some(jig) = custom_jig {
            write(&repo, ".swarm.toml", "[project]\njigs = [\"sh\"]\n")?;
            write(&repo, ".swarm/jigs/sh/check", jig)?;
        } else {
            write(&repo, ".swarm.toml", "[project]\njigs = [\"python\"]\n")?;
            write(&repo, "pyproject.toml", "[project]\nname = \"demo\"\n")?;
        }
        write(&repo, "src/base.txt", "base\n")?;
        git(&repo, &["add", "-A"])?;
        git(&repo, &["commit", "-q", "-m", "initial"])?;

        executable(&tools.join("drill-pi"), &stand_in(&dir))?;
        let pass_toml = passthrough
            .iter()
            .map(|k| format!("\"{k}\""))
            .collect::<Vec<_>>()
            .join(", ");
        let model = |table: &str, provider: &str, name: &str| {
            format!(
                "[models.{table}]\ndriver = \"pi_rpc\"\nprovider = \"{provider}\"\nmodel = \"{name}\"\ncommand = [\"drill-pi\"]\n\n"
            )
        };
        let config = format!(
            "[sandbox]\nmode = \"off\"\n\n\
             [env]\npath = [\"{}\"]\npassthrough = [{pass_toml}]\n\n{}{}",
            tools.display(),
            model("default", "deepseek", "deepseek-v3"),
            model("roles.verifier", "google", "gemini-pro"),
        );
        write(&home, "owner-config.toml", &config)?;
        let mut opts = EngineOptions::new(&home);
        opts.global_config_path = Some(home.join("owner-config.toml"));
        opts.available_drivers = Some(vec![DriverKind::PiRpc]);
        opts.check_timeout = Duration::from_secs(60);
        opts.recovery = RecoveryPolicy {
            retry_backoff: Duration::from_millis(5),
            rate_limit_backoff: Duration::from_millis(5),
            max_rate_limit_retries: 1,
        };
        opts.mcp_bridge_command = Some(vec!["/bin/false".to_owned()]);
        let service = AppService::open(
            opts,
            Arc::new(LiveDriverExecutor::default()),
            ProjectCheckRegistry::new(),
            Arc::new(MockGithubClient::new()),
        )
        .await?;
        let repo_id = service
            .register_repo(
                RegisterRepoRequest {
                    path: repo.to_string_lossy().into_owned(),
                    name: None,
                },
                Actor::Owner,
            )
            .await?
            .id;
        Ok(Self {
            _tmp: tmp,
            dir,
            tools,
            repo_id,
            service,
        })
    }

    async fn launch(&self, rigour: Rigour) -> Res<RunId> {
        let launch = LaunchRunRequest {
            repo_id: self.repo_id.clone(),
            title: "baseline-drill".to_owned(),
            goal: "build t1".to_owned(),
            rigour,
            max_cost_usd: None,
            opt_in_flags: BTreeSet::new(),
        };
        Ok(self.service.launch_run(launch, Actor::Owner).await?.run_id)
    }

    async fn settle(&self, run: &RunId, want: RunState) -> Res<()> {
        let start = Instant::now();
        loop {
            let state = self.service.run_snapshot(run).await?.snapshot.state;
            if state == want {
                return Ok(());
            }
            if start.elapsed() > WAIT || matches!(state, RunState::Completed | RunState::Cancelled)
            {
                return Err(format!("run is {state:?}, wanted {want:?}").into());
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    async fn pending_card(&self, run: &RunId) -> Res<DecisionCard> {
        let snap = self.service.run_snapshot(run).await?.snapshot;
        assert_eq!(snap.pause_reason, Some(PauseReason::EnvironmentFault));
        let [card] = snap.decisions.as_slice() else {
            return Err(format!("expected one card, got {:?}", snap.decisions).into());
        };
        Ok(card.clone())
    }

    async fn resolve(&self, run: &RunId, card: &DecisionCard, choice: Option<&str>) -> Res<()> {
        let req = ResolveDecisionRequest {
            approved: true,
            choice: choice.map(ToOwned::to_owned),
            ..ResolveDecisionRequest::default()
        };
        self.service
            .resolve_decision(run, &card.id, req, Actor::Owner)
            .await?;
        Ok(())
    }
}

fn executable(path: &Path, body: &str) -> Res<()> {
    std::fs::write(path, body)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))?;
    }
    Ok(())
}

/// Real-incident drill: a check script exits 1 (not 2) because a required tool (`fake-cargo-sqlx`)
/// is absent. The baseline catches it BEFORE any agent turn is spent, quotes the real output on
/// the pause card, and once the tool is provided and the card approved, re-runs and starts.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn baseline_catches_script_exiting_1_for_missing_tool_then_starts_once_installed() -> Res<()>
{
    let jig = "#!/bin/sh\n\
               if ! command -v fake-cargo-sqlx >/dev/null 2>&1; then\n\
                 echo 'error: fake-cargo-sqlx is required for SQL check'\n\
                 exit 1\n\
               fi\n\
               exit 0\n";
    let d = BaselineDrill::new(jig, &[]).await?;

    let run = d.launch(Rigour::Fast).await?;
    d.settle(&run, RunState::Paused).await?;

    assert!(
        !d.dir.join("turns.log").exists(),
        "no agent CLI may run before the baseline clears"
    );
    let AppQueryResult::Steps(resp) = d
        .service
        .query(AppQuery::InspectSteps {
            run_id: run.clone(),
            step_id: None,
        })
        .await?
    else {
        return Err("expected Steps result".into());
    };
    assert!(
        !resp
            .steps
            .iter()
            .any(|s| matches!(s, StepRecord::Turn { .. })),
        "zero turn records before baseline clears"
    );
    let card = d.pending_card(&run).await?;
    assert_eq!(card.kind, DecisionKind::EnvironmentFault);
    assert_eq!(card.gate_id.as_deref(), Some(BASELINE_RED_GATE_ID));
    assert!(
        card.body
            .contains("fake-cargo-sqlx is required for SQL check"),
        "real check output must be quoted on the baseline card: {}",
        card.body
    );
    assert!(
        card.body.contains("declared environment")
            && card.body.contains("PATH")
            && card.body.contains("[env].passthrough"),
        "baseline card must explain declared env, list env_keys, and point at [env].passthrough: {}",
        card.body
    );
    assert_eq!(
        card.options,
        vec![
            BASELINE_RERUN_CHOICE.to_owned(),
            BASELINE_PROCEED_CHOICE.to_owned(),
            "Cancel Run".to_owned(),
        ]
    );
    let Some(StepRecord::Proof {
        proof: first_proof, ..
    }) = resp.steps.first()
    else {
        return Err(format!("expected baseline proof step, got {:?}", resp.steps).into());
    };
    assert!(first_proof.env_keys.iter().any(|k| k == "PATH"));

    executable(&d.tools.join("fake-cargo-sqlx"), "#!/bin/sh\nexit 0\n")?;
    d.resolve(&run, &card, Some(BASELINE_RERUN_CHOICE)).await?;
    d.settle(&run, RunState::Completed).await?;
    assert!(
        d.dir.join("turns.log").exists(),
        "run must start and execute agent turns after baseline turns green"
    );
    d.service.shutdown().await;
    Ok(())
}

/// Red-baseline drill: a repo failing on the untouched base pauses before any agent turn. After
/// proceeding with known failures: coordinator receives them, snapshot exposes them for the
/// blind judge brief, an identical final failure is reported as inherited with no fix ticket,
/// and a new failure introduced by a builder still opens a fix ticket.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn red_baseline_proceed_inherits_same_failure_and_catches_new_failure() -> Res<()> {
    let d = BaselineDrill::with_repo(None, &[]).await?;
    executable(
        &d.tools.join("pytest"),
        "#!/bin/sh\n\
         echo 'FAILED tests/test_base.py::test_legacy_broken - AssertionError'\n\
         if [ -f src/new_bug.txt ]; then\n\
           echo 'FAILED tests/test_feat.py::test_new_regression - AssertionError'\n\
           echo '2 failed in 0.01s'\n\
         else\n\
           echo '1 failed in 0.01s'\n\
         fi\n\
         exit 1\n",
    )?;

    // Run 1: no new failure -> inherited from baseline, zero fix tickets.
    let run1 = d.launch(Rigour::Fast).await?;
    d.settle(&run1, RunState::Paused).await?;
    assert!(!d.dir.join("turns.log").exists());
    let card1 = d.pending_card(&run1).await?;
    assert!(card1.body.contains("test_legacy_broken"));
    d.resolve(&run1, &card1, Some(BASELINE_PROCEED_CHOICE))
        .await?;
    d.settle(&run1, RunState::Completed).await?;

    let snap1 = d.service.run_snapshot(&run1).await?.snapshot;
    let known = snap1.known_baseline_failures();
    assert_eq!(known.len(), 1);
    assert_eq!(
        known[0].signature.failed_tests,
        vec!["tests/test_base.py::test_legacy_broken".to_owned()]
    );
    let plan_prompt = std::fs::read_to_string(d.dir.join("plan-prompts.txt"))?;
    assert!(plan_prompt.contains("test_legacy_broken"));
    assert!(!d.dir.join("exception-prompts.txt").exists());
    assert_eq!(snap1.tickets.len(), 1);
    let final_full = snap1
        .proofs
        .iter()
        .rev()
        .find(|p| p.kind == ProofKind::FullCheck)
        .ok_or("missing final full check proof")?;
    assert_eq!(final_full.status, CheckStatus::Failed);
    assert!(final_full.inherited_from_baseline);
    assert!(final_full.summary.contains("inherited from baseline"));

    // Run 2: builder introduces a new failing test on build #1 -> opens a fix ticket, fixes it,
    // and completes with only the inherited failure remaining.
    std::fs::write(d.dir.join("inject_bug_once"), "1")?;
    let run2 = d.launch(Rigour::Fast).await?;
    d.settle(&run2, RunState::Paused).await?;
    let card2 = d.pending_card(&run2).await?;
    d.resolve(&run2, &card2, Some(BASELINE_PROCEED_CHOICE))
        .await?;
    d.settle(&run2, RunState::Completed).await?;

    let snap2 = d.service.run_snapshot(&run2).await?.snapshot;
    assert!(snap2.tickets.iter().any(|t| t.id.as_str() == "fix1"));
    let exc_prompt = std::fs::read_to_string(d.dir.join("exception-prompts.txt"))?;
    assert!(exc_prompt.contains("test_new_regression"));
    d.service.shutdown().await;
    Ok(())
}

/// Cache-reuse and `doctor --baseline` drill: a green baseline proved by `doctor --baseline`
/// warms the Hub's tree-keyed check cache so a subsequent run (including `Tweak`) on the same
/// base tree does NOT re-run the baseline check.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cached_green_baseline_is_reused_by_runs_and_doctor() -> Res<()> {
    let tmp_log = tempfile::tempdir()?;
    let log_file = tmp_log.path().join("full-runs.log");
    let jig = format!(
        "#!/bin/sh\n\
         if [ \"$SWARM_CHECK_MODE\" = \"full\" ]; then\n\
           git rev-parse HEAD >> '{}'\n\
         fi\n\
         exit 0\n",
        log_file.display()
    );
    let d = BaselineDrill::new(&jig, &[]).await?;

    let AppQueryResult::Doctor(doc) = d
        .service
        .query(AppQuery::Doctor {
            repo_id: Some(d.repo_id.clone()),
            baseline: true,
        })
        .await?
    else {
        return Err("expected Doctor result".into());
    };
    assert!(doc.declared_path.contains(&d.tools.display().to_string()));
    let base_report = doc
        .baseline
        .ok_or("doctor --baseline must include report")?;
    assert_eq!(base_report.verdict, "passed");
    let base_sha = base_report.commit_sha.as_str().to_owned();
    let count_for_base = || -> Res<usize> {
        let content = std::fs::read_to_string(&log_file).unwrap_or_default();
        Ok(content.lines().filter(|l| *l == base_sha).count())
    };
    assert_eq!(count_for_base()?, 1);

    let run = d.launch(Rigour::Tweak).await?;
    d.settle(&run, RunState::Completed).await?;
    assert_eq!(
        count_for_base()?,
        1,
        "Tweak run must reuse the cached green baseline without re-running it on base"
    );
    d.service.shutdown().await;
    Ok(())
}

/// Declared-environment drill: an unlisted variable in the Hub process (`CARGO_PKG_NAME`) does
/// NOT reach checks or agents; a listed passthrough var (`CARGO_MANIFEST_DIR`) DOES reach both;
/// a bare agent CLI (`drill-pi`) is found via declared `PATH`; and subprocess check step records
/// list variable names only (never values).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn declared_env_filters_hub_vars_passes_listed_vars_and_finds_agent_cli() -> Res<()> {
    let leaked_val = std::env::var("CARGO_PKG_NAME")?;
    let allowed_val = std::env::var("CARGO_MANIFEST_DIR")?;
    let env_out = tempfile::tempdir()?;
    let check_log = env_out.path().join("check-env.txt");
    let jig = format!(
        "#!/bin/sh\n\
         printf 'LEAKED=%s\\nALLOWED=%s\\n' \"${{CARGO_PKG_NAME:-}}\" \"${{CARGO_MANIFEST_DIR:-}}\" >> '{}'\n\
         exit 0\n",
        check_log.display()
    );
    let d = BaselineDrill::new(&jig, &["CARGO_MANIFEST_DIR"]).await?;

    let run = d.launch(Rigour::Fast).await?;
    d.settle(&run, RunState::Completed).await?;

    for (who, path) in [("check", check_log), ("agent", d.dir.join("agent-env.txt"))] {
        let log = std::fs::read_to_string(&path)?;
        let leaked_lines: Vec<&str> = log.lines().filter(|l| l.starts_with("LEAKED=")).collect();
        assert!(
            !leaked_lines.is_empty() && leaked_lines.iter().all(|l| *l == "LEAKED="),
            "unlisted Hub var ({leaked_val}) must not reach {who}: {log}"
        );
        assert!(
            log.contains(&format!("ALLOWED={allowed_val}\n")),
            "listed passthrough var must reach {who}: {log}"
        );
    }

    let snap = d.service.run_snapshot(&run).await?.snapshot;
    let check_proofs: Vec<_> = snap
        .proofs
        .iter()
        .filter(|p| p.kind != ProofKind::DiffSignoff)
        .collect();
    assert!(!check_proofs.is_empty(), "expected subprocess check proofs");
    for proof in check_proofs {
        assert!(proof.env_keys.iter().any(|k| k == "CARGO_MANIFEST_DIR"));
        assert!(!proof.env_keys.iter().any(|k| k == "CARGO_PKG_NAME"));
        assert!(
            !proof
                .env_keys
                .iter()
                .any(|k| k.contains(&allowed_val) || k.contains(&leaked_val)),
            "proof env_keys must record variable names only, never values: {:?}",
            proof.env_keys
        );
    }
    d.service.shutdown().await;
    Ok(())
}
