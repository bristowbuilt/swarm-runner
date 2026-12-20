//! Failure drills through the real path: the real check runner, the real pi driver process
//! handling, the scheduler and the stores. Only the agent CLI is a stand-in shell script. An
//! environment fault (missing tool, quota, silent or crashed agent) pauses the run on one
//! decision card naming the step and the real error; a genuine test failure still bounces the
//! builder.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use swarm_core::controls::Actor;

use swarm_app::{
    AppService, LaunchRunRequest, RegisterRepoRequest, ResolveDecisionRequest, StepRecord,
};
use swarm_checks::ProjectCheckRegistry;
use swarm_core::gates::{DecisionCard, DecisionKind};
use swarm_core::ids::RunId;
use swarm_core::ports::{CheckStatus, DriverKind, TurnStatus};
use swarm_core::scheduler::{PauseReason, RunState};
use swarm_core::types::{MemberState, Rigour};
use swarm_drivers::LiveDriverExecutor;
use swarm_github::MockGithubClient;
use swarm_store::TurnUsageRow;

use crate::common::{
    Res, WAIT, base_engine_opts, executable, git, init_git_repo, wait_snapshot, write,
};

const QUOTA: &str = "\u{26a0} Individual quota reached. Please upgrade your subscription to \
                     increase your limits. Resets in 6h18m17s.";

/// Stand-in `pi --mode rpc`. It answers by the reply contract's tool name and logs
/// `<kind> <argv>` per turn. `<drill>/mode` = `<kind>-quota|silent|crash` misbehaves on that
/// kind of turn, after reporting usage for one message.
fn stand_in(drill: &Path) -> String {
    format!(
        r#"#!/bin/sh
drill='{drill}'; sid="drill-$$"; n=0
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":"\([^"]*\)".*/\1/p')
  case "$line" in
    *'"type":"get_state"'*)
      printf '{{"type":"response","id":"%s","command":"get_state","success":true,"data":{{"sessionId":"%s"}}}}\n' "$id" "$sid" ;;
    *'"type":"new_session"'*|*'"type":"switch_session"'*)
      printf '{{"type":"response","id":"%s","success":true}}\n' "$id" ;;
    *'"type":"prompt"'*)
      n=$((n+1)); mode=$(cat "$drill/mode" 2>/dev/null)
      printf '{{"type":"response","id":"%s","command":"prompt","success":true}}\n' "$id"
      case "$line" in
        *'tool `submit_spec_brief`'*) kind=spec_brief; reply='{{\"requirements\":[{{\"id\":\"R1\",\"summary\":\"Deliver task\",\"source\":\"goal\"}}],\"invariants\":[{{\"id\":\"I1\",\"rule\":\"Keep clean\",\"source\":\"goal\"}}],\"existing_patterns\":[],\"non_goals\":[]}}' ;;
        *'tool `submit_plan_review`'*) kind=plan_review; reply='{{\"verdict\":\"approve\"}}' ;;
        *'tool `submit_plan`'*) kind=plan; reply='{{\"tickets\":[{{\"id\":\"t1\",\"title\":\"T1\",\"goal\":\"build t1\",\"owned_paths\":[\"src/*\"],\"covers_requirements\":[\"R1\"],\"must_haves\":[\"m1\",\"m2\"],\"acceptance_scenarios\":[\"s1\",\"s2\",\"s3\"]}}]}}' ;;
        *'tool `submit_build`'*) kind=build; f="src/drill-$$-$n.txt"; printf 'built %s\ncheck() {{ grep -q "$2" "$1"; }}\ntest_s1() {{ check src/base.txt base; }}\ntest_s2() {{ check src/base.txt base; }}\ntest_s3() {{ check src/base.txt base; }}\n' "$n" > "$f"; printf '%s' "$f" > "$drill/built_file"; reply='{{\"summary\":\"built\",\"scenario_tests\":[{{\"scenario\":\"s1\",\"test\":\"test_s1\"}},{{\"scenario\":\"s2\",\"test\":\"test_s2\"}},{{\"scenario\":\"s3\",\"test\":\"test_s3\"}}]}}' ;;
        *'tool `submit_diff_signoff`'*) kind=signoff; f=$(cat "$drill/built_file" 2>/dev/null); reply="{{\\\"approved\\\":true,\\\"summary\\\":\\\"ok\\\",\\\"reviewed_files\\\":[\\\"$f\\\"]}}" ;;
        *'tool `submit_blind_findings`'*) kind=judge; f=$(cat "$drill/built_file" 2>/dev/null); reply="{{\\\"findings\\\":[],\\\"reviewed_files\\\":[\\\"$f\\\"]}}" ;;
        *) kind=other; reply='{{}}' ;;
      esac
      echo "$kind $*" >> "$drill/log"
      [ "$mode" = "$kind-quota" ] && reply='{QUOTA}'
      printf '{{"type":"message_end","message":{{"role":"assistant","content":[{{"type":"text","text":"%s"}}],"usage":{{"input":7,"output":4}}}}}}\n' "$reply"
      case "$mode" in
        "$kind-silent") sleep 60; continue ;;
        "$kind-crash") exit 4 ;;
      esac
      printf '{{"type":"agent_end","messages":[]}}\n' ;;
  esac
done
"#,
        drill = drill.display()
    )
}

struct Drill {
    _tmp: tempfile::TempDir,
    dir: PathBuf,
    repo: PathBuf,
    service: AppService,
}

impl Drill {
    /// A repo with a shell jig and `extra` in `.swarm.toml`; every role runs the stand-in, the
    /// verifier on `google/gemini-pro` with `google/gemini-flash` as a same-family spare.
    async fn new(jig: &str, extra: &str, mode: &str, idle: Duration) -> Res<Self> {
        Self::with_owner(jig, extra, mode, idle, "").await
    }

    /// As [`Self::new`], with `owner` added to the owner config's `[models]` table.
    async fn with_owner(
        jig: &str,
        extra: &str,
        mode: &str,
        idle: Duration,
        owner: &str,
    ) -> Res<Self> {
        let tmp = tempfile::tempdir()?;
        let dir = tmp.path().to_path_buf();
        let (repo, home) = (dir.join("repo"), dir.join("hub"));
        init_git_repo(&repo, None)?;
        write(
            &repo,
            ".swarm.toml",
            &format!("[project]\njigs = [\"sh\"]\n{extra}"),
        )?;
        write(&repo, ".swarm/jigs/sh/check", jig)?;
        write(&repo, "src/base.txt", "base\n")?;
        git(&repo, &["add", "-A"])?;
        git(&repo, &["commit", "-q", "-m", "initial"])?;
        executable(&dir.join("pi"), &stand_in(&dir))?;
        std::fs::write(dir.join("mode"), mode)?;
        let pi = format!("command = [\"{}\"]\n", dir.join("pi").display());
        let model = |table: &str, provider: &str, name: &str| {
            format!(
                "[models.{table}]\ndriver = \"pi_rpc\"\nprovider = \"{provider}\"\nmodel = \"{name}\"\n{pi}\n"
            )
        };
        let config = format!(
            "[sandbox]\nmode = \"off\"\n\n[models]\n{owner}\n{}{}{}",
            model("default", "deepseek", "deepseek-v3"),
            model("roles.verifier", "google", "gemini-pro"),
            model("roles.spec_author", "google", "gemini-flash"),
        );
        write(&home, "owner-config.toml", &config)?;
        let mut opts = base_engine_opts(&home, vec![DriverKind::PiRpc]);
        opts.turn_inactivity_timeout = idle;
        let service = AppService::open(
            opts,
            Arc::new(LiveDriverExecutor::default()),
            ProjectCheckRegistry::new(),
            Arc::new(MockGithubClient::new()),
        )
        .await?;
        Ok(Self {
            _tmp: tmp,
            dir,
            repo,
            service,
        })
    }

    async fn launch(&self, rigour: Rigour) -> Res<RunId> {
        let path = self.repo.to_string_lossy().into_owned();
        let register = RegisterRepoRequest { path, name: None };
        let repo_id = self.service.register_repo(register, Actor::Owner).await?.id;
        let launch = LaunchRunRequest {
            repo_id,
            title: "drill".to_owned(),
            goal: "build t1".to_owned(),
            rigour,
            max_cost_usd: None,
            opt_in_flags: BTreeSet::new(),
            models: None,
        };
        Ok(self.service.launch_run(launch, Actor::Owner).await?.run_id)
    }

    async fn settle(&self, run: &RunId, want: RunState) -> Res<()> {
        let state = wait_snapshot(&self.service, run, |s| {
            s.state == want || matches!(s.state, RunState::Completed | RunState::Cancelled)
        })
        .await?
        .snapshot
        .state;
        if state != want {
            return Err(format!("run is {state:?}, wanted {want:?}").into());
        }
        Ok(())
    }

    /// The run's one open decision card, which must be an environment fault.
    async fn environment_card(&self, run: &RunId) -> Res<DecisionCard> {
        let snap = self.service.run_snapshot(run).await?.snapshot;
        assert_eq!(snap.pause_reason, Some(PauseReason::EnvironmentFault));
        let [card] = snap.decisions.as_slice() else {
            return Err(format!("expected one card, got {:?}", snap.decisions).into());
        };
        assert_eq!(card.kind, DecisionKind::EnvironmentFault);
        assert!(
            snap.tickets.iter().all(|t| t.revision_count == 0),
            "no fix round spent"
        );
        Ok(card.clone())
    }

    async fn approve(&self, run: &RunId, card: &DecisionCard) -> Res<()> {
        let approve = ResolveDecisionRequest {
            approved: true,
            choice: Some("Approve & Re-run".to_owned()),
            ..ResolveDecisionRequest::default()
        };
        self.service
            .resolve_decision(run, &card.id, approve, Actor::Owner)
            .await?;
        Ok(())
    }

    /// The step a card names (its title ends with `(<step>)`), through `InspectSteps`.
    async fn step(&self, run: &RunId, card: &DecisionCard) -> Res<StepRecord> {
        let step = card
            .title
            .rsplit_once('(')
            .map(|(_, s)| s.trim_end_matches(')'));
        let mut found = self.service.inspect_steps(run, step).await?;
        found
            .steps
            .pop()
            .ok_or_else(|| format!("no step for {}", card.title).into())
    }

    /// Wait until no concurrent sibling `judge-*` member is still `Working`.
    async fn wait_judges_idle(&self, run: &RunId) -> Res<()> {
        let start = std::time::Instant::now();
        loop {
            let resp = self.service.run_snapshot(run).await?;
            let working = resp
                .members
                .iter()
                .any(|m| m.name.as_str().starts_with("judge-") && m.state == MemberState::Working);
            if !working {
                return Ok(());
            }
            if start.elapsed() > WAIT {
                return Err("timed out waiting for sibling judges to stop working".into());
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
    }

    /// The owner fixes the cause (the stand-in behaves again) and approves: the step re-runs
    /// and the run completes.
    async fn recover(&self, run: &RunId, card: &DecisionCard) -> Res<()> {
        std::fs::write(self.dir.join("mode"), "")?;
        self.approve(run, card).await?;
        self.settle(run, RunState::Completed).await?;
        self.service.shutdown().await;
        Ok(())
    }

    fn log(&self, kind: &str) -> Vec<String> {
        let log = std::fs::read_to_string(self.dir.join("log")).unwrap_or_default();
        let prefix = format!("{kind} ");
        log.lines()
            .filter(|l| l.starts_with(&prefix))
            .map(str::to_owned)
            .collect()
    }
}

fn turn(step: StepRecord) -> Res<TurnUsageRow> {
    match step {
        StepRecord::Turn { turn, .. } => Ok(turn),
        StepRecord::Proof { .. } => Err("expected a turn step".into()),
    }
}

const PASS: &str = "#!/bin/sh\nexit 0\n";

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_missing_tool_pauses_then_the_check_reruns_once_the_tool_exists() -> Res<()> {
    let tools = tempfile::tempdir()?;
    let tool = tools.path().join("drill-tool");
    let extra = format!("\n[checks]\nfull = [[\"{}\"]]\n", tool.display());
    let drill = Drill::new(PASS, &extra, "", Duration::from_secs(60)).await?;
    let run = drill.launch(Rigour::Tweak).await?;
    drill.settle(&run, RunState::Paused).await?;
    let card = drill.environment_card(&run).await?;
    assert!(card.title.contains("full_check"), "{}", card.title);
    assert!(card.body.contains("drill-tool"), "{}", card.body);
    let StepRecord::Proof { proof, .. } = drill.step(&run, &card).await? else {
        return Err("the card names the check step".into());
    };
    assert!(!proof.passed);
    assert_eq!(proof.status, CheckStatus::MissingTool);

    executable(&tool, PASS)?;
    drill.approve(&run, &card).await?;
    drill.settle(&run, RunState::Completed).await?;
    let snap = drill.service.run_snapshot(&run).await?.snapshot;
    assert!(
        snap.proofs
            .iter()
            .any(|p| p.passed && p.summary.contains("full"))
    );
    drill.service.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_quota_reply_from_a_judge_pauses_without_trying_another_model() -> Res<()> {
    let drill = Drill::new(PASS, "", "judge-quota", Duration::from_secs(60)).await?;
    let run = drill.launch(Rigour::Standard).await?;
    drill.settle(&run, RunState::Paused).await?;
    let card = drill.environment_card(&run).await?;
    assert!(card.title.contains("quota"), "{}", card.title);
    assert!(
        card.body.contains("Individual quota reached"),
        "{}",
        card.body
    );
    assert_eq!(
        turn(drill.step(&run, &card).await?)?.outcome,
        TurnStatus::QuotaExhausted
    );
    let judges = drill.log("judge");
    assert!(
        judges.iter().any(|l| l.contains("gemini-pro")),
        "{judges:?}"
    );
    assert!(
        !judges.iter().any(|l| l.contains("gemini-flash")),
        "{judges:?}"
    );
    let snap = drill.service.run_snapshot(&run).await?.snapshot;
    let council = snap.council.ok_or("no council round")?;
    assert!(
        council.submitted_judges.is_empty(),
        "no judge verdict recorded"
    );
    drill.wait_judges_idle(&run).await?;
    drill.recover(&run, &card).await?;

    // The owner's opt-in restores the automatic move to the same-family spare. A judge with
    // no spare left (deepseek has none) still pauses on the card, and no turn starts during
    // the pause, so the move to the spare may wait for the approval.
    let opted = Drill::with_owner(
        PASS,
        "",
        "judge-quota",
        Duration::from_secs(60),
        "auto_failover = true",
    )
    .await?;
    let run = opted.launch(Rigour::Standard).await?;
    opted.settle(&run, RunState::Paused).await?;
    let card = opted.environment_card(&run).await?;
    assert!(card.title.contains("quota"), "{}", card.title);
    opted.wait_judges_idle(&run).await?;
    opted.recover(&run, &card).await?;
    let judges = opted.log("judge");
    assert!(
        judges.iter().any(|l| l.contains("gemini-flash")),
        "{judges:?}"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_silent_agent_is_stopped_by_the_watchdog_with_its_usage_kept() -> Res<()> {
    let drill = Drill::new(PASS, "", "build-silent", Duration::from_secs(2)).await?;
    let run = drill.launch(Rigour::Tweak).await?;
    drill.settle(&run, RunState::Paused).await?;
    let card = drill.environment_card(&run).await?;
    assert!(card.title.contains("silent"), "{}", card.title);
    let stalled = turn(drill.step(&run, &card).await?)?;
    assert_eq!(stalled.outcome, TurnStatus::Stalled);
    assert_eq!(
        (stalled.usage.input_tokens, stalled.usage.output_tokens),
        (7, 4)
    );
    drill.recover(&run, &card).await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_crash_mid_turn_keeps_usage_and_partial_text_in_the_step() -> Res<()> {
    let drill = Drill::new(PASS, "", "build-crash", Duration::from_secs(60)).await?;
    let run = drill.launch(Rigour::Tweak).await?;
    drill.settle(&run, RunState::Paused).await?;
    let card = drill.environment_card(&run).await?;
    let crashed = turn(drill.step(&run, &card).await?)?;
    assert!(
        matches!(crashed.outcome, TurnStatus::Failed(_)),
        "{crashed:?}"
    );
    assert_eq!(crashed.usage.input_tokens, 7);
    assert!(crashed.final_text.contains("built"), "{crashed:?}");
    drill.service.shutdown().await;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_genuine_test_failure_still_bounces_the_builder() -> Res<()> {
    let tmp = tempfile::tempdir()?;
    let once = tmp.path().join("failed-once");
    let jig = format!(
        "#!/bin/sh\nif [ \"$SWARM_CHECK_MODE\" = \"fast\" ] && [ ! -f '{0}' ]; then touch '{0}'; \
         echo 'assertion failed: t1' >&2; exit 1; fi\nexit 0\n",
        once.display()
    );
    let drill = Drill::new(&jig, "", "", Duration::from_secs(60)).await?;
    let run = drill.launch(Rigour::Tweak).await?;
    drill.settle(&run, RunState::Completed).await?;
    let snap = drill.service.run_snapshot(&run).await?.snapshot;
    assert!(snap.decisions.is_empty(), "{:?}", snap.decisions);
    assert_eq!(snap.tickets[0].revision_count, 1, "one normal fix round");
    assert_eq!(drill.log("build").len(), 2);
    drill.service.shutdown().await;
    Ok(())
}
