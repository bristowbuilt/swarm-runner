//! Real-path drill running the built-in `rust` jig (no `[checks]` override) on a real small
//! Cargo crate with a failing base test: (a) unchanged -> Inherited, (b) compile error -> New,
//! (c) second failing test -> New, (d) clippy error -> New, plus `pr_summary` omitting fixed
//! baseline failures and `cargo test --quiet` (`SWARM_DISABLE_NEXTEST=1`) parity.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};
use swarm_core::controls::Actor;

use swarm_app::{
    AppService, LaunchRunRequest, PrLandRequest, RegisterRepoRequest, ResolveDecisionRequest,
    UpdateRepoRequest,
};
use swarm_checks::{ProjectCheckRegistry, RepoCheckSpec, prepare_repo_check};
use swarm_core::baseline::{
    BASELINE_PROCEED_CHOICE, BaselineFailure, BaselineMatch, compare_failure_to_baseline,
};
use swarm_core::gates::{DecisionCard, ProofKind};
use swarm_core::ids::RunId;
use swarm_core::ports::{CheckStatus, DriverKind, TurnOutcome, TurnRequest};
use swarm_core::scheduler::RunState;
use swarm_core::types::{Rigour, RoleId, UsageMetrics, VerifierLens};
use swarm_drivers::recovery::RecoveryPolicy;
use swarm_drivers::{DriverError, MockDriverExecutor};
use swarm_engine::EngineOptions;
use swarm_github::MockGithubClient;

use crate::common::{Res, git, write};

const BASE_CARGO_TOML: &str =
    "[package]\nname = \"tiny_baseline_crate\"\nversion = \"0.1.0\"\nedition = \"2021\"\n";

fn crate_src(fn_body: &str, legacy_expected: i32, extra_test: &str) -> String {
    format!(
        "pub fn add(a: i32, b: i32) -> i32 {{\n    {fn_body}\n}}\n\n\
         #[cfg(test)]\nmod tests {{\n    use super::*;\n\n    \
         #[test]\n    fn ok_test() {{\n        assert_eq!(add(1, 2), 3);\n    }}\n\n    \
         #[test]\n    fn legacy_broken() {{\n        assert_eq!(add(1, 1), {legacy_expected});\n    }}\n\
         {extra_test}}}\n"
    )
}

fn init_rust_repo(tmp: &Path) -> Res<(PathBuf, PathBuf)> {
    let (origin, repo, home) = (tmp.join("origin.git"), tmp.join("repo"), tmp.join("hub"));
    for d in [&origin, &repo, &home] {
        std::fs::create_dir_all(d)?;
    }
    git(&origin, &["init", "--bare", "-q"])?;
    git(&repo, &["init", "-q", "-b", "main"])?;
    for (k, v) in [
        ("user.name", "Owner"),
        ("user.email", "owner@example.com"),
        ("commit.gpgsign", "false"),
    ] {
        git(&repo, &["config", k, v])?;
    }
    git(
        &repo,
        &["remote", "add", "origin", &origin.to_string_lossy()],
    )?;
    write(&repo, ".gitignore", "/target\nCargo.lock\n")?;
    write(&repo, "Cargo.toml", BASE_CARGO_TOML)?;
    write(&repo, "src/lib.rs", &crate_src("a + b", 3, ""))?;
    git(&repo, &["add", "-A"])?;
    git(
        &repo,
        &["commit", "-q", "-m", "initial crate with failing base test"],
    )?;
    git(&repo, &["push", "-q", "-u", "origin", "main"])?;
    Ok((repo, home))
}

async fn settle(service: &AppService, run_id: &RunId, want: RunState) -> Res<()> {
    let start = Instant::now();
    loop {
        let snap = service.run_snapshot(run_id).await?.snapshot;
        if snap.state == want {
            return Ok(());
        }
        if start.elapsed() > Duration::from_secs(60)
            || matches!(
                snap.state,
                RunState::Completed | RunState::Cancelled | RunState::Paused
            )
        {
            return Err(format!(
                "run is {:?}, wanted {want:?}; pause_reason={:?}; decisions={:?}",
                snap.state, snap.pause_reason, snap.decisions
            )
            .into());
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn proceed_baseline(service: &AppService, run_id: &RunId) -> Res<DecisionCard> {
    settle(service, run_id, RunState::Paused).await?;
    let snap = service.run_snapshot(run_id).await?.snapshot;
    let card = snap
        .decisions
        .last()
        .cloned()
        .ok_or("expected baseline card")?;
    service
        .resolve_decision(
            run_id,
            &card.id,
            ResolveDecisionRequest {
                approved: true,
                choice: Some(BASELINE_PROCEED_CHOICE.to_owned()),
                ..ResolveDecisionRequest::default()
            },
            Actor::Owner,
        )
        .await?;
    Ok(card)
}

/// Real Rust jig end-to-end drill through `AppService`, `WorkflowScheduler`, `CheckRunner`,
/// and `pr_summary`: (a) clean addition -> Inherited + PR lists matched failure; (b) clippy
/// error alongside known test -> New -> fix ticket fixes all -> PR omits inherited failures;
/// (c) second failing test -> New -> fix ticket removes it -> Inherited.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn real_rust_jig_matches_inherited_and_rejects_clippy_and_second_test_end_to_end() -> Res<()>
{
    let tmp = tempfile::tempdir()?;
    let (repo, home) = init_rust_repo(tmp.path())?;
    let scenario = Arc::new(AtomicUsize::new(0));
    let scenario_c = Arc::clone(&scenario);
    let exc_count = Arc::new(AtomicUsize::new(0));
    let exc_c = Arc::clone(&exc_count);

    let mock = Arc::new(MockDriverExecutor::with_handler(
        move |req: &TurnRequest| -> Result<TurnOutcome, DriverError> {
            let ws = Path::new(&req.workspace_path);
            let ok = |json: &str| {
                Ok(MockDriverExecutor::completed(
                    "sess-r",
                    json,
                    UsageMetrics::default(),
                ))
            };
            match (req.role, req.lens) {
                (RoleId::Coordinator, _) if req.prompt.contains("final_check_failed") => {
                    exc_c.fetch_add(1, Ordering::SeqCst);
                    ok(
                        r#"{"action":"append_tickets","tickets":[{"id":"fix1","title":"Fix","goal":"fix","owned_paths":["src/**"]}]}"#,
                    )
                }
                (RoleId::Coordinator, _) => ok(
                    r#"{"tickets":[{"id":"t1","title":"T1","goal":"edit","owned_paths":["src/**"]}]}"#,
                ),
                (RoleId::Builder, _) => {
                    let mode = scenario_c.load(Ordering::SeqCst);
                    let is_fix = req.member.as_str().contains("fix1");
                    let body = match (mode, is_fix) {
                        (1, false) => crate_src(
                            "if a == a {\n        a + b\n    } else {\n        a + b\n    }",
                            3,
                            "",
                        ),
                        (1, true) => crate_src("a + b", 2, ""),
                        (2, false) => crate_src(
                            "a + b",
                            3,
                            "\n    #[test]\n    fn second_broken() {\n        assert_eq!(add(2, 2), 5);\n    }\n",
                        ),
                        _ => crate_src(
                            "a + b",
                            3,
                            "\n    #[test]\n    fn extra_ok() {\n        assert_eq!(add(2, 3), 5);\n    }\n",
                        ),
                    };
                    write(ws, "src/lib.rs", &body)
                        .map_err(|e| DriverError::Protocol(e.to_string()))?;
                    ok(r#"{"summary":"updated src/lib.rs"}"#)
                }
                (RoleId::Verifier, Some(VerifierLens::DiffReview)) => {
                    ok(r#"{"approved":true,"summary":"ok","reviewed_files":["src/lib.rs"]}"#)
                }
                _ => ok("{}"),
            }
        },
    ));

    write(
        &home,
        "owner-config.toml",
        "[sandbox]\nmode = \"off\"\n\n\
         [models.default]\ndriver = \"claude_cli\"\nprovider = \"anthropic\"\nmodel = \"claude-sonnet\"\n\n\
         [models.roles.verifier]\ndriver = \"claude_cli\"\nprovider = \"openai\"\nmodel = \"gpt-5\"\n",
    )?;
    let mut opts = EngineOptions::new(&home);
    opts.global_config_path = Some(home.join("owner-config.toml"));
    opts.available_drivers = Some(vec![DriverKind::ClaudeCli]);
    opts.check_timeout = Duration::from_secs(120);
    opts.recovery = RecoveryPolicy {
        retry_backoff: Duration::from_millis(5),
        rate_limit_backoff: Duration::from_millis(5),
        max_rate_limit_retries: 0,
    };
    opts.mcp_bridge_command = Some(vec!["/bin/false".to_owned()]);
    let github = Arc::new(MockGithubClient::new());
    let service = AppService::open(
        opts,
        mock,
        ProjectCheckRegistry::new(),
        Arc::clone(&github) as _,
    )
    .await?;
    let reg = service
        .register_repo(
            RegisterRepoRequest {
                path: repo.to_string_lossy().into_owned(),
                name: None,
            },
            Actor::Owner,
        )
        .await?;
    service
        .update_repo(
            &reg.id,
            UpdateRepoRequest {
                default_base_branch: None,
                github_enabled: Some(true),
            },
            Actor::Owner,
        )
        .await?;

    let launch = |title: &str| LaunchRunRequest {
        repo_id: reg.id.clone(),
        title: title.to_owned(),
        goal: "edit lib.rs".to_owned(),
        rigour: Rigour::Fast,
        max_cost_usd: None,
        opt_in_flags: BTreeSet::new(),
    };

    // (a) Clean addition -> Inherited, zero fix tickets, PR lists matched failure.
    scenario.store(0, Ordering::SeqCst);
    let run_a = service
        .launch_run(launch("case-a"), Actor::Owner)
        .await?
        .run_id;
    proceed_baseline(&service, &run_a).await?;
    settle(&service, &run_a, RunState::Completed).await?;
    assert_eq!(exc_count.load(Ordering::SeqCst), 0);
    let snap_a = service.run_snapshot(&run_a).await?.snapshot;
    let final_a = snap_a
        .proofs
        .iter()
        .rev()
        .find(|p| p.kind == ProofKind::FullCheck)
        .ok_or("missing final proof a")?;
    assert!(final_a.inherited_from_baseline);
    let pr_a = service
        .land_pr(&run_a, PrLandRequest { draft: false }, Actor::Owner)
        .await?;
    let (_, body_a) = github.pr_text(pr_a.number).ok_or("missing PR a body")?;
    assert!(body_a.contains("Inherited baseline failures"), "{body_a}");

    // (b) Clippy error alongside known test -> New -> fix ticket fixes all -> PR omits section.
    scenario.store(1, Ordering::SeqCst);
    let run_b = service
        .launch_run(launch("case-b"), Actor::Owner)
        .await?
        .run_id;
    proceed_baseline(&service, &run_b).await?;
    settle(&service, &run_b, RunState::Completed).await?;
    assert_eq!(exc_count.load(Ordering::SeqCst), 1);
    let snap_b = service.run_snapshot(&run_b).await?.snapshot;
    let final_b = snap_b
        .proofs
        .iter()
        .rev()
        .find(|p| p.kind == ProofKind::FullCheck)
        .ok_or("missing final proof b")?;
    assert_eq!(final_b.status, CheckStatus::Passed);
    assert!(!final_b.inherited_from_baseline);
    let pr_b = service
        .land_pr(&run_b, PrLandRequest { draft: false }, Actor::Owner)
        .await?;
    let (_, body_b) = github.pr_text(pr_b.number).ok_or("missing PR b body")?;
    assert!(!body_b.contains("Inherited baseline failures"), "{body_b}");

    // (c) Second failing test -> New -> fix ticket removes it -> Inherited.
    scenario.store(2, Ordering::SeqCst);
    let run_c = service
        .launch_run(launch("case-c"), Actor::Owner)
        .await?
        .run_id;
    proceed_baseline(&service, &run_c).await?;
    settle(&service, &run_c, RunState::Completed).await?;
    assert_eq!(exc_count.load(Ordering::SeqCst), 2);

    service.shutdown().await;
    Ok(())
}

async fn run_full_rust_check(
    home: &Path,
    repo: &Path,
    disable_nextest: bool,
) -> Res<swarm_core::ports::CheckOutcome> {
    let head = swarm_git::tree::rev_parse_head(repo).await?;
    let mut prepared = prepare_repo_check(RepoCheckSpec {
        global_config_path: Some(&home.join("owner-config.toml")),
        repo_path: repo,
        worktree_path: repo,
        base_sha: head.clone(),
        head_sha: head,
        verify_sandbox_override: None,
        hub_home: None,
        workspaces_root: None,
        keep_workspace_paths: &[],
        opt_in_flags: BTreeSet::new(),
        timeout: Duration::from_secs(120),
        limiter: None,
        cache: None,
    })
    .await?;
    if disable_nextest {
        prepared
            .ctx
            .env
            .insert("SWARM_DISABLE_NEXTEST".to_owned(), "1".to_owned());
    }
    Ok(prepared.runner.run_full_check(&prepared.ctx).await?)
}

/// Real Rust jig directly through `swarm-checks` in BOTH modes (default `cargo-nextest` and
/// `SWARM_DISABLE_NEXTEST=1` `cargo test --quiet`): (a) nothing breaking -> Inherited,
/// (b) compile error -> New, (c) second failing test -> New, (d) clippy error -> New.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn real_rust_jig_nextest_and_quiet_match_inherited_and_catch_compile_and_second_test()
-> Res<()> {
    for disable_nextest in [false, true] {
        let tmp = tempfile::tempdir()?;
        let (repo, home) = init_rust_repo(tmp.path())?;
        write(&home, "owner-config.toml", "[sandbox]\nmode = \"off\"\n")?;

        let base_out = run_full_rust_check(&home, &repo, disable_nextest).await?;
        assert_eq!(base_out.status, CheckStatus::Failed);
        let base_sig = base_out
            .failure_signature
            .clone()
            .ok_or("missing structured failure signature on base")?;
        assert_eq!(base_sig.failed_stages, vec!["rust:test"]);
        assert!(
            base_sig
                .failed_tests
                .iter()
                .any(|t| t.ends_with("tests::legacy_broken")),
            "disable_nextest={disable_nextest}: {base_sig:?}"
        );
        let known = vec![BaselineFailure {
            step: "proof-1".to_owned(),
            signature: base_sig,
            summary: base_out.summary,
            output_excerpt: base_out.output_excerpt,
        }];

        // (a) Nothing breaking -> Inherited
        let sig_a = run_full_rust_check(&home, &repo, disable_nextest)
            .await?
            .failure_signature
            .ok_or("missing sig a")?;
        assert!(matches!(
            compare_failure_to_baseline(&known, &sig_a),
            BaselineMatch::Inherited { .. }
        ));

        // (b) Compile error -> New
        write(&repo, "src/lib.rs", &crate_src("\"broken\"", 3, ""))?;
        let sig_b = run_full_rust_check(&home, &repo, disable_nextest)
            .await?
            .failure_signature
            .ok_or("missing sig b")?;
        assert!(matches!(
            compare_failure_to_baseline(&known, &sig_b),
            BaselineMatch::New { .. }
        ));

        // (c) Second failing test -> New
        write(
            &repo,
            "src/lib.rs",
            &crate_src(
                "a + b",
                3,
                "\n    #[test]\n    fn second_broken() {\n        assert_eq!(add(2, 2), 5);\n    }\n",
            ),
        )?;
        let sig_c = run_full_rust_check(&home, &repo, disable_nextest)
            .await?
            .failure_signature
            .ok_or("missing sig c")?;
        assert!(matches!(
            compare_failure_to_baseline(&known, &sig_c),
            BaselineMatch::New { reason } if reason.contains("second_broken")
        ));

        // (d) Clippy error alongside legacy_broken -> New
        write(
            &repo,
            "src/lib.rs",
            &crate_src(
                "if a == a {\n        a + b\n    } else {\n        a + b\n    }",
                3,
                "",
            ),
        )?;
        let sig_d = run_full_rust_check(&home, &repo, disable_nextest)
            .await?
            .failure_signature
            .ok_or("missing sig d")?;
        assert!(matches!(
            compare_failure_to_baseline(&known, &sig_d),
            BaselineMatch::New { reason } if reason.contains("rust:clippy")
        ));
    }
    Ok(())
}
