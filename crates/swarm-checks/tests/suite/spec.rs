//! Red-test + anti-hollow evidence (real `cargo test`) and locked-hash spec test runs.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use swarm_checks::{
    BuildJobLimiter, CheckCache, CheckError, CheckRunner, JigRegistry, ProjectCheckRegistry,
};
use swarm_core::ids::{CommitSha, MemberName, SpecId, TicketId};
use swarm_core::ports::{CheckOutcome, CheckStatus};
use swarm_core::spec::{CriterionVerdict, RedTestEvidence, SpecRecord, SpecState, SpecVerdict};

use crate::common::{Repo, Res, TestResult, write};
use crate::counts::{
    UNITTEST_FAILURE, UNITTEST_LOADER_ERROR, UNITTEST_MIXED, UNITTEST_OK, UNITTEST_SKIPPED,
    unittest_mixed_collection_error,
};

const T: Duration = Duration::from_secs(300);

fn runner() -> Res<CheckRunner> {
    Ok(CheckRunner::new(
        JigRegistry::default(),
        ProjectCheckRegistry::new(),
        BuildJobLimiter::new(1)?,
        Arc::new(CheckCache::new()),
    )
    .with_default_timeout(T))
}

/// `CheckRunner::verify_red_test` on the repo checkout at `commit`.
async fn verify_red_test(
    repo: &Repo,
    commit: &CommitSha,
    spec: &SpecRecord,
    cmd: &[String],
) -> Result<(RedTestEvidence, CheckOutcome), CheckError> {
    let ctx = repo
        .ctx(commit, commit)
        .await
        .map_err(|e| CheckError::InvalidInput(e.to_string()))?;
    let runner = runner().map_err(|e| CheckError::InvalidInput(e.to_string()))?;
    runner.verify_red_test(&ctx, spec, cmd).await
}
pub(crate) const TEST_PATH: &str = "tests/red.rs";
pub(crate) const RED_TEST: &str = "#[test]\nfn adds() {\n    assert_eq!(red::add(1, 2), 3);\n}\n";
const HOLLOW_TEST: &str = "#[test]\nfn adds() {\n    assert_eq!(2, 2);\n}\n";

fn draft(commit: &CommitSha) -> Res<SpecRecord> {
    Ok(SpecRecord::new_draft(
        SpecId::parse("spec-1")?,
        TicketId::parse("t-1")?,
        1,
        MemberName::parse("spec-author")?,
        commit.clone(),
        &[TEST_PATH.to_owned()],
        Vec::new(),
    )?)
}

/// A one-crate cargo project whose `add` is a stub, plus `tests/red.rs` with `test_body`.
fn red_crate(repo: &Repo, lib: &str, test_body: &str) -> Res<Vec<String>> {
    let dir = &repo.path;
    write(
        dir,
        "Cargo.toml",
        "[package]\nname = \"red\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[workspace]\n",
    )?;
    write(dir, "src/lib.rs", lib)?;
    write(dir, TEST_PATH, test_body)?;
    let target = repo.scratch().join("target").display().to_string();
    Ok([
        "cargo",
        "test",
        "--offline",
        "--color",
        "never",
        "--target-dir",
        &target,
    ]
    .map(str::to_owned)
    .to_vec())
}

#[tokio::test]
async fn real_failing_non_hollow_test_is_valid_red_evidence() -> TestResult {
    let repo = Repo::new()?;
    let cmd = red_crate(
        &repo,
        "pub fn add(a: u32, b: u32) -> u32 { a * b }\n",
        RED_TEST,
    )?;
    let commit = repo.commit("red")?;
    let (ev, run) = verify_red_test(&repo, &commit, &draft(&commit)?, &cmd).await?;
    assert!(ev.compiled, "{}", ev.detail);
    assert!(ev.failed_tests >= 1 && ev.total_tests >= 1, "{}", ev.detail);
    assert!(ev.non_hollow, "{}", ev.detail);
    assert!(ev.is_valid_red_test());
    assert_eq!(run.status, CheckStatus::Passed, "{}", run.summary);
    Ok(())
}

#[tokio::test]
async fn unittest_recount_needs_the_original_commit_and_exact_event_counts() -> TestResult {
    let repo = Repo::new()?;
    let path = "test_math.py";
    repo.write(
        path,
        r"import unittest

class Math(unittest.TestCase):
    def test_roundtrip(self):
        for i in range(5):
            with self.subTest(i=i):
                self.assertEqual(i + 1, i)
    def test_other(self):
        self.assertEqual(len(range(3)), 3)
",
    )?;
    let commit = repo.commit("locked subtests")?;
    let ctx = repo.ctx(&commit, &commit).await?;
    let runner = runner()?;
    let cmd = ["python3", "-B", "-m", "unittest", "discover", "-v"].map(str::to_owned);
    let mut spec = draft(&commit)?;
    spec.test_paths = vec![path.into()];
    let (ev, result) = runner.verify_red_test(&ctx, &spec, &cmd).await?;
    assert_eq!(result.status, CheckStatus::Passed, "{}", ev.detail);
    assert_eq!((ev.total_tests, ev.failed_tests), (2, 1));
    for (total_tests, failed_tests, accepted) in
        [(2, 5, true), (2, 4, false), (3, 5, false), (2, 1, false)]
    {
        spec.red_test = Some(RedTestEvidence {
            total_tests,
            failed_tests,
            ..ev.clone()
        });
        let fresh = runner.recount_unittest(&ctx, &spec, &cmd).await?;
        assert_eq!(
            fresh.map(|r| (r.total_tests, r.failed_tests)),
            accepted.then_some((2, 1))
        );
    }
    spec.red_test = Some(RedTestEvidence {
        failed_tests: 5,
        ..ev
    });
    let other = repo.commit("different commit with identical tests")?;
    let changed = repo.ctx(&commit, &other).await?;
    assert!(
        runner
            .recount_unittest(&changed, &spec, &cmd)
            .await?
            .is_none()
    );
    Ok(())
}

#[tokio::test]
async fn unittest_fallback_output_controls_red_evidence() -> TestResult {
    let repo = Repo::new()?;
    let path = "test_math.py";
    write(
        &repo.path,
        path,
        "import unittest\nfrom app import add\n\nclass MathTests(unittest.TestCase):\n    def test_add(self):\n        self.assertEqual(add(1, 2), 3)\n",
    )?;
    let commit = repo.commit("unittest spec")?;
    let mut spec = draft(&commit)?;
    spec.test_paths = vec![path.to_owned()];
    let mixed_collection = unittest_mixed_collection_error();
    for (output, exit, compiled, total, failed, status) in [
        (UNITTEST_FAILURE, "1", true, 1, 1, CheckStatus::Passed),
        (UNITTEST_MIXED, "1", true, 4, 3, CheckStatus::Passed),
        (UNITTEST_OK, "0", true, 1, 0, CheckStatus::Failed),
        (UNITTEST_SKIPPED, "0", true, 2, 0, CheckStatus::Failed),
        (UNITTEST_LOADER_ERROR, "1", false, 1, 1, CheckStatus::Failed),
        (&mixed_collection, "1", false, 2, 1, CheckStatus::Failed),
        ("FAILED (failures=1)", "1", false, 0, 0, CheckStatus::Failed),
    ] {
        let cmd = [
            "sh",
            "-c",
            "printf '%s\\n' \"$1\" >&2; exit \"$2\"",
            "unittest-fixture",
            output,
            exit,
        ]
        .map(str::to_owned);
        let (ev, run) = verify_red_test(&repo, &commit, &spec, &cmd).await?;
        assert!(ev.non_hollow, "{}", ev.detail);
        assert_eq!(
            (ev.compiled, ev.total_tests, ev.failed_tests),
            (compiled, total, failed),
            "{}",
            ev.detail
        );
        assert_eq!(ev.is_valid_red_test(), status == CheckStatus::Passed);
        assert_eq!(run.status, status, "{}", run.summary);
    }
    Ok(())
}

#[tokio::test]
async fn compile_failure_is_not_compiled() -> TestResult {
    let repo = Repo::new()?;
    let cmd = red_crate(
        &repo,
        "pub fn add(a: u32, b: u32) -> u32 { a + }\n",
        RED_TEST,
    )?;
    let commit = repo.commit("broken")?;
    let (ev, run) = verify_red_test(&repo, &commit, &draft(&commit)?, &cmd).await?;
    assert!(!ev.compiled, "{}", ev.detail);
    assert!(ev.non_hollow);
    assert!(!ev.is_valid_red_test());
    assert_eq!(run.status, CheckStatus::Failed, "{}", run.summary);
    Ok(())
}

#[tokio::test]
async fn hollow_test_is_rejected_even_when_it_fails() -> TestResult {
    let repo = Repo::new()?;
    write(&repo.path, TEST_PATH, HOLLOW_TEST)?;
    let commit = repo.commit("hollow")?;
    let fake = [
        "sh",
        "-c",
        "echo 'test result: FAILED. 0 passed; 1 failed; 0 ignored'; exit 101",
    ]
    .map(str::to_owned);
    let (ev, run) = verify_red_test(&repo, &commit, &draft(&commit)?, &fake).await?;
    assert!(ev.compiled && ev.failed_tests == 1);
    assert!(!ev.non_hollow, "{}", ev.detail);
    assert!(!ev.is_valid_red_test());
    assert_eq!(run.status, CheckStatus::Failed, "{}", run.summary);
    Ok(())
}

/// A test command that could not run says nothing about the spec: an environment status,
/// never a spec bounce or a halt.
#[tokio::test]
async fn a_red_test_that_could_not_run_is_an_environment_status() -> TestResult {
    let repo = Repo::new()?;
    write(&repo.path, TEST_PATH, RED_TEST)?;
    let commit = repo.commit("red")?;
    let spec = draft(&commit)?;
    let absent = ["swarm-no-such-test-runner".to_owned()];
    let (ev, run) = verify_red_test(&repo, &commit, &spec, &absent).await?;
    assert_eq!(run.status, CheckStatus::MissingTool, "{}", run.summary);
    assert!(!ev.is_valid_red_test());
    #[cfg(unix)]
    {
        let killed = ["sh", "-c", "kill -9 $$"].map(str::to_owned);
        let (_, run) = verify_red_test(&repo, &commit, &spec, &killed).await?;
        assert_eq!(
            run.status,
            CheckStatus::EnvironmentFailure,
            "{}",
            run.summary
        );
    }
    Ok(())
}

#[tokio::test]
async fn missing_escaping_or_empty_inputs_fail_cleanly() -> TestResult {
    let repo = Repo::new()?;
    let commit = repo.commit("nothing")?;
    let spec = draft(&commit)?;
    let ok = ["true".to_owned()];
    let res = verify_red_test(&repo, &commit, &spec, &ok).await;
    assert!(matches!(res, Err(CheckError::InvalidInput(_))), "{res:?}");

    #[cfg(unix)]
    {
        write(repo.scratch(), "outside.rs", RED_TEST)?;
        std::fs::create_dir_all(repo.path.join("tests"))?;
        std::os::unix::fs::symlink(repo.scratch().join("outside.rs"), repo.path.join(TEST_PATH))?;
        let res = verify_red_test(&repo, &commit, &spec, &ok).await;
        assert!(matches!(res, Err(CheckError::InvalidInput(m)) if m.contains("escapes")));

        std::fs::remove_file(repo.path.join(TEST_PATH))?;
    }
    write(&repo.path, TEST_PATH, RED_TEST)?;
    let res = verify_red_test(&repo, &commit, &spec, &[]).await;
    assert!(matches!(res, Err(CheckError::InvalidInput(_))), "{res:?}");
    Ok(())
}

fn locked(commit: &CommitSha, hash: &str) -> Res<SpecRecord> {
    let mut spec = draft(commit)?;
    spec.record_red_test(RedTestEvidence {
        compiled: true,
        total_tests: 1,
        failed_tests: 1,
        non_hollow: true,
        detail: String::new(),
    })?;
    let verdict = SpecVerdict {
        correctness: CriterionVerdict::Pass,
        simplicity: CriterionVerdict::Pass,
        scope_fit: CriterionVerdict::Pass,
        reviewer: MemberName::parse("verifier")?,
        reviewed_at_utc: "2026-12-16T00:00:00Z".to_owned(),
    };
    spec.record_verdict(verdict, &[MemberName::parse("builder")?])?;
    spec.lock(&BTreeMap::from([(TEST_PATH.to_owned(), hash.to_owned())]))?;
    assert_eq!(spec.state, SpecState::Locked);
    Ok(spec)
}

#[tokio::test]
async fn tampered_or_deleted_locked_spec_never_runs_the_tests() -> TestResult {
    let repo = Repo::new()?;
    let commit = repo.commit("locked")?;
    let tree = repo.ctx(&commit, &commit).await?.code_tree_oid;
    let specs = [locked(&commit, "aaaa")?];
    let sentinel = repo.scratch().join("ran");
    let cmd = [
        "sh".to_owned(),
        "-c".to_owned(),
        format!("touch '{}'", sentinel.display()),
    ];

    let ctx = repo.ctx(&commit, &commit).await?;
    let runner = runner()?;
    let tampered = BTreeMap::from([(TEST_PATH.to_owned(), "bbbb".to_owned())]);
    for hashes in [tampered, BTreeMap::new()] {
        let out = runner
            .run_spec_tests(&ctx, &specs, &hashes, &cmd, 0)
            .await?;
        assert_eq!(out.status, CheckStatus::Failed);
        assert!(
            out.summary.starts_with("locked spec integrity violation"),
            "{}",
            out.summary
        );
        assert!(
            !sentinel.exists(),
            "tests must not run on an integrity violation"
        );
    }

    let intact = BTreeMap::from([(TEST_PATH.to_owned(), "aaaa".to_owned())]);
    let out = runner
        .run_spec_tests(&ctx, &specs, &intact, &cmd, 0)
        .await?;
    assert_eq!(out.code_tree_oid, tree);
    assert_eq!(out.status, CheckStatus::Passed, "{}", out.summary);
    assert!(sentinel.exists());
    Ok(())
}

#[tokio::test]
async fn runner_spec_tests_verify_integrity_before_the_cache() -> TestResult {
    let repo = Repo::new()?;
    let commit = repo.commit("locked")?;
    let ctx = repo.ctx(&commit, &commit).await?;
    let specs = [locked(&commit, "aaaa")?];
    let counter = repo.scratch().join("runs");
    let cmd = [
        "sh".to_owned(),
        "-c".to_owned(),
        crate::common::bump(&counter),
    ];
    let runner = runner()?;
    let intact = BTreeMap::from([(TEST_PATH.to_owned(), "aaaa".to_owned())]);
    for _ in 0..2 {
        let out = runner
            .run_spec_tests(&ctx, &specs, &intact, &cmd, 0)
            .await?;
        assert_eq!(out.status, CheckStatus::Passed);
    }
    assert_eq!(
        crate::common::count(&counter),
        1,
        "second run is a cache hit"
    );
    let tampered = BTreeMap::from([(TEST_PATH.to_owned(), "cccc".to_owned())]);
    let out = runner
        .run_spec_tests(&ctx, &specs, &tampered, &cmd, 0)
        .await?;
    assert_eq!(
        out.status,
        CheckStatus::Failed,
        "integrity is checked even on a cache hit"
    );
    Ok(())
}

#[tokio::test]
async fn spec_tests_that_run_fewer_than_the_locked_tests_fail() -> TestResult {
    let repo = Repo::new()?;
    let commit = repo.commit("locked")?;
    let ctx = repo.ctx(&commit, &commit).await?;
    let specs = [locked(&commit, "aaaa")?];
    let intact = BTreeMap::from([(TEST_PATH.to_owned(), "aaaa".to_owned())]);
    let runner = runner()?;
    let say = |line: &str| ["sh".to_owned(), "-c".to_owned(), format!("echo '{line}'")];
    // `--no-tests=pass` style: exit 0 with nothing run, or no parsable count at all.
    for cmd in [
        say("test result: ok. 0 passed; 0 failed; 0 ignored"),
        say("done"),
    ] {
        let out = runner
            .run_spec_tests(&ctx, &specs, &intact, &cmd, 1)
            .await?;
        assert_eq!(out.status, CheckStatus::Failed, "{}", out.summary);
        assert!(out.summary.contains("expect at least 1"), "{}", out.summary);
    }
    let ok = say("test result: ok. 1 passed; 0 failed; 0 ignored");
    let out = runner.run_spec_tests(&ctx, &specs, &intact, &ok, 1).await?;
    assert_eq!(out.status, CheckStatus::Passed, "{}", out.summary);

    let unittest = say(UNITTEST_SKIPPED);
    let out = runner
        .run_spec_tests(&ctx, &specs, &intact, &unittest, 2)
        .await?;
    assert_eq!(out.status, CheckStatus::Passed, "{}", out.summary);
    let out = runner
        .run_spec_tests(&ctx, &specs, &intact, &unittest, 3)
        .await?;
    assert_eq!(out.status, CheckStatus::Failed, "{}", out.summary);
    assert!(
        out.summary.contains("only 2 test(s) ran"),
        "{}",
        out.summary
    );
    Ok(())
}
