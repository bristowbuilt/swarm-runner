//! Real-path handler-control drills over `AppService`, HTTP, `AppCommand`, and `hub-mcp`
//! (real `LiveDriverExecutor` with stand-in `pi --mode rpc`, real `CheckRunner`, real stores):
//! agent authority boundaries on open owner cards vs. active runs, read-side `controls` in
//! both `run_snapshot` and `inspect_steps`, and uniform `AppCommand` / HTTP routing.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use swarm_app::{
    AppCommandResult, AppService, HubHttpClient, HubMcpTarget, LaunchRunRequest,
    ReassignModelRequest, RegisterRepoRequest, ResolveDecisionRequest, bind_loopback,
    handle_hub_mcp_message, serve_loopback,
};
use swarm_checks::ProjectCheckRegistry;
use swarm_core::controls::ModelTarget;
use swarm_core::gates::{DecisionKind, ProofKind};
use swarm_core::ids::{MemberName, RunId};
use swarm_core::ports::{AppCommand, DriverKind};
use swarm_core::scheduler::RunState;
use swarm_core::types::{Rigour, RoleId};
use swarm_drivers::LiveDriverExecutor;
use swarm_drivers::recovery::RecoveryPolicy;
use swarm_engine::EngineOptions;
use swarm_github::MockGithubClient;

use crate::common::{Res, WAIT, git, write};

/// Stand-in `pi --mode rpc`. When `<drill>/hold_exc` exists, coordinator exception turns wait
/// so the run stays active in `FinalVerification` with no decision card open.
fn stand_in(drill: &Path) -> String {
    format!(
        r#"#!/bin/sh
drill='{drill}'; sid="ctrl-$$"; n=0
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
        *'tool `submit_plan_review`'*) kind=plan_review; reply='{{\"verdict\":\"approve\"}}' ;;
        *'tool `submit_plan`'*) kind=plan; reply='{{\"tickets\":[{{\"id\":\"t1\",\"title\":\"T1\",\"goal\":\"build t1\",\"owned_paths\":[\"src/*\"]}}]}}' ;;
        *'tool `submit_build`'*) kind=build; echo "built $n" > "src/ctrl.txt"; reply='{{\"summary\":\"built\"}}' ;;
        *'tool `submit_diff_signoff`'*) kind=signoff; reply='{{\"approved\":true,\"summary\":\"ok\",\"reviewed_files\":[\"src/ctrl.txt\"]}}' ;;
        *'tool `submit_blind_findings`'*) kind=judge; reply='{{\"findings\":[],\"reviewed_files\":[\"src/ctrl.txt\"]}}' ;;
        *'final_check_failed'*)
          kind=exc
          while [ -f "$drill/hold_exc" ]; do sleep 0.05; done
          reply='{{\"action\":\"escalate\",\"reason\":\"still failing\"}}' ;;
        *) kind=other; reply='{{}}' ;;
      esac
      echo "$kind $*" >> "$drill/log"
      printf '{{"type":"message_end","message":{{"role":"assistant","content":[{{"type":"text","text":"%s"}}],"usage":{{"input":5,"output":3}}}}}}\n' "$reply"
      printf '{{"type":"agent_end","messages":[]}}\n' ;;
  esac
done
"#,
        drill = drill.display()
    )
}

fn executable(path: &Path, body: &str) -> Res<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::write(path, body)?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))?;
    Ok(())
}

struct LiveDrill {
    _tmp: tempfile::TempDir,
    dir: PathBuf,
    repo: PathBuf,
    service: Arc<AppService>,
}

impl LiveDrill {
    async fn new(jig: &str, extra_toml: &str) -> Res<Self> {
        let tmp = tempfile::tempdir()?;
        let dir = tmp.path().to_path_buf();
        let (repo, home) = (dir.join("repo"), dir.join("hub"));
        std::fs::create_dir_all(&repo)?;
        git(&repo, &["init", "-q", "-b", "main"])?;
        for (k, v) in [
            ("user.name", "Owner"),
            ("user.email", "owner@example.com"),
            ("commit.gpgsign", "false"),
        ] {
            git(&repo, &["config", k, v])?;
        }
        write(
            &repo,
            ".swarm.toml",
            &format!("[project]\njigs = [\"sh\"]\n{extra_toml}"),
        )?;
        write(&repo, ".swarm/jigs/sh/check", jig)?;
        write(&repo, "src/base.txt", "base\n")?;
        git(&repo, &["add", "-A"])?;
        git(&repo, &["commit", "-q", "-m", "initial"])?;
        executable(&dir.join("pi"), &stand_in(&dir))?;
        let pi = format!("command = [\"{}\"]\n", dir.join("pi").display());
        let model = |table: &str, provider: &str, name: &str| {
            format!(
                "[models.{table}]\ndriver = \"pi_rpc\"\nprovider = \"{provider}\"\nmodel = \"{name}\"\n{pi}\n"
            )
        };
        let config = format!(
            "[sandbox]\nmode = \"off\"\n\n{}{}{}",
            model("default", "deepseek", "deepseek-v3"),
            model("roles.verifier", "google", "gemini-pro"),
            model("roles.spec_author", "google", "gemini-flash"),
        );
        write(&home, "owner-config.toml", &config)?;
        let mut opts = EngineOptions::new(&home);
        opts.global_config_path = Some(home.join("owner-config.toml"));
        opts.available_drivers = Some(vec![DriverKind::PiRpc]);
        opts.check_timeout = Duration::from_secs(60);
        opts.turn_inactivity_timeout = Duration::from_secs(60);
        opts.recovery = RecoveryPolicy {
            retry_backoff: Duration::from_millis(5),
            rate_limit_backoff: Duration::from_millis(5),
            max_rate_limit_retries: 1,
        };
        opts.mcp_bridge_command = Some(vec!["/bin/false".to_owned()]);
        let service = Arc::new(
            AppService::open(
                opts,
                Arc::new(LiveDriverExecutor::default()),
                ProjectCheckRegistry::new(),
                Arc::new(MockGithubClient::new()),
            )
            .await?,
        );
        Ok(Self {
            _tmp: tmp,
            dir,
            repo,
            service,
        })
    }

    async fn launch(&self, rigour: Rigour) -> Res<RunId> {
        let path = self.repo.to_string_lossy().into_owned();
        let repo_id = self
            .service
            .register_repo(RegisterRepoRequest { path, name: None })
            .await?
            .id;
        Ok(self
            .service
            .launch_run(LaunchRunRequest {
                repo_id,
                title: "ctrl".to_owned(),
                goal: "build t1".to_owned(),
                rigour,
                max_cost_usd: None,
                opt_in_flags: BTreeSet::new(),
            })
            .await?
            .run_id)
    }

    async fn wait_until(
        &self,
        run: &RunId,
        pred: impl Fn(&swarm_app::RunSnapshotResponse) -> bool,
    ) -> Res<swarm_app::RunSnapshotResponse> {
        let start = Instant::now();
        loop {
            let snap = self.service.run_snapshot(run).await?;
            if pred(&snap) {
                return Ok(snap);
            }
            if start.elapsed() > WAIT {
                return Err(format!("timeout in state {:?}", snap.snapshot.state).into());
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
}

async fn mcp_call(t: &HubMcpTarget, name: &str, args: Value) -> Result<Value, String> {
    let msg = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": { "name": name, "arguments": args }
    });
    let reply = handle_hub_mcp_message(t, &msg)
        .await
        .ok_or_else(|| "no reply".to_owned())?;
    let text = reply["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    if reply["result"]["isError"] == true {
        return Err(text);
    }
    serde_json::from_str(&text).map_err(|e| e.to_string())
}

#[expect(
    clippy::too_many_lines,
    reason = "end-to-end hub-mcp + HTTP + AppCommand drill"
)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mcp_agent_is_refused_on_open_env_card_and_allowed_when_no_owner_card_is_open() -> Res<()> {
    // Part 1: Open EnvironmentFault card (missing tool during FinalVerification) -> agent over
    // hub-mcp is REFUSED on rerun_step and reassign_model, naming the card and saying the owner
    // must approve.
    let missing_jig = "#!/bin/sh\nif [ \"$SWARM_CHECK_MODE\" = full ] && [ -f src/ctrl.txt ]; then echo 'drill-missing: not found'; exit 2; fi\nexit 0\n";
    let env_drill = LiveDrill::new(missing_jig, "").await?;
    let run = env_drill.launch(Rigour::Standard).await?;
    let paused = env_drill
        .wait_until(&run, |s| s.snapshot.state == RunState::Paused)
        .await?;
    let card = paused.snapshot.pending_card().ok_or("no env card")?.clone();
    assert_eq!(card.kind, DecisionKind::EnvironmentFault);
    let fault_step = card.reruns[0].step.clone();

    let target = HubMcpTarget::Local(Arc::clone(&env_drill.service));
    let err = mcp_call(
        &target,
        "rerun_step",
        json!({ "run_id": run.as_str(), "step_id": fault_step }),
    )
    .await
    .err()
    .ok_or("agent rerun must be refused while owner card is open")?;
    assert!(
        err.contains(card.id.as_str()) && err.contains("owner must approve"),
        "unexpected error: {err}"
    );
    let err = mcp_call(
        &target,
        "reassign_model",
        json!({
            "run_id": run.as_str(),
            "role": "builder",
            "provider": "google",
            "model": "gemini-flash"
        }),
    )
    .await
    .err()
    .ok_or("agent reassign must be refused while owner card is open")?;
    assert!(
        err.contains(card.id.as_str()) && err.contains("owner must approve"),
        "unexpected error: {err}"
    );
    // Owner waiving the check succeeds and shows up in both run_snapshot and inspect_steps controls.
    env_drill
        .service
        .resolve_decision(
            &run,
            &card.id,
            ResolveDecisionRequest {
                approved: true,
                choice: Some("waive".to_owned()),
                note: Some("missing on host".to_owned()),
                ..ResolveDecisionRequest::default()
            },
        )
        .await?;
    let done = env_drill
        .wait_until(&run, |s| s.snapshot.state == RunState::Completed)
        .await?;
    assert!(
        done.controls
            .waived_checks
            .iter()
            .any(|w| w.gate_id == "full_check_on_head")
    );
    let steps = env_drill.service.inspect_steps(&run, None).await?;
    assert!(
        steps
            .controls
            .waived_checks
            .iter()
            .any(|w| w.gate_id == "full_check_on_head")
    );
    assert!(steps.controls.role_models.contains_key(&RoleId::Builder));
    assert!(!steps.controls.member_models.is_empty());
    env_drill.service.shutdown().await;

    // Part 2: No owner card open (work-fault failed full check) -> agent over hub-mcp IS ALLOWED
    // to reassign a model and re-run the failed step; run completes.
    let gate_dir = tempfile::tempdir()?;
    let jig = format!(
        "#!/bin/sh\nif [ \"$SWARM_CHECK_MODE\" = full ] && [ -f src/ctrl.txt ] && [ ! -f '{0}/ok' ]; then echo 'flaky'; exit 1; fi\nexit 0\n",
        gate_dir.path().display()
    );
    let active_drill = LiveDrill::new(&jig, "").await?;
    std::fs::write(active_drill.dir.join("hold_exc"), "")?;
    let run2 = active_drill.launch(Rigour::Tweak).await?;
    active_drill
        .wait_until(&run2, |s| {
            s.snapshot.state == RunState::FinalVerification
                && s.snapshot
                    .proofs
                    .iter()
                    .any(|p| p.kind == ProofKind::FullCheck && !p.passed)
        })
        .await?;

    // Serve over real loopback HTTP and drive hub-mcp through HubHttpClient!
    let listener = bind_loopback(0).await?;
    let url = format!("http://127.0.0.1:{}", listener.local_addr()?.port());
    let server = tokio::spawn(serve_loopback(Arc::clone(&active_drill.service), listener));
    let client =
        HubHttpClient::new(&url)?.with_token(Some(active_drill.service.hub_token().to_owned()));
    let http_target = HubMcpTarget::Http(client.clone());

    // Agent reassigns verifier role (no owner card open) -> accepted and recorded as actor "agent".
    let reassigned = mcp_call(
        &http_target,
        "reassign_model",
        json!({
            "run_id": run2.as_str(),
            "role": "verifier",
            "provider": "google",
            "model": "gemini-flash"
        }),
    )
    .await
    .map_err(|e| format!("agent reassign failed: {e}"))?;
    assert_eq!(reassigned["actor"], "agent");
    assert_eq!(reassigned["model"], "gemini-flash");

    // Verify AppCommand::ReassignModel also works uniformly.
    let AppCommandResult::ModelReassigned(cmd_res) = active_drill
        .service
        .execute(AppCommand::ReassignModel {
            run_id: run2.clone(),
            target: ModelTarget::Member(MemberName::parse("judge-preview")?),
            driver: Some(DriverKind::PiRpc),
            provider: "google".to_owned(),
            model: "gemini-flash".to_owned(),
            override_family_rule: false,
            reason: Some("via app command".to_owned()),
        })
        .await?
    else {
        return Err("expected ModelReassigned".into());
    };
    assert_eq!(cmd_res.model, "gemini-flash");

    // Inspect steps via hub-mcp: shows steps AND controls with both reassignments.
    let listed = mcp_call(
        &http_target,
        "inspect_steps",
        json!({ "run_id": run2.as_str() }),
    )
    .await
    .map_err(|e| format!("inspect_steps failed: {e}"))?;
    assert_eq!(
        listed["controls"]["role_models"]["verifier"]["model"],
        "gemini-flash"
    );
    assert_eq!(
        listed["controls"]["role_models"]["verifier"]["reassigned"],
        true
    );
    assert_eq!(
        listed["controls"]["member_models"]["judge-preview"]["model"],
        "gemini-flash"
    );

    let failed_step = listed["steps"]
        .as_array()
        .ok_or("no steps")?
        .iter()
        .find(|s| {
            s["kind"] == "proof"
                && s["proof"]["kind"] == "full_check"
                && s["proof"]["passed"] == false
        })
        .and_then(|s| s["id"].as_str())
        .ok_or("no failed full_check step")?
        .to_owned();

    // Fix the check and let the agent re-run the step over hub-mcp!
    std::fs::write(gate_dir.path().join("ok"), "")?;
    let ok = mcp_call(
        &http_target,
        "rerun_step",
        json!({ "run_id": run2.as_str(), "step_id": failed_step }),
    )
    .await
    .map_err(|e| format!("agent rerun_step failed: {e}"))?;
    assert_eq!(ok["ok"], true);

    let completed = active_drill
        .wait_until(&run2, |s| s.snapshot.state == RunState::Completed)
        .await?;
    let _ = std::fs::remove_file(active_drill.dir.join("hold_exc"));
    assert_eq!(completed.controls.model_reassignments.len(), 2);

    // Owner reassign on a completed run via HTTP client is clearly refused.
    let err = client
        .reassign_model(
            &run2,
            ReassignModelRequest {
                target: ModelTarget::Role(RoleId::Builder),
                driver: Some(DriverKind::PiRpc),
                provider: "google".to_owned(),
                model: "gemini-flash".to_owned(),
                override_family_rule: false,
                reason: None,
                actor: None,
            },
        )
        .await
        .err()
        .ok_or("reassign on completed run should fail")?;
    assert!(err.to_string().contains("completed"), "{err}");

    server.abort();
    active_drill.service.shutdown().await;
    Ok(())
}
