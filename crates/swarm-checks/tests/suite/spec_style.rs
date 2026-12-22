//! Style of a spec's tests before they are locked (`JigMode::Lint`).

#[cfg(unix)]
use std::collections::BTreeMap;
use std::sync::Arc;

#[cfg(unix)]
use swarm_checks::JigMode;
use swarm_checks::{BuildJobLimiter, CheckCache, CheckRunner, JigRegistry, ProjectCheckRegistry};
use swarm_core::ids::CommitSha;
use swarm_core::ports::{CheckOutcome, CheckStatus};

use crate::common::{Repo, Res, TestResult};
use crate::spec::{RED_TEST, TEST_PATH};

async fn style_failure(
    repo: &Repo,
    base: &CommitSha,
    ids: &[&str],
    head: &CommitSha,
    path: &str,
) -> Res<Option<CheckOutcome>> {
    let ids: Vec<String> = ids.iter().map(|id| (*id).to_owned()).collect();
    let runner = CheckRunner::new(
        JigRegistry::load_at_base(&repo.path, base, &ids).await?,
        ProjectCheckRegistry::new(),
        BuildJobLimiter::new(1)?,
        Arc::new(CheckCache::new()),
    );
    let ctx = repo.ctx(base, head).await?;
    Ok(runner
        .spec_style_failure(&ctx, base, &[path.to_owned()])
        .await?)
}

/// `lint` judges style alone: code that does not exist yet passes, a layout error does not, and
/// jigs without the mode are left out.
#[tokio::test]
async fn spec_lint_judges_style_without_the_code_under_test() -> TestResult {
    let repo = Repo::new()?;
    repo.write(
        "Cargo.toml",
        "[package]\nname = \"red\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )?;
    repo.write("src/lib.rs", "")?;
    repo.write(".swarm/jigs/own/check", "#!/bin/sh\nexit 1\n")?;
    let base = repo.commit("base")?;
    let lint = async |ids: &[&str], head: &CommitSha| {
        style_failure(&repo, &base, ids, head, TEST_PATH).await
    };

    repo.write(TEST_PATH, RED_TEST)?;
    let red = repo.commit("red")?;
    assert_eq!(lint(&["rust", "own"], &red).await?, None);
    assert_eq!(lint(&["own", "typescript"], &red).await?, None);

    repo.write(TEST_PATH, &RED_TEST.replace("fn adds() {", "fn adds( ){"))?;
    let out = lint(&["rust"], &repo.commit("messy")?).await?;
    let out = out.ok_or("the layout error was missed")?;
    assert_eq!(out.status, CheckStatus::Failed, "{out:?}");

    // Another file's layout is not the author's to fix (rustfmt follows `mod`).
    let with_mod = format!("mod old;\n\n{RED_TEST}");
    repo.write(TEST_PATH, &with_mod)?;
    repo.write("tests/old.rs", "pub fn old( ){}\n")?;
    assert_eq!(lint(&["rust"], &repo.commit("debt")?).await?, None);
    Ok(())
}

/// Real ruff: whether an import of a module still to be written is sorted right is unknowable, a
/// repo's own ignores stay in force, and a broken config is not the author's failure.
#[cfg(unix)]
#[tokio::test]
async fn python_spec_lint_leaves_import_order_to_the_fast_check() -> TestResult {
    if !crate::common::has_tool("ruff") {
        return Ok(());
    }
    let repo = Repo::new()?;
    repo.write(
        "ruff.toml",
        "[lint]\nselect = [\"E\", \"F\", \"I\"]\nignore = [\"E711\"]\n",
    )?;
    let base = repo.commit("base")?;
    let jigs = JigRegistry::load_at_base(&repo.path, &base, &["python".to_owned()]).await?;
    let ok = "import pytest\n\nfrom newpkg import f\n\nassert f(pytest) == None\n";
    for (body, want) in [
        (ok.to_owned(), CheckStatus::Passed),
        (format!("import os\n{ok}"), CheckStatus::Failed),
    ] {
        repo.write("tests/test_f.py", &body)?;
        let ctx = repo.ctx(&base, &repo.commit("spec")?).await?;
        let out = jigs
            .run(JigMode::Lint, &ctx, None, &BTreeMap::new())
            .await?;
        assert_eq!(out.status, want, "{out:?}");
        let blamed = style_failure(
            &repo,
            &base,
            &["python"],
            &ctx.commit_sha,
            "tests/test_f.py",
        );
        assert_eq!(blamed.await?.is_some(), want == CheckStatus::Failed);
    }
    repo.write("ruff.toml", "not toml")?;
    let head = repo.commit("broken config")?;
    let blamed = style_failure(&repo, &base, &["python"], &head, "tests/test_f.py").await?;
    assert_eq!(blamed, None);
    Ok(())
}

/// The other built-in linters stop before the compiler or type checker, which would fail here.
#[cfg(unix)]
#[tokio::test]
async fn spec_lint_runs_no_type_checker_or_compiler() -> TestResult {
    let repo = Repo::new()?;
    repo.write("go.mod", "module example.com/m\n\ngo 1.22\n")?;
    repo.write("Package.swift", "// swift-tools-version: 6.0\n")?;
    repo.write(".swiftlint.yml", "")?;
    let base = repo.commit("base")?;
    for file in ["a.py", "a.go", "a.swift"] {
        repo.write(file, "\n")?;
    }
    let head = repo.commit("tests")?;
    let bin = repo.scratch().join("bin");
    for tool in ["mypy", "pyright", "go", "swift"] {
        crate::common::script(&bin, tool, "echo too far; exit 1")?;
    }
    for (jig, linter) in [("python", "ruff"), ("go", "gofmt"), ("swift", "swiftlint")] {
        let jigs = JigRegistry::load_at_base(&repo.path, &base, &[jig.to_owned()]).await?;
        for (body, want) in [
            ("exit 0", CheckStatus::Passed),
            ("echo bad; exit 1", CheckStatus::Failed),
        ] {
            crate::common::script(&bin, linter, body)?;
            let env = crate::common::path_with_bin(&bin);
            let out = jigs
                .run(JigMode::Lint, &repo.ctx(&base, &head).await?, None, &env)
                .await?;
            assert_eq!(out.status, want, "{jig}: {out:?}");
        }
    }
    Ok(())
}
