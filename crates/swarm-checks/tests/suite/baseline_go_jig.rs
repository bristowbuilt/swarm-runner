//! Real Go toolchain integration and baseline signature tests through the built-in `go` jig.

use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

use swarm_checks::{JigMode, JigRegistry};
use swarm_core::baseline::{BaselineFailure, BaselineMatch, compare_failure_to_baseline};
use swarm_core::ids::CommitSha;
use swarm_core::ports::{CheckOutcome, CheckStatus};

use crate::common::{Repo, Res, TestResult, has_tool};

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

async fn run_go_jig(
    repo: &Repo,
    mode: JigMode,
    base: &CommitSha,
    head: &CommitSha,
) -> Res<CheckOutcome> {
    let jigs = JigRegistry::load_at_base(&repo.path, base, &["go".to_owned()]).await?;
    let mut ctx = repo.ctx(base, head).await?;
    ctx.timeout = Duration::from_secs(120);
    let empty = BTreeMap::new();
    Ok(jigs.run(mode, &ctx, None, &empty).await?)
}

/// A green Go module with 0 test files and with passing tests passes both `JigMode::Fast` and
/// `JigMode::Full` through the built-in `go` jig.
#[tokio::test]
async fn go_jig_green_zero_tests_and_passing_tests_pass_fast_and_full() -> TestResult {
    if !has_tool("go") {
        return Ok(());
    }
    let repo = Repo::new()?;
    repo.write("go.mod", "module example.com/demo\n\ngo 1.21\n")?;
    repo.write(
        "pkg/math/math.go",
        "package math\n\nfunc Add(a, b int) int {\n\treturn a + b\n}\n",
    )?;
    let base = repo.commit("green go module with 0 tests")?;

    let full_zero = run_go_jig(&repo, JigMode::Full, &base, &base).await?;
    assert_eq!(full_zero.status, CheckStatus::Passed, "{full_zero:?}");

    repo.write(
        "pkg/math/math.go",
        "package math\n\nfunc Add(a, b int) int {\n\treturn a + b\n}\n\nfunc Sub(a, b int) int {\n\treturn a - b\n}\n",
    )?;
    let head_zero = repo.commit("add Sub without tests")?;
    let fast_zero = run_go_jig(&repo, JigMode::Fast, &base, &head_zero).await?;
    assert_eq!(fast_zero.status, CheckStatus::Passed, "{fast_zero:?}");
    assert!(
        !fast_zero
            .output_excerpt
            .as_deref()
            .unwrap_or_default()
            .contains("skipping"),
        "changed .go file must run fast checks: {fast_zero:?}"
    );

    repo.write(
        "pkg/math/math_test.go",
        "package math\n\nimport \"testing\"\n\nfunc TestAdd(t *testing.T) {\n\tif Add(2, 3) != 5 {\n\t\tt.Fatalf(\"unexpected sum\")\n\t}\n}\n\nfunc TestSub(t *testing.T) {\n\tif Sub(5, 3) != 2 {\n\t\tt.Fatalf(\"unexpected diff\")\n\t}\n}\n",
    )?;
    let head_tests = repo.commit("add passing go tests")?;

    let fast_pass = run_go_jig(&repo, JigMode::Fast, &base, &head_tests).await?;
    assert_eq!(fast_pass.status, CheckStatus::Passed, "{fast_pass:?}");

    let full_pass = run_go_jig(&repo, JigMode::Full, &base, &head_tests).await?;
    assert_eq!(full_pass.status, CheckStatus::Passed, "{full_pass:?}");
    Ok(())
}

/// `JigMode::Fast` with `--base` skips when only non-Go files change and fails with stage
/// `go:fmt` when an unformatted `.go` file is introduced.
#[tokio::test]
async fn go_jig_fast_base_skips_non_go_and_fails_on_unformatted_go() -> TestResult {
    if !has_tool("go") {
        return Ok(());
    }
    let repo = Repo::new()?;
    repo.write("go.mod", "module example.com/demo\n\ngo 1.21\n")?;
    repo.write(
        "pkg/math/math.go",
        "package math\n\nfunc Add(a, b int) int {\n\treturn a + b\n}\n",
    )?;
    let base = repo.commit("green go base")?;

    repo.write("README.md", "# Docs only\n")?;
    let head_docs = repo.commit("docs only change")?;
    let skip_out = run_go_jig(&repo, JigMode::Fast, &base, &head_docs).await?;
    assert_eq!(skip_out.status, CheckStatus::Passed, "{skip_out:?}");
    assert!(
        skip_out
            .output_excerpt
            .as_deref()
            .unwrap_or_default()
            .contains("no .go file or Go manifest changed"),
        "expected fast --base skip on non-Go change: {skip_out:?}"
    );

    repo.write(
        "pkg/math/badfmt.go",
        "package math\n\nfunc Bad(a,b int)int{return a+b}\n",
    )?;
    let head_unfmt = repo.commit("add unformatted go file")?;
    let fmt_out = run_go_jig(&repo, JigMode::Fast, &base, &head_unfmt).await?;
    assert_eq!(fmt_out.status, CheckStatus::Failed, "{fmt_out:?}");
    let fmt_sig = fmt_out
        .failure_signature
        .as_ref()
        .ok_or("expected failure_signature on gofmt failure")?;
    assert_eq!(fmt_sig.failed_stages, vec!["go:fmt"], "{fmt_sig:?}");
    assert!(!fmt_sig.unparsed, "{fmt_sig:?}");
    Ok(())
}

fn two_pkg_go_repo() -> Res<(Repo, CommitSha)> {
    let repo = Repo::new()?;
    repo.write("go.mod", "module example.com/demo\n\ngo 1.21\n")?;
    repo.write(
        "pkg/a/a.go",
        "package a\n\nfunc One() int {\n\treturn 1\n}\n",
    )?;
    repo.write(
        "pkg/a/a_test.go",
        "package a\n\nimport \"testing\"\n\nfunc TestSmoke(t *testing.T) {\n\tif One() != 2 {\n\t\tt.Fatalf(\"got %d, want 2\", One())\n\t}\n}\n",
    )?;
    repo.write(
        "pkg/b/b.go",
        "package b\n\nfunc Two() int {\n\treturn 2\n}\n",
    )?;
    repo.write(
        "pkg/b/b_test.go",
        "package b\n\nimport \"testing\"\n\nfunc TestSmoke(t *testing.T) {\n\tif Two() != 2 {\n\t\tt.Fatalf(\"got %d, want 2\", Two())\n\t}\n}\n",
    )?;
    let base = repo.commit("base 2-package go module with failing pkg/a test")?;
    Ok((repo, base))
}

/// Real Go toolchain baseline signature drill:
/// (a) rerunning the same failing Go test is `BaselineMatch::Inherited`;
/// (b) adding a second failing test (same name) in another package is `BaselineMatch::New`;
/// (c) introducing a `go vet` error is `BaselineMatch::New`;
/// (d) introducing a compile error is `BaselineMatch::New`.
#[tokio::test]
async fn go_jig_baseline_matches_inherited_and_catches_new_test_vet_and_compile() -> TestResult {
    if !has_tool("go") {
        return Ok(());
    }
    let (repo, base) = two_pkg_go_repo()?;

    let base_out = run_go_jig(&repo, JigMode::Full, &base, &base).await?;
    assert_eq!(base_out.status, CheckStatus::Failed, "{base_out:?}");
    let known = to_baseline(&base_out)?;
    assert_eq!(known[0].signature.failed_stages, vec!["go:test"]);
    assert_eq!(
        known[0].signature.failed_tests,
        vec!["example.com/demo/pkg/a::TestSmoke"]
    );

    // (a) Same failing test rerun -> Inherited.
    let same_out = run_go_jig(&repo, JigMode::Full, &base, &base).await?;
    let same_sig = same_out.failure_signature.as_ref().ok_or("same sig")?;
    assert!(
        matches!(
            compare_failure_to_baseline(&known, same_sig),
            BaselineMatch::Inherited { .. }
        ),
        "same Go test failure must be Inherited: {same_sig:?}"
    );

    // (b) Added failing test (same name) in pkg/b -> New.
    repo.write(
        "pkg/b/b_test.go",
        "package b\n\nimport \"testing\"\n\nfunc TestSmoke(t *testing.T) {\n\tif Two() != 3 {\n\t\tt.Fatalf(\"got %d, want 3\", Two())\n\t}\n}\n",
    )?;
    let head_second = repo.commit("pkg/b TestSmoke fails")?;
    let second_out = run_go_jig(&repo, JigMode::Full, &base, &head_second).await?;
    let second_sig = second_out.failure_signature.as_ref().ok_or("second sig")?;
    assert_eq!(second_sig.failed_stages, vec!["go:test"], "{second_sig:?}");
    assert_eq!(second_sig.failed_tests.len(), 2, "{second_sig:?}");
    assert!(
        matches!(
            compare_failure_to_baseline(&known, second_sig),
            BaselineMatch::New { reason } if reason.contains("pkg/b::TestSmoke")
        ),
        "added failing test in another package must be New: {second_sig:?}"
    );

    // (c) Restore pkg/b test and introduce a go vet error -> New.
    repo.write(
        "pkg/b/b_test.go",
        "package b\n\nimport \"testing\"\n\nfunc TestSmoke(t *testing.T) {\n\tif Two() != 2 {\n\t\tt.Fatalf(\"got %d, want 2\", Two())\n\t}\n}\n",
    )?;
    repo.write(
        "pkg/b/b.go",
        "package b\n\nimport \"fmt\"\n\nfunc Two() int {\n\t_ = fmt.Sprintf(\"%d\", \"not-an-int\")\n\treturn 2\n}\n",
    )?;
    let head_vet = repo.commit("pkg/b go vet error")?;
    let vet_out = run_go_jig(&repo, JigMode::Full, &base, &head_vet).await?;
    let vet_sig = vet_out.failure_signature.as_ref().ok_or("vet sig")?;
    assert!(
        vet_sig.failed_stages.iter().any(|s| s == "go:vet"),
        "expected go:vet stage: {vet_sig:?}"
    );
    assert!(
        matches!(
            compare_failure_to_baseline(&known, vet_sig),
            BaselineMatch::New { reason } if reason.contains("go:vet")
        ),
        "go vet error must be New: {vet_sig:?}"
    );

    // (d) Introduce a compile error -> New.
    repo.write(
        "pkg/b/b.go",
        "package b\n\nfunc Two() int {\n\treturn \"not-an-int\"\n}\n",
    )?;
    let head_compile = repo.commit("pkg/b compile error")?;
    let compile_out = run_go_jig(&repo, JigMode::Full, &base, &head_compile).await?;
    let compile_sig = compile_out
        .failure_signature
        .as_ref()
        .ok_or("compile sig")?;
    assert!(
        compile_sig
            .failed_stages
            .iter()
            .any(|s| s == "go:test_compile"),
        "expected go:test_compile stage: {compile_sig:?}"
    );
    assert!(
        matches!(
            compare_failure_to_baseline(&known, compile_sig),
            BaselineMatch::New { .. }
        ),
        "compile error must be New: {compile_sig:?}"
    );
    Ok(())
}

/// `README.md` documents `go` alongside all other built-in jigs, and this test module itself is
/// registered under `#[cfg(unix)]` in `tests/suite/main.rs`.
#[test]
fn go_jig_documented_in_readme_and_registered_as_builtin() -> TestResult {
    let builtins = JigRegistry::builtin_ids();
    assert!(
        builtins.contains(&"go"),
        "expected built-in go jig: {builtins:?}"
    );
    let readme_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../README.md");
    let readme = std::fs::read_to_string(&readme_path)?;
    let line = readme
        .lines()
        .find(|l| l.starts_with("Built-in jigs ("))
        .ok_or("missing 'Built-in jigs (' line in README.md")?;
    for jig in builtins {
        let token = format!("`{jig}`");
        assert!(
            line.contains(&token),
            "README.md built-in jigs line missing {token}: {line}"
        );
    }
    Ok(())
}
