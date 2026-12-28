//! `BuildJobLimiter` concurrency cap and the singleflight, tree-OID keyed `CheckCache`.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use swarm_checks::{
    BoxFuture, BuildJobLimiter, CheckCache, CheckCacheKey, CheckContext, CheckError, CheckRunner,
    JigRegistry, ProjectCheck, ProjectCheckRegistry, default_max_build_jobs,
};
use swarm_core::gates::ProofKind;
use swarm_core::ports::{CheckOutcome, CheckStatus, ProjectCheckSpec, ProjectCheckTrigger};
use tokio::task::JoinSet;

use crate::common::{Repo, TestResult, bump, count};

#[test]
fn limiter_validates_and_reports_permits() -> TestResult {
    assert!(matches!(
        BuildJobLimiter::new(0),
        Err(CheckError::InvalidInput(_))
    ));
    assert!((1..=4).contains(&default_max_build_jobs()));
    let limiter = BuildJobLimiter::new(3)?;
    assert_eq!((limiter.max_permits(), limiter.available_permits()), (3, 3));
    for (cpus, jobs, want) in [(8, 2, 4), (8, 4, 2), (4, 1, 4), (16, 4, 4), (1, 4, 1)] {
        assert_eq!(
            BuildJobLimiter::per_job_parallelism_for(cpus, jobs),
            want,
            "cpus={cpus} jobs={jobs}"
        );
    }
    let mut env =
        std::collections::BTreeMap::from([("CARGO_BUILD_JOBS".to_owned(), "7".to_owned())]);
    limiter.apply_parallelism_env(&mut env);
    let expected = limiter.per_job_parallelism().to_string();
    assert_eq!(env.get("CARGO_BUILD_JOBS").map(String::as_str), Some("7"));
    assert_eq!(
        env.get("NEXTEST_TEST_THREADS").map(String::as_str),
        Some(expected.as_str())
    );
    assert_eq!(
        env.get("RUST_TEST_THREADS").map(String::as_str),
        Some(expected.as_str())
    );
    Ok(())
}

/// Runs an overlap-measuring script: each run drops a marker, logs how many markers exist,
/// sleeps, then removes its marker.
struct OverlapCheck {
    script: std::path::PathBuf,
}

impl ProjectCheck for OverlapCheck {
    fn id(&self) -> &'static str {
        "overlap"
    }

    fn spec(&self) -> ProjectCheckSpec {
        ProjectCheckSpec {
            id: "overlap".to_owned(),
            description: "test".to_owned(),
            trigger: ProjectCheckTrigger::Always,
        }
    }

    fn run<'a>(&'a self, ctx: &'a CheckContext) -> BoxFuture<'a, Result<CheckOutcome, CheckError>> {
        Box::pin(async move {
            let mut cmd = if cfg!(windows) {
                let mut c = swarm_sandbox::platform::command_with_path("sh");
                c.arg(&self.script);
                c
            } else {
                tokio::process::Command::new(&self.script)
            };
            let status = cmd.stdin(std::process::Stdio::null()).status().await?;
            let st = if status.success() {
                CheckStatus::Passed
            } else {
                CheckStatus::Failed
            };
            Ok(ctx.outcome(
                ProofKind::ProjectCheck("overlap".to_owned()),
                st,
                String::new(),
                None,
                0,
            ))
        })
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn limiter_caps_concurrent_check_scripts() -> TestResult {
    let repo = Repo::new()?;
    let base = repo.commit("base")?;
    let (running, log) = (
        repo.scratch().join("running"),
        repo.scratch().join("overlap.log"),
    );
    std::fs::create_dir_all(&running)?;
    let body = format!(
        "m='{r}'/$$; : > \"$m\"; ls '{r}' | wc -l >> '{log}'; sleep 0.5; rm -f \"$m\"",
        r = running.to_string_lossy().replace('\\', "/"),
        log = log.to_string_lossy().replace('\\', "/")
    );
    let script = crate::common::script(repo.scratch(), "overlap.sh", &body)?;
    let mut registry = ProjectCheckRegistry::new();
    registry.register(Arc::new(OverlapCheck { script }))?;
    let (registry, limiter) = (Arc::new(registry), BuildJobLimiter::new(2)?);
    let ctx = Arc::new(repo.ctx(&base, &base).await?);

    let mut set = JoinSet::new();
    for _ in 0..6 {
        let (registry, limiter, ctx) = (Arc::clone(&registry), limiter.clone(), Arc::clone(&ctx));
        // A fresh cache per job so singleflight does not coalesce them.
        set.spawn(async move {
            registry
                .run_check("overlap", &ctx, &limiter, &CheckCache::new())
                .await
        });
    }
    while let Some(joined) = set.join_next().await {
        assert_eq!(joined??.status, CheckStatus::Passed);
    }
    let peaks: Vec<usize> = std::fs::read_to_string(&log)?
        .lines()
        .map(|l| l.trim().parse())
        .collect::<Result<_, _>>()?;
    assert_eq!(peaks.len(), 6);
    assert_eq!(peaks.iter().max(), Some(&2), "{peaks:?}");
    assert_eq!(limiter.available_permits(), 2);
    Ok(())
}

fn outcome(ctx: &CheckContext, status: CheckStatus) -> CheckOutcome {
    ctx.outcome(ProofKind::FullCheck, status, String::new(), None, 0)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_identical_requests_run_once_and_transients_are_not_cached() -> TestResult {
    let repo = Repo::new()?;
    let base = repo.commit("base")?;
    let ctx = repo.ctx(&base, &base).await?;
    let cache = CheckCache::new();
    let runs = AtomicUsize::new(0);
    let key = |extra: &str| CheckCacheKey {
        code_tree_oid: ctx.code_tree_oid.clone(),
        kind: ProofKind::FullCheck,
        extra_key: extra.to_owned(),
    };
    let slow = |status| {
        let (runs, ctx) = (&runs, &ctx);
        move || async move {
            runs.fetch_add(1, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(200)).await;
            Ok(outcome(ctx, status))
        }
    };
    let (a, b) = tokio::join!(
        cache.get_or_run(key("x"), slow(CheckStatus::Passed)),
        cache.get_or_run(key("x"), slow(CheckStatus::Passed)),
    );
    assert_eq!(a?, b?);
    assert_eq!(runs.load(Ordering::SeqCst), 1);
    assert!(cache.get(&key("x")).is_some());

    runs.store(0, Ordering::SeqCst);
    for _ in 0..2 {
        let got = cache
            .get_or_run(key("env"), slow(CheckStatus::EnvironmentFailure))
            .await?;
        assert_eq!(got.status, CheckStatus::EnvironmentFailure);
    }
    assert_eq!(runs.load(Ordering::SeqCst), 2);
    assert!(cache.get(&key("env")).is_none());

    // A `Failed` run may be flaky and an artifact commit is tied to its commit: neither sticks.
    let failed = cache
        .get_or_run(key("f"), slow(CheckStatus::Failed))
        .await?;
    assert_eq!(failed.status, CheckStatus::Failed);
    let mut with_artifact = outcome(&ctx, CheckStatus::Passed);
    with_artifact.artifact_commit = Some(ctx.commit_sha.clone());
    cache
        .get_or_run(key("a"), || async { Ok(with_artifact) })
        .await?;
    let err = cache
        .get_or_run(key("e"), || async {
            Err(CheckError::InvalidInput("boom".to_owned()))
        })
        .await;
    assert!(err.is_err());
    for k in ["f", "a", "e"] {
        assert!(cache.get(&key(k)).is_none(), "{k} must not stay cached");
    }
    assert_eq!(cache.len(), 1, "only the clean pass remains");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn full_check_is_coalesced_and_survives_formal_artifact_commits() -> TestResult {
    let repo = Repo::new()?;
    let counter = repo.scratch().join("jig-runs");
    repo.script(
        ".swarm/jigs/count/check",
        &format!("{}; sleep 0.3", bump(&counter)),
    )?;
    let base = repo.commit("base")?;
    let jigs = JigRegistry::load_at_base(&repo.path, &base, &["count".to_owned()]).await?;
    let runner = CheckRunner::new(
        jigs,
        ProjectCheckRegistry::new(),
        BuildJobLimiter::new(2)?,
        Arc::new(CheckCache::new()),
    );

    let ctx_a = repo.ctx(&base, &base).await?;
    let (x, y) = tokio::join!(runner.run_full_check(&ctx_a), runner.run_full_check(&ctx_a));
    assert_eq!(
        (x?.status, y?.status),
        (CheckStatus::Passed, CheckStatus::Passed)
    );
    assert_eq!(count(&counter), 1, "singleflight must run the jig once");

    repo.write(".swarm/formal/Spec.tla", "---- MODULE Spec ----\n====\n")?;
    let formal = repo.commit("formal artifact")?;
    let ctx_b = repo.ctx(&base, &formal).await?;
    assert_eq!(ctx_b.code_tree_oid, ctx_a.code_tree_oid);
    let hit = runner.run_full_check(&ctx_b).await?;
    assert_eq!(count(&counter), 1, "formal-only commit must hit the cache");
    assert_eq!(hit.commit_sha, formal);
    assert_eq!(hit.status, CheckStatus::Passed);

    repo.write("src/lib.rs", "pub fn b() {}\n")?;
    let code = repo.commit("code change")?;
    runner
        .run_full_check(&repo.ctx(&base, &code).await?)
        .await?;
    assert_eq!(count(&counter), 2, "a code change must re-run");
    Ok(())
}

#[tokio::test]
async fn approved_check_cache_does_not_restamp_outcomes_across_commits() -> TestResult {
    let repo = Repo::new()?;
    let count_path = repo.scratch().join("verified-runs");
    repo.script(".swarm/jigs/count/check", &bump(&count_path))?;
    let base = repo.commit("base")?;
    let jigs = JigRegistry::load_at_base(&repo.path, &base, &["count".to_owned()]).await?;
    let runner = CheckRunner::new(
        jigs,
        ProjectCheckRegistry::new(),
        BuildJobLimiter::new(1)?,
        Arc::new(CheckCache::per_commit()),
    );
    let before = repo.ctx(&base, &base).await?;
    runner.run_full_check(&before).await?;
    repo.write(".swarm/formal/Spec.tla", "---- MODULE Spec ----\n====\n")?;
    let formal = repo.commit("same code, different proof")?;
    let after = repo.ctx(&base, &formal).await?;
    assert_eq!(before.code_tree_oid, after.code_tree_oid);
    assert_eq!(runner.run_full_check(&after).await?.commit_sha, formal);
    runner.run_full_check(&after).await?;
    assert_eq!(count(&count_path), 2);
    Ok(())
}
