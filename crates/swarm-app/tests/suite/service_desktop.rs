//! `launchd` plist and install sequence (scripted `launchctl`), and the desktop helpers.

use std::collections::VecDeque;
use std::path::Path;
use std::time::Duration;

use swarm_app::desktop_support::{
    DaemonMode, DeepLinkTarget, DesktopLaunchMode, HealthProbeOutcome, NotificationKind,
    NotificationTracker, StartupDecision, classify_desktop_launch, format_deep_link_fragment,
    resolve_embedded_endpoint, select_startup_mode, summarize_repos, summarize_tray,
};
use swarm_app::launchd::{
    LaunchctlOutput, LaunchctlRunner, LaunchdConfig, SERVICE_LABEL, augment_daemon_path,
    install_launchd_with_runner, parse_launchctl_pid, render_launchd_plist,
};
use swarm_core::gates::{DecisionCard, DecisionKind, DecisionStatus};
use swarm_core::ids::{CommitSha, DecisionCardId, RepoId, RunId};
use swarm_core::ports::DomainEvent;
use swarm_core::scheduler::RunState;
use swarm_core::types::Rigour;
use swarm_store::{HubDecisionEntry, HubRepoEntry, HubRunEntry};

use crate::common::Res;

#[test]
fn plist_runs_the_loopback_hub_and_escapes_values() {
    let plist = render_launchd_plist(&LaunchdConfig {
        label: SERVICE_LABEL.to_owned(),
        binary_path: "/Users/me/.cargo/bin/swarm-runner".to_owned(),
        port: 7742,
        hub_home: "/Users/me/hub & <friends>".to_owned(),
        log_path: "/Users/me/hub/hub.log".to_owned(),
        path_env: "/opt/homebrew/bin:/usr/bin".to_owned(),
        home_env: "/Users/me".to_owned(),
    });
    assert!(plist.contains("<string>com.swarmrunner.hub</string>"));
    assert!(
        plist.contains(
            "<string>hub</string>\n    <string>--port</string>\n    <string>7742</string>"
        )
    );
    assert!(plist.contains("/Users/me/hub &amp; &lt;friends&gt;"));
    assert!(plist.contains("<key>SuccessfulExit</key>\n    <false/>"));
    assert!(!plist.contains("--bind"), "never binds beyond loopback");
}

#[test]
fn daemon_path_keeps_durable_entries_and_drops_temp_dirs() {
    let path = augment_daemon_path(
        "/custom/bin:/tmp/x:/usr/bin:/custom/bin:/var/folders/a",
        "/Users/dev",
    );
    assert!(path.starts_with("/custom/bin:/usr/bin:/Users/dev/.bun/bin"));
    assert!(!path.contains("/tmp/x") && !path.contains("/var/folders"));
    assert_eq!(path.matches("/usr/bin").count(), 1);
    assert_eq!(augment_daemon_path(&path, "/Users/dev"), path, "idempotent");
    assert_eq!(
        parse_launchctl_pid("state = running\n\tpid = 4242\n"),
        Some(4242)
    );
    assert_eq!(parse_launchctl_pid("state = not running\n"), None);
}

/// Answers each `launchctl` verb from a script and records every call.
#[derive(Default)]
struct Scripted {
    calls: Vec<String>,
    bootstraps: VecDeque<LaunchctlOutput>,
    slept: Duration,
    loaded: bool,
}

fn output(code: i32, stdout: &str, stderr: &str) -> LaunchctlOutput {
    LaunchctlOutput {
        exit_code: Some(code),
        stdout: stdout.to_owned(),
        stderr: stderr.to_owned(),
    }
}

impl LaunchctlRunner for Scripted {
    fn run(&mut self, args: &[&str]) -> std::io::Result<LaunchctlOutput> {
        self.calls.push(args.join(" "));
        Ok(match args.first().copied() {
            Some("bootout") => {
                self.loaded = false;
                output(0, "", "")
            }
            Some("print") if self.loaded => output(0, "state = running\n\tpid = 77\n", ""),
            Some("print") => output(113, "", "not found"),
            Some("bootstrap") => {
                let next = self
                    .bootstraps
                    .pop_front()
                    .unwrap_or_else(|| output(0, "", ""));
                self.loaded = next.success();
                next
            }
            _ => output(0, "", ""),
        })
    }

    fn sleep(&mut self, duration: Duration) {
        self.slept += duration;
    }
}

#[test]
fn install_retries_the_transient_bootstrap_race() -> Res<()> {
    let mut runner = Scripted {
        loaded: true,
        bootstraps: VecDeque::from([output(5, "", "Bootstrap failed: 5: Input/output error")]),
        ..Scripted::default()
    };
    let target = format!("gui/501/{SERVICE_LABEL}");
    let pid = install_launchd_with_runner(&mut runner, "gui/501", &target, Path::new("/p.plist"))?;
    assert_eq!(pid, Some(77));
    let verbs: Vec<&str> = runner
        .calls
        .iter()
        .filter_map(|c| c.split(' ').next())
        .collect();
    assert_eq!(
        verbs,
        [
            "bootout",
            "print",
            "enable",
            "bootstrap",
            "bootstrap",
            "kickstart",
            "print"
        ]
    );
    assert!(runner.slept > Duration::ZERO, "backed off before the retry");

    let mut broken = Scripted {
        bootstraps: VecDeque::from([output(1, "", "bad plist")]),
        ..Scripted::default()
    };
    let err = install_launchd_with_runner(&mut broken, "gui/501", &target, Path::new("/p.plist"));
    assert!(err.is_err_and(|e| e.to_string().contains("bad plist")));
    Ok(())
}

#[test]
fn startup_attaches_only_to_a_healthy_swarm_hub() {
    let body =
        r#"{"ok":true,"service":"swarm-runner-hub","version":"2","hub_home":"/h","active_runs":0}"#;
    let healthy = HealthProbeOutcome::HttpResponse {
        status_code: 200,
        body: body.to_owned(),
    };
    let decision = select_startup_mode(&healthy, 7742, Path::new("/h"));
    assert_eq!(
        decision,
        StartupDecision::Attach {
            base_url: "http://127.0.0.1:7742".to_owned()
        }
    );
    assert_eq!(decision.daemon_mode(), DaemonMode::Attached);
    let other = HealthProbeOutcome::HttpResponse {
        status_code: 200,
        body: body.replace("swarm-runner-hub", "something-else"),
    };
    let down = HealthProbeOutcome::Unreachable {
        reason: "refused".to_owned(),
    };
    // Another `--hub-home` owning the port is not ours to attach to.
    let foreign = HealthProbeOutcome::HttpResponse {
        status_code: 200,
        body: body.replace("\"/h\"", "\"/elsewhere\""),
    };
    for probe in [other, down, foreign] {
        assert_eq!(
            select_startup_mode(&probe, 7742, Path::new("/h")),
            StartupDecision::Embed {
                preferred_port: 7742
            }
        );
    }
    let fallback = resolve_embedded_endpoint(7742, false, 50123);
    assert!(fallback.is_some_and(|b| b.used_fallback_port && b.actual_port == 50123));
    assert!(resolve_embedded_endpoint(0, true, 0).is_none());

    let args = |a: &[&str]| a.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
    assert_eq!(classify_desktop_launch(&args(&[])), DesktopLaunchMode::Gui);
    assert_eq!(
        classify_desktop_launch(&args(&["-psn_0_123"])),
        DesktopLaunchMode::Gui
    );
    for cli in [
        &["hub", "--port", "1"][..],
        &["--hub-home", "/h", "status"],
        &["--json", "doctor"],
        &["--version"],
    ] {
        assert_eq!(
            classify_desktop_launch(&args(cli)),
            DesktopLaunchMode::HeadlessCli,
            "{cli:?}"
        );
    }
}

fn repo(id: &str) -> Res<HubRepoEntry> {
    Ok(HubRepoEntry {
        id: RepoId::parse(id)?,
        name: id.to_uppercase(),
        path: format!("/src/{id}"),
        default_base_branch: "main".to_owned(),
        github_enabled: false,
        auto_land_pr: false,
        auto_babysit_pr: false,
        created_at_utc: "2026-01-01T00:00:00Z".to_owned(),
    })
}

fn run(id: &str, repo: &str, state: RunState) -> Res<HubRunEntry> {
    Ok(HubRunEntry {
        id: RunId::parse(id)?,
        repo_id: RepoId::parse(repo)?,
        title: id.to_owned(),
        goal: "g".to_owned(),
        rigour: Rigour::Fast,
        state,
        base_branch: "main".to_owned(),
        base_sha: CommitSha::parse(&"a".repeat(40))?,
        run_branch: format!("swarm/{id}"),
        run_root_path: "/w".to_owned(),
        max_cost_usd: None,
        max_turns_per_worker: 40,
        total_input_tokens: 0,
        total_output_tokens: 0,
        total_cost_usd: None,
        unreported_cost_turns: 0,
        created_at_utc: "2026-01-01T00:00:00Z".to_owned(),
        updated_at_utc: "2026-01-01T00:00:00Z".to_owned(),
        finished_at_utc: None,
        applied_at_utc: None,
    })
}

fn pending_card(run: &str) -> Res<HubDecisionEntry> {
    Ok(HubDecisionEntry {
        card: DecisionCard {
            id: DecisionCardId::parse("d1")?,
            run_id: RunId::parse(run)?,
            kind: DecisionKind::BudgetPause,
            gate_id: None,
            code_tree_oid: None,
            title: "Budget".to_owned(),
            body: String::new(),
            options: Vec::new(),
            status: DecisionStatus::Pending,
            resolution_choice: None,
            resolution_note: None,
            reruns: Vec::new(),
        },
        created_at_utc: "2026-01-01T00:00:00Z".to_owned(),
        resolved_at_utc: None,
    })
}

#[test]
fn tray_summary_and_notifications_fire_once_per_transition() -> Res<()> {
    let repos = [repo("alpha")?, repo("beta")?];
    let running = [
        run("r1", "alpha", RunState::Running)?,
        run("r2", "beta", RunState::Completed)?,
    ];
    let rows = summarize_repos(&repos, &running, &[]);
    let tray = summarize_tray(&rows, DaemonMode::Embedded);
    assert_eq!((tray.running, tray.needs_you), (1, 0));
    assert_eq!(tray.tray_title, "1 running");
    assert_eq!(tray.status_header, "Swarm Hub (embedded) · 1 running");

    let mut tracker = NotificationTracker::new();
    assert!(
        tracker.ingest_snapshot(&rows).is_empty(),
        "cold start is a silent baseline"
    );
    assert!(tracker.is_hydrated());
    assert!(tracker.ingest_snapshot(&rows).is_empty(), "nothing changed");

    let paused = [run("r1", "alpha", RunState::Paused)?, running[1].clone()];
    let rows = summarize_repos(&repos, &paused, &[pending_card("r1")?]);
    assert_eq!(
        summarize_tray(&rows, DaemonMode::Attached).tray_title,
        "1 needs you"
    );
    let fired = tracker.ingest_snapshot(&rows);
    assert_eq!(fired.len(), 1);
    assert_eq!(fired[0].kind, NotificationKind::NeedsDecision);
    assert_eq!(fired[0].title, "ALPHA needs a decision");
    assert_eq!(
        format_deep_link_fragment(&fired[0].target),
        "#desktop?repo=alpha&run=r1"
    );
    assert!(tracker.ingest_snapshot(&rows).is_empty(), "no repeat");

    let done = DomainEvent::RunCompleted {
        run_id: RunId::parse("r1")?,
        repo_id: RepoId::parse("alpha")?,
        head_sha: CommitSha::parse(&"b".repeat(40))?,
        waived_gates: Vec::new(),
    };
    let note = tracker.ingest_event(&done).ok_or("no completion notice")?;
    assert_eq!(note.kind, NotificationKind::Completed);
    assert!(
        tracker.ingest_event(&done).is_none(),
        "duplicate event suppressed"
    );
    // A live card says what it asks.
    let opened = DomainEvent::DecisionOpened {
        run_id: RunId::parse("r1")?,
        card_id: swarm_core::ids::DecisionCardId::parse("dc-2")?,
        kind: swarm_core::gates::DecisionKind::EnvironmentFault,
        title: "Check `full_check` could not run on this machine (proof-3)".to_owned(),
        excerpt: "cargo: not found".to_owned(),
    };
    let asked = tracker.ingest_event(&opened).ok_or("no decision notice")?;
    assert_eq!(asked.title, "ALPHA needs a decision");
    assert_eq!(
        asked.body,
        "Check `full_check` could not run on this machine (proof-3)"
    );
    let unknown = DomainEvent::RunCompleted {
        run_id: RunId::parse("zz")?,
        repo_id: RepoId::parse("alpha")?,
        head_sha: CommitSha::parse(&"c".repeat(40))?,
        waived_gates: Vec::new(),
    };
    assert!(
        tracker.ingest_event(&unknown).is_none(),
        "unknown runs wait for a snapshot"
    );
    let target = DeepLinkTarget {
        repo_id: "a b".to_owned(),
        run_id: None,
    };
    assert_eq!(format_deep_link_fragment(&target), "#desktop?repo=a%20b");
    Ok(())
}

async fn nocost_service(
    repo: &Path,
    home: &Path,
    hold: std::sync::Arc<std::sync::atomic::AtomicBool>,
) -> Res<swarm_app::AppService> {
    use std::sync::{Arc, atomic::Ordering};
    use swarm_core::{ports::DriverKind, types::UsageMetrics};

    crate::common::init_git_repo(repo, None)?;
    crate::common::write(repo, ".swarm.toml", "[project]\njigs = [\"sh\"]\n")?;
    crate::common::write(repo, ".swarm/jigs/sh/check", "#!/bin/sh\nexit 0\n")?;
    crate::common::write(repo, "src/base.txt", "base\n")?;
    crate::common::git(repo, &["add", "-A"])?;
    crate::common::git(repo, &["commit", "-q", "-m", "initial"])?;
    crate::common::write(
        home,
        "owner-config.toml",
        "[sandbox]\nmode = \"off\"\n[models.default]\ndriver = \"claude_cli\"\nprovider = \"anthropic\"\nmodel = \"claude-sonnet\"\n",
    )?;
    let opts = crate::common::base_engine_opts(home, vec![DriverKind::ClaudeCli]);
    let driver = swarm_drivers::MockDriverExecutor::with_handler(move |req| {
        let start = std::time::Instant::now();
        while hold.load(Ordering::SeqCst) && start.elapsed() < Duration::from_secs(30) {
            std::thread::sleep(Duration::from_millis(20));
        }
        std::fs::write(Path::new(&req.workspace_path).join("src/tweak.txt"), "ok\n")
            .map_err(|e| swarm_drivers::DriverError::Protocol(e.to_string()))?;
        Ok(swarm_drivers::MockDriverExecutor::completed(
            "sess-nocost",
            r#"{"summary":"built without cost"}"#,
            UsageMetrics {
                input_tokens: 42,
                output_tokens: 7,
                cost_usd: None,
                ..UsageMetrics::default()
            },
        ))
    });
    Ok(swarm_app::AppService::open(
        opts,
        Arc::new(driver),
        swarm_checks::ProjectCheckRegistry::new(),
        Arc::new(swarm_github::MockGithubClient::new()) as Arc<dyn swarm_github::GithubClient>,
    )
    .await?)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn live_activity_unreported_cost_and_steps_run_state() -> Res<()> {
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };
    use swarm_core::types::{MemberRecord, MemberState};

    let tmp = tempfile::tempdir()?;
    let (repo, home) = (tmp.path().join("repo"), tmp.path().join("hub"));
    let hold = Arc::new(AtomicBool::new(true));
    let service = nocost_service(&repo, &home, Arc::clone(&hold)).await?;
    let launched =
        crate::common::register_and_launch(&service, &repo, false, "Obs", Rigour::Tweak, None)
            .await?;

    let start = std::time::Instant::now();
    let working = loop {
        let snap = service.run_snapshot(&launched.run_id).await?;
        if let Some(m) = snap
            .members
            .iter()
            .find(|m| m.state == MemberState::Working)
        {
            break m.clone();
        }
        assert!(start.elapsed() < Duration::from_secs(30), "no working");
        tokio::time::sleep(Duration::from_millis(25)).await;
    };
    assert!(
        working
            .current_turn_started_at
            .as_deref()
            .is_some_and(|s| !s.is_empty())
            && working
                .last_activity_at
                .as_deref()
                .is_some_and(|s| !s.is_empty())
    );
    assert_eq!(
        service
            .inspect_steps(&launched.run_id, None)
            .await?
            .run_state,
        Some(RunState::Running)
    );

    hold.store(false, Ordering::SeqCst);
    let done = crate::common::wait_snapshot(&service, &launched.run_id, |s| {
        s.state == RunState::Completed
    })
    .await?;
    let finished = done
        .members
        .iter()
        .find(|m| m.name == working.name)
        .ok_or("missing member")?;
    assert_eq!(
        (finished.state, &finished.current_turn_started_at),
        (MemberState::Waiting, &None)
    );
    assert!(
        finished
            .last_activity_at
            .as_deref()
            .is_some_and(|s| !s.is_empty())
    );
    let unc = done.snapshot.unreported_cost_turns;
    assert!(unc >= 1 && done.run.unreported_cost_turns == unc);
    let listed = service.list_runs(None).await?;
    let found = listed
        .runs
        .iter()
        .find(|r| r.id == launched.run_id)
        .ok_or("missing")?;
    assert_eq!(found.unreported_cost_turns, unc);

    let all_steps = service.inspect_steps(&launched.run_id, None).await?;
    assert_eq!(all_steps.run_state, Some(RunState::Completed));
    let first_id = all_steps.steps.first().ok_or("no steps")?.id().to_owned();
    let one = service
        .inspect_steps(&launched.run_id, Some(&first_id))
        .await?;
    assert_eq!(
        (one.run_state, one.steps.len()),
        (Some(RunState::Completed), 1)
    );

    let legacy_member: MemberRecord = serde_json::from_value(serde_json::json!({
        "name": "b1", "role": "builder", "lens": null, "blinded": false, "ticket_id": null,
        "provider": "anthropic", "model": "claude", "worktree_path": null, "state": "waiting",
        "session_id": null, "turns_used": 1
    }))?;
    assert!(
        legacy_member.current_turn_started_at.is_none() && legacy_member.last_activity_at.is_none()
    );
    let legacy_steps: swarm_app::StepsResponse =
        serde_json::from_value(serde_json::json!({"steps": []}))?;
    assert_eq!(legacy_steps.run_state, None);
    service.shutdown().await;
    Ok(())
}
