//! Real-jig baseline signature drills across Rust, Node/Bun, Swift, and Python toolchains.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use swarm_checks::{
    BuildJobLimiter, CheckCache, CheckRunner, JigMode, JigRegistry, ProjectCheckRegistry,
};
use swarm_core::baseline::{BaselineFailure, BaselineMatch, compare_failure_to_baseline};
use swarm_core::ports::{CheckOutcome, CheckStatus};

use crate::common::{Repo, Res, TestResult, script};

fn to_baseline(out: &CheckOutcome) -> Res<Vec<BaselineFailure>> {
    let sig = out
        .failure_signature
        .clone()
        .ok_or("expected failure_signature on failed check")?;
    Ok(vec![BaselineFailure {
        step: "proof-1".to_owned(),
        signature: sig,
        summary: out.summary.clone(),
        output_excerpt: out.output_excerpt.clone(),
    }])
}

async fn run_builtin(
    repo: &Repo,
    base: &swarm_core::ids::CommitSha,
    head: &swarm_core::ids::CommitSha,
    jig_id: &str,
    env: &BTreeMap<String, String>,
) -> Res<CheckOutcome> {
    let jigs = JigRegistry::load_at_base(&repo.path, base, &[jig_id.to_owned()]).await?;
    let mut ctx = repo.ctx(base, head).await?;
    ctx.timeout = Duration::from_secs(120);
    Ok(jigs.run(JigMode::Full, &ctx, None, env).await?)
}

fn path_with_bin(bin: &Path) -> BTreeMap<String, String> {
    let path = format!(
        "{}:{}",
        bin.display(),
        swarm_sandbox::platform::login_shell_path()
    );
    BTreeMap::from([("PATH".to_owned(), path)])
}

/// Custom `[checks]` commands never emit a built-in jig report, so they always produce an
/// unparsed signature and fail closed as `New` even on an identical rerun.
#[tokio::test]
async fn custom_checks_are_unparsed_and_never_inherited() -> TestResult {
    let repo = Repo::new()?;
    repo.write(
        ".swarm.toml",
        "[project]\njigs = []\n\n[checks]\nfull = [\"sh\", \"check.sh\"]\n",
    )?;
    repo.write("check.sh", "echo 'test legacy_broken ... FAILED'\nexit 1\n")?;
    let base = repo.commit("base configured check")?;
    let runner = CheckRunner::new(
        JigRegistry::default(),
        ProjectCheckRegistry::new(),
        BuildJobLimiter::new(2)?,
        Arc::new(CheckCache::new()),
    );
    let mut ctx = repo.ctx(&base, &base).await?;
    ctx.effective_config.checks.full = vec![vec!["sh".to_owned(), "check.sh".to_owned()]];
    let out = runner.run_full_check(&ctx).await?;
    assert_eq!(out.status, CheckStatus::Failed);
    let known = to_baseline(&out)?;
    assert!(known[0].signature.unparsed);
    assert!(matches!(
        compare_failure_to_baseline(&known, &known[0].signature),
        BaselineMatch::New { .. }
    ));
    Ok(())
}

/// Real Rust toolchain (`cargo-nextest` and `cargo test --quiet`): same failure twice is
/// Inherited, an added failing test (even same name in another crate) is New, and an added
/// clippy/compile error is New.
#[tokio::test]
async fn rust_jig_matches_inherited_and_catches_new_test_and_lint() -> TestResult {
    for disable_nextest in [false, true] {
        let repo = Repo::new()?;
        repo.write(".gitignore", "/target\nCargo.lock\n")?;
        repo.write(
            "Cargo.toml",
            "[workspace]\nmembers = [\"a\", \"b\"]\nresolver = \"2\"\n",
        )?;
        repo.write(
            "a/Cargo.toml",
            "[package]\nname = \"crate_a\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )?;
        repo.write(
            "b/Cargo.toml",
            "[package]\nname = \"crate_b\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )?;
        repo.write(
            "a/src/lib.rs",
            "#[cfg(test)]\nmod tests {\n    #[test]\n    fn smoke() {\n        assert_eq!(1, 2);\n    }\n}\n",
        )?;
        repo.write(
            "b/src/lib.rs",
            "#[cfg(test)]\nmod tests {\n    #[test]\n    fn smoke() {\n        assert_eq!(1, 1);\n    }\n}\n",
        )?;
        let base = repo.commit("base 2-crate ws")?;

        let mut env = BTreeMap::new();
        if disable_nextest {
            env.insert("SWARM_DISABLE_NEXTEST".to_owned(), "1".to_owned());
        }
        let base_out = run_builtin(&repo, &base, &base, "rust", &env).await?;
        assert_eq!(base_out.status, CheckStatus::Failed);
        let known = to_baseline(&base_out)?;
        assert_eq!(known[0].signature.failed_stages, vec!["rust:test"]);
        assert_eq!(known[0].signature.failed_tests.len(), 1);

        // Same failure twice -> Inherited.
        let same_out = run_builtin(&repo, &base, &base, "rust", &env).await?;
        let same_sig = same_out.failure_signature.as_ref().ok_or("same sig")?;
        assert!(
            matches!(
                compare_failure_to_baseline(&known, same_sig),
                BaselineMatch::Inherited { .. }
            ),
            "disable_nextest={disable_nextest}: {same_sig:?}"
        );

        // Added failing test with same name in crate_b -> New.
        repo.write(
            "b/src/lib.rs",
            "#[cfg(test)]\nmod tests {\n    #[test]\n    fn smoke() {\n        assert_eq!(2, 3);\n    }\n}\n",
        )?;
        let head = repo.commit("crate_b smoke fails")?;
        let cur_out = run_builtin(&repo, &base, &head, "rust", &env).await?;
        let cur_sig = cur_out.failure_signature.as_ref().ok_or("cur sig")?;
        assert_eq!(cur_sig.failed_tests.len(), 2, "{cur_sig:?}");
        assert!(matches!(
            compare_failure_to_baseline(&known, cur_sig),
            BaselineMatch::New { .. }
        ));

        // Added clippy/compile error alongside known test -> New.
        repo.write(
            "b/src/lib.rs",
            "pub fn bad() -> i32 {\n    let unused = 1;\n    0\n}\n",
        )?;
        let head_lint = repo.commit("crate_b clippy warning")?;
        let lint_out = run_builtin(&repo, &base, &head_lint, "rust", &env).await?;
        let lint_sig = lint_out.failure_signature.as_ref().ok_or("lint sig")?;
        assert!(matches!(
            compare_failure_to_baseline(&known, lint_sig),
            BaselineMatch::New { reason } if reason.contains("rust:clippy")
        ));
    }
    Ok(())
}

/// Cause Group 2 (real `node --test` and real `bun test` through the built-in `typescript` jig):
/// same failure twice is Inherited (despite changing durations), added failing test is New,
/// added lint error is New.
#[tokio::test]
async fn typescript_jig_parses_real_node_test_and_bun_test() -> TestResult {
    for (name, pkg_json, extra_file) in [
        (
            "node",
            r#"{"name":"ts-node","scripts":{"test":"node --test a.test.mjs b.test.mjs"}}"#,
            None,
        ),
        (
            "bun",
            r#"{"name":"ts-bun","scripts":{"test":"bun test"}}"#,
            Some(("bun.lock", "")),
        ),
    ] {
        let repo = Repo::new()?;
        repo.write("package.json", pkg_json)?;
        if let Some((f, body)) = extra_file {
            repo.write(f, body)?;
        }
        repo.write(
            "a.test.mjs",
            "import { describe, it } from 'node:test';\nimport assert from 'node:assert/strict';\n\
             describe('suite A', () => {\n  it('ok', () => assert.equal(1, 1));\n  it('legacy', () => assert.equal(1, 2));\n});\n",
        )?;
        repo.write(
            "b.test.mjs",
            "import { describe, it } from 'node:test';\nimport assert from 'node:assert/strict';\n\
             describe('suite B', () => {\n  it('ok', () => assert.equal(2, 2));\n});\n",
        )?;
        let base = repo.commit(&format!("{name} base"))?;
        let empty = BTreeMap::new();

        let base_out = run_builtin(&repo, &base, &base, "typescript", &empty).await?;
        assert_eq!(base_out.status, CheckStatus::Failed, "{name}: {base_out:?}");
        let known = to_baseline(&base_out)?;
        assert_eq!(
            known[0].signature.failed_stages,
            vec!["typescript:test"],
            "{name}: {:?}",
            known[0].signature
        );
        assert_eq!(known[0].signature.failed_tests.len(), 1);

        // Same failure twice -> Inherited (durations/timestamps never enter signature).
        let same_out = run_builtin(&repo, &base, &base, "typescript", &empty).await?;
        let same_sig = same_out.failure_signature.as_ref().ok_or("same sig")?;
        assert!(
            matches!(
                compare_failure_to_baseline(&known, same_sig),
                BaselineMatch::Inherited { .. }
            ),
            "{name} same failure must be Inherited: {same_sig:?}"
        );

        // Added failing test with same test name in b.test.mjs -> New (qualified by file).
        repo.write(
            "b.test.mjs",
            "import { describe, it } from 'node:test';\nimport assert from 'node:assert/strict';\n\
             describe('suite B', () => {\n  it('legacy', () => assert.equal(2, 3));\n});\n",
        )?;
        let head2 = repo.commit(&format!("{name} second fail"))?;
        let cur_out = run_builtin(&repo, &base, &head2, "typescript", &empty).await?;
        let cur_sig = cur_out.failure_signature.as_ref().ok_or("cur sig")?;
        assert_eq!(cur_sig.failed_tests.len(), 2, "{name}: {cur_sig:?}");
        assert!(matches!(
            compare_failure_to_baseline(&known, cur_sig),
            BaselineMatch::New { .. }
        ));

        // Added lint failure alongside known test -> New.
        let lint_pkg = pkg_json.replace(
            "\"scripts\":{",
            "\"scripts\":{\"lint\":\"node -e 'console.error(\\\"lint err\\\"); process.exit(1)'\",",
        );
        repo.write("package.json", &lint_pkg)?;
        repo.write(
            "b.test.mjs",
            "import { describe, it } from 'node:test';\nimport assert from 'node:assert/strict';\n\
             describe('suite B', () => {\n  it('ok', () => assert.equal(2, 2));\n});\n",
        )?;
        let head3 = repo.commit(&format!("{name} lint fail"))?;
        let lint_out = run_builtin(&repo, &base, &head3, "typescript", &empty).await?;
        let lint_sig = lint_out.failure_signature.as_ref().ok_or("lint sig")?;
        assert!(matches!(
            compare_failure_to_baseline(&known, lint_sig),
            BaselineMatch::New { reason } if reason.contains("typescript:lint")
        ));
    }
    Ok(())
}

/// Cause Group 2 (real Swift 6 toolchain through the built-in `swift` jig):
/// (a) `XCTest` assertion failure twice -> Inherited (not misclassified as compile error);
/// (b) adding a failing Swift Testing `@Test` -> New;
/// (c) Swift Testing `@Test` failure twice -> Inherited;
/// (d) Swift compile error -> New.
#[tokio::test]
async fn swift_jig_parses_real_xctest_and_swift_testing() -> TestResult {
    let repo = Repo::new()?;
    repo.write(".gitignore", ".build/\n")?;
    repo.write(
        "Package.swift",
        "// swift-tools-version: 6.0\nimport PackageDescription\nlet package = Package(\n    \
         name: \"MyLib\",\n    products: [.library(name: \"MyLib\", targets: [\"MyLib\"])],\n    \
         targets: [.target(name: \"MyLib\"), .testTarget(name: \"MyLibTests\", dependencies: [\"MyLib\"])]\n)\n",
    )?;
    repo.write(
        "Sources/MyLib/MyLib.swift",
        "public func sum(_ a: Int, _ b: Int) -> Int { a + b }\n",
    )?;
    repo.write(
        "Tests/MyLibTests/LegacyTests.swift",
        "import XCTest\nimport Testing\n@testable import MyLib\n\n\
         final class LegacyXCTests: XCTestCase {\n    \
           func testPassing() { XCTAssertEqual(sum(1, 2), 3) }\n    \
           func testLegacyFail() { XCTAssertEqual(sum(1, 1), 3) }\n\
         }\n\n\
         @Suite(\"Math\") struct NewSwiftTests {\n    \
           @Test func okST() { #expect(sum(2, 2) == 4) }\n\
         }\n",
    )?;
    let base = repo.commit("swift base xctest fail")?;
    let empty = BTreeMap::new();

    let base_out = run_builtin(&repo, &base, &base, "swift", &empty).await?;
    assert_eq!(base_out.status, CheckStatus::Failed);
    let known = to_baseline(&base_out)?;
    assert_eq!(
        known[0].signature.failed_stages,
        vec!["swift:test"],
        "XCTest assertion must not trigger swift:test_compile: {:?}",
        known[0].signature
    );

    // (a) Same XCTest failure twice -> Inherited.
    let same_out = run_builtin(&repo, &base, &base, "swift", &empty).await?;
    let same_sig = same_out.failure_signature.as_ref().ok_or("same sig")?;
    assert!(
        matches!(
            compare_failure_to_baseline(&known, same_sig),
            BaselineMatch::Inherited { .. }
        ),
        "same XCTest failure must be Inherited: {same_sig:?}"
    );

    // (b) Add a failing Swift Testing `@Test` alongside baseline XCTest -> New!
    repo.write(
        "Tests/MyLibTests/LegacyTests.swift",
        "import XCTest\nimport Testing\n@testable import MyLib\n\n\
         final class LegacyXCTests: XCTestCase {\n    \
           func testPassing() { XCTAssertEqual(sum(1, 2), 3) }\n    \
           func testLegacyFail() { XCTAssertEqual(sum(1, 1), 3) }\n\
         }\n\n\
         @Suite(\"Math\") struct NewSwiftTests {\n    \
           @Test func okST() { #expect(sum(2, 2) == 4) }\n    \
           @Test func newSTFail() { #expect(sum(2, 2) == 5) }\n\
         }\n",
    )?;
    let head_st = repo.commit("add failing @Test")?;
    let st_out = run_builtin(&repo, &base, &head_st, "swift", &empty).await?;
    let st_sig = st_out.failure_signature.as_ref().ok_or("st sig")?;
    assert_eq!(st_sig.failed_stages, vec!["swift:test"]);
    assert_eq!(st_sig.failed_tests.len(), 2, "{st_sig:?}");
    assert!(matches!(
        compare_failure_to_baseline(&known, st_sig),
        BaselineMatch::New { reason } if reason.contains("newSTFail")
    ));

    // (c) Same mixed XCTest + Swift Testing failure twice -> Inherited.
    let known_mixed = to_baseline(&st_out)?;
    let st_again = run_builtin(&repo, &base, &head_st, "swift", &empty).await?;
    let st_again_sig = st_again.failure_signature.as_ref().ok_or("again sig")?;
    assert!(matches!(
        compare_failure_to_baseline(&known_mixed, st_again_sig),
        BaselineMatch::Inherited { .. }
    ));

    // (d) Compile error -> New.
    repo.write(
        "Sources/MyLib/MyLib.swift",
        "public func sum(_ a: Int, _ b: Int) -> Int { \"not an int\" }\n",
    )?;
    let head_compile = repo.commit("swift compile error")?;
    let comp_out = run_builtin(&repo, &base, &head_compile, "swift", &empty).await?;
    let comp_sig = comp_out.failure_signature.as_ref().ok_or("comp sig")?;
    assert_eq!(comp_sig.failed_stages, vec!["swift:test_compile"]);
    assert!(matches!(
        compare_failure_to_baseline(&known, comp_sig),
        BaselineMatch::New { .. }
    ));
    Ok(())
}

/// Cause Group 2 (built-in `python` and `typescript` jigs with realistic stubs for runners not
/// installed on this host: `pytest`, `vitest`, `jest`): verifies parameterized pytest names
/// with `" - "` never collide, volatile Vitest/Jest timestamps never cause false New, and
/// collection/suite errors fail closed as New.
#[tokio::test]
async fn builtin_jigs_parse_pytest_vitest_and_jest_under_exact_count_rule() -> TestResult {
    // 1. pytest with `test_sub[a - 1]` vs `test_sub[a - 2]`
    let py_repo = Repo::new()?;
    py_repo.write("pyproject.toml", "[project]\nname = \"demo\"\n")?;
    py_repo.write("mode.txt", "base\n")?;
    let py_base = py_repo.commit("py base")?;
    script(
        py_repo.scratch(),
        "bin/pytest",
        r#"m=$(cat mode.txt)
if [ "$m" = "base" ]; then
  echo "FAILED tests/test_math.py::test_sub[a - 1] - AssertionError: assert 1 == 2"
  echo "1 failed, 3 passed in 0.04s"
elif [ "$m" = "same" ]; then
  echo "FAILED tests/test_math.py::test_sub[a - 1] - AssertionError: assert 1 == 2"
  echo "1 failed, 5 passed in 0.19s"
else
  echo "FAILED tests/test_math.py::test_sub[a - 1] - AssertionError: assert 1 == 2"
  echo "FAILED tests/test_math.py::test_sub[a - 2] - AssertionError: assert 2 == 3"
  echo "2 failed, 3 passed in 0.08s"
fi
exit 1"#,
    )?;
    let py_env = path_with_bin(&py_repo.scratch().join("bin"));
    let py_out1 = run_builtin(&py_repo, &py_base, &py_base, "python", &py_env).await?;
    let py_known = to_baseline(&py_out1)?;
    assert_eq!(
        py_known[0].signature.failed_tests,
        vec!["tests/test_math.py::test_sub[a - 1]"]
    );
    py_repo.write("mode.txt", "same\n")?;
    let py_same = run_builtin(&py_repo, &py_base, &py_base, "python", &py_env).await?;
    assert!(matches!(
        compare_failure_to_baseline(&py_known, py_same.failure_signature.as_ref().ok_or("s")?),
        BaselineMatch::Inherited { .. }
    ));
    py_repo.write("mode.txt", "two\n")?;
    let py_two = run_builtin(&py_repo, &py_base, &py_base, "python", &py_env).await?;
    let py_two_sig = py_two.failure_signature.as_ref().ok_or("two")?;
    assert_eq!(py_two_sig.failed_tests.len(), 2, "{py_two_sig:?}");
    assert!(matches!(
        compare_failure_to_baseline(&py_known, py_two_sig),
        BaselineMatch::New { reason } if reason.contains("test_sub[a - 2]")
    ));

    // 2. vitest & jest via built-in typescript jig
    for (runner, base_out_s, same_out_s, err_out_s) in [
        (
            "vitest",
            "⎯⎯⎯ Failed Tests 1 ⎯⎯⎯\n FAIL  src/a.test.ts > math > adds\n Test Files  1 failed (1)\n      Tests  1 failed | 2 passed (3)\n   Start at  20:01:04\n   Duration  342ms (transform 45ms)\n",
            "⎯⎯⎯ Failed Tests 1 ⎯⎯⎯\n FAIL  src/a.test.ts > math > adds\n Test Files  1 failed (1)\n      Tests  1 failed | 4 passed (5)\n   Start at  20:05:19\n   Duration  811ms (transform 99ms)\n",
            "⎯⎯⎯ Failed Suites 1 ⎯⎯⎯\n FAIL  src/bad.test.ts [ src/bad.test.ts ]\n Test Files  1 failed (1)\n     Errors  1 error\n",
        ),
        (
            "jest",
            "FAIL src/a.test.ts (0.412 s)\n  ● math › adds\nTest Suites: 1 failed, 1 total\nTests:       1 failed, 2 passed, 3 total\nTime:        0.512 s\n",
            "FAIL src/a.test.ts (0.918 s)\n  ● math › adds\nTest Suites: 1 failed, 1 total\nTests:       1 failed, 5 passed, 6 total\nTime:        1.204 s\n",
            "FAIL src/bad.test.ts\n  ● Test suite failed to run\nTest Suites: 1 failed, 1 total\nTests:       0 total\n",
        ),
    ] {
        let ts_repo = Repo::new()?;
        ts_repo.write(
            "package.json",
            r#"{"name":"r","scripts":{"test":"fake-runner"}}"#,
        )?;
        ts_repo.write("out.txt", base_out_s)?;
        let ts_base = ts_repo.commit(&format!("{runner} base"))?;
        script(ts_repo.scratch(), "bin/fake-runner", "cat out.txt; exit 1")?;
        let ts_env = path_with_bin(&ts_repo.scratch().join("bin"));

        let o1 = run_builtin(&ts_repo, &ts_base, &ts_base, "typescript", &ts_env).await?;
        let known = to_baseline(&o1)?;
        assert_eq!(known[0].signature.failed_stages, vec!["typescript:test"]);
        assert_eq!(known[0].signature.failed_tests.len(), 1);

        ts_repo.write("out.txt", same_out_s)?;
        let o2 = run_builtin(&ts_repo, &ts_base, &ts_base, "typescript", &ts_env).await?;
        assert!(
            matches!(
                compare_failure_to_baseline(&known, o2.failure_signature.as_ref().ok_or("s")?),
                BaselineMatch::Inherited { .. }
            ),
            "{runner} volatile timestamps must not cause false New: {:?}",
            o2.failure_signature
        );

        ts_repo.write("out.txt", err_out_s)?;
        let o3 = run_builtin(&ts_repo, &ts_base, &ts_base, "typescript", &ts_env).await?;
        let s3 = o3.failure_signature.as_ref().ok_or("s3")?;
        assert!(s3.unparsed, "{runner} suite error must be unparsed: {s3:?}");
        assert!(matches!(
            compare_failure_to_baseline(&known, s3),
            BaselineMatch::New { .. }
        ));
    }
    Ok(())
}

/// Real `ruff` through the built-in `python` jig captures full tool output beyond `tail -n 40`:
/// same 12-file failure twice is Inherited, adding an earlier-sorted file is New.
#[tokio::test]
async fn python_jig_real_ruff_captures_full_output_beyond_tail() -> TestResult {
    let empty = BTreeMap::new();
    let py = Repo::new()?;
    py.write("pyproject.toml", "[project]\nname = \"ruffdemo\"\n")?;
    for i in 1..=12 {
        py.write(
            &format!("b{i:02}.py"),
            "import os\nimport sys\nimport json\nimport re\n",
        )?;
    }
    let base = py.commit("12 files ruff errors")?;
    let out1 = run_builtin(&py, &base, &base, "python", &empty).await?;
    assert_eq!(out1.status, CheckStatus::Failed, "{out1:?}");
    let known = to_baseline(&out1)?;
    let same = run_builtin(&py, &base, &base, "python", &empty).await?;
    assert!(matches!(
        compare_failure_to_baseline(&known, same.failure_signature.as_ref().ok_or("s")?),
        BaselineMatch::Inherited { .. }
    ));

    py.write("a00_new_bug.py", "import math\n")?;
    let added = py.commit("add a00_new_bug")?;
    let out2 = run_builtin(&py, &base, &added, "python", &empty).await?;
    let sig2 = out2.failure_signature.as_ref().ok_or("sig2")?;
    assert!(
        sig2.output_lines
            .iter()
            .any(|l| l.contains("a00_new_bug.py"))
    );
    assert!(matches!(
        compare_failure_to_baseline(&known, sig2),
        BaselineMatch::New { .. }
    ));
    Ok(())
}
