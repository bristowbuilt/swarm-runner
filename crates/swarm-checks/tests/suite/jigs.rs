//! Built-in jig embedding, marker detection, and exit-code / timeout mapping.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use swarm_checks::jigs::detect_jigs;
use swarm_checks::{CheckError, JigMode, JigRegistry, JigSource, VISUAL_QA_SCRIPT};
use swarm_core::gates::ProofKind;
use swarm_core::ports::CheckStatus;

use crate::common::{Repo, TestResult};

#[test]
fn all_builtin_jigs_and_visual_runner_are_embedded() -> TestResult {
    let ids = JigRegistry::builtin_ids();
    assert_eq!(
        ids,
        [
            "rust",
            "typescript",
            "python",
            "swift",
            "openapi",
            "sql-migrations"
        ]
    );
    for id in ids {
        let jig = JigRegistry::builtin(id).ok_or("missing builtin")?;
        assert_eq!(jig.source, JigSource::BuiltIn);
        assert!(jig.check_script.starts_with("#!/bin/sh"), "{id}");
        assert!(
            jig.prompt_hints.is_some_and(|h| !h.trim().is_empty()),
            "{id}"
        );
    }
    assert!(JigRegistry::builtin("cobol").is_none());
    assert!(VISUAL_QA_SCRIPT.contains("SWARM_VISUAL_QA_MISSING_TOOL:"));
    Ok(())
}

#[test]
fn markers_select_jigs() {
    let files: Vec<String> = [
        "Cargo.toml",
        "web/package.json",
        "pyproject.toml",
        "Package.swift",
        "openapi.yaml",
        "migrations/001_init.sql",
    ]
    .map(str::to_owned)
    .to_vec();
    assert_eq!(
        detect_jigs(&files),
        ["rust", "python", "swift", "openapi", "sql-migrations"]
    );
    assert_eq!(detect_jigs(&["README.md".to_owned()]).len(), 0);
    // A bare `.py` tree (no packaging marker) is still Python.
    let bare = ["README.md", "src/buggy_counter.py"].map(str::to_owned);
    assert_eq!(detect_jigs(&bare), ["python"]);
    // Python helper scripts in a Rust repo do not add the Python jig.
    let rust = ["Cargo.toml", "scripts/check_v2_limits.py"].map(str::to_owned);
    assert_eq!(detect_jigs(&rust), ["rust"]);
    // Swift jig auto-detects only when Package.swift or ios/Package.swift is present.
    assert_eq!(detect_jigs(&["Package.swift".to_owned()]), ["swift"]);
    let multilang_pkg = ["Cargo.toml", "ios/Package.swift"].map(str::to_owned);
    assert_eq!(detect_jigs(&multilang_pkg), ["rust", "swift"]);
    let rust_xcode = ["Cargo.toml", "ios/SmokeApp.xcodeproj/project.pbxproj"].map(str::to_owned);
    assert_eq!(detect_jigs(&rust_xcode), ["rust"]);
    let ts_xcode = ["package.json", "ios/App.xcodeproj/project.pbxproj"].map(str::to_owned);
    assert_eq!(detect_jigs(&ts_xcode), ["typescript"]);
}

#[tokio::test]
async fn auto_detects_rust_from_base_cargo_toml() -> TestResult {
    let repo = Repo::new()?;
    repo.write("Cargo.toml", "[package]\nname = \"x\"\n")?;
    let base = repo.commit("rust project")?;
    // An uncommitted marker in the worktree is not seen.
    repo.write("package.json", "{}\n")?;
    let jigs = JigRegistry::load_at_base(&repo.path, &base, &[]).await?;
    let ids: Vec<&str> = jigs.jigs().iter().map(|j| j.id.as_str()).collect();
    assert_eq!(ids, ["rust"]);
    assert_eq!(
        jigs.jigs().first().map(|j| j.source),
        Some(JigSource::BuiltIn)
    );
    Ok(())
}

#[tokio::test]
async fn unknown_or_invalid_configured_jigs_are_errors() -> TestResult {
    let repo = Repo::new()?;
    let base = repo.commit("empty")?;
    for bad in ["nope", "../x", "UPPER"] {
        let res = JigRegistry::load_at_base(&repo.path, &base, &[bad.to_owned()]).await;
        assert!(
            matches!(res, Err(CheckError::InvalidInput(_))),
            "{bad}: {res:?}"
        );
    }
    Ok(())
}

/// Commits repo jigs exiting `0`, `1`, `2`, plus one that hangs and one recording its args.
fn jig_repo() -> Result<(Repo, swarm_core::ids::CommitSha), Box<dyn std::error::Error + Send + Sync>>
{
    let repo = Repo::new()?;
    repo.script(".swarm/jigs/pass/check", "exit 0")?;
    repo.script(".swarm/jigs/fail/check", "echo boom; exit 1")?;
    repo.script(".swarm/jigs/tool/check", "echo 'missing: frob'; exit 2")?;
    repo.script(".swarm/jigs/hang/check", "sleep 30")?;
    let args_file = repo.scratch().join("args.txt");
    repo.script(
        ".swarm/jigs/args/check",
        &format!(
            "printf '%s|' \"$SWARM_CHECK_MODE\" \"$@\" > '{}'",
            args_file.display()
        ),
    )?;
    let base = repo.commit("jigs")?;
    Ok((repo, base))
}

async fn run(
    repo: &Repo,
    base: &swarm_core::ids::CommitSha,
    ids: &[&str],
    mode: JigMode,
    timeout: Duration,
) -> Result<swarm_core::ports::CheckOutcome, Box<dyn std::error::Error + Send + Sync>> {
    let ids: Vec<String> = ids.iter().map(|s| (*s).to_owned()).collect();
    let jigs = JigRegistry::load_at_base(&repo.path, base, &ids).await?;
    let mut ctx = repo.ctx(base, base).await?;
    ctx.timeout = timeout;
    Ok(jigs.run(mode, &ctx, Some(base), &BTreeMap::new()).await?)
}

#[tokio::test]
async fn exit_codes_map_to_statuses() -> TestResult {
    let (repo, base) = jig_repo()?;
    let t = Duration::from_secs(30);
    let cases = [
        (&["pass"][..], CheckStatus::Passed),
        (&["fail"][..], CheckStatus::Failed),
        (&["tool"][..], CheckStatus::MissingTool),
        (&["tool", "pass"][..], CheckStatus::MissingTool),
        // Runs every jig and reports all failures; MissingTool outranks Failed.
        (&["pass", "fail", "tool"][..], CheckStatus::MissingTool),
    ];
    for (ids, want) in cases {
        let outcome = run(&repo, &base, ids, JigMode::Full, t).await?;
        assert_eq!(outcome.status, want, "{ids:?}: {}", outcome.summary);
        assert_eq!(outcome.kind, ProofKind::FullCheck);
    }
    let failed = run(&repo, &base, &["pass", "fail", "tool"], JigMode::Full, t).await?;
    assert!(failed.summary.contains("fail:"), "{}", failed.summary);
    assert!(failed.summary.contains("tool:"), "{}", failed.summary);
    assert!(
        failed
            .output_excerpt
            .as_deref()
            .is_some_and(|o| o.contains("boom") && o.contains("missing: frob")),
        "{:?}",
        failed.output_excerpt
    );
    let empty = JigRegistry::default();
    let ctx = repo.ctx(&base, &base).await?;
    let none = empty
        .run(JigMode::Full, &ctx, None, &BTreeMap::new())
        .await?;
    assert_eq!(none.status, CheckStatus::MissingTool);
    Ok(())
}

#[tokio::test]
async fn timeout_kills_the_jig_and_is_an_environment_failure() -> TestResult {
    let (repo, base) = jig_repo()?;
    let start = Instant::now();
    let outcome = run(
        &repo,
        &base,
        &["hang"],
        JigMode::Full,
        Duration::from_millis(500),
    )
    .await?;
    assert_eq!(
        outcome.status,
        CheckStatus::EnvironmentFailure,
        "{}",
        outcome.summary
    );
    assert!(outcome.summary.contains("timed out"), "{}", outcome.summary);
    assert!(start.elapsed() < Duration::from_secs(10));
    Ok(())
}

#[tokio::test]
async fn mixed_timeout_and_code_failure_reports_failed_with_code_error_at_tail() -> TestResult {
    let (repo, base) = jig_repo()?;
    for ids in [&["hang", "fail"][..], &["fail", "hang"][..]] {
        let outcome = run(&repo, &base, ids, JigMode::Full, Duration::from_secs(2)).await?;
        assert_eq!(
            outcome.status,
            CheckStatus::Failed,
            "{ids:?}: {}",
            outcome.summary
        );
        assert!(
            outcome.summary.contains("hang:") && outcome.summary.contains("fail:"),
            "{ids:?}: {}",
            outcome.summary
        );
        let excerpt = outcome.output_excerpt.as_deref().unwrap_or_default();
        assert!(
            excerpt.ends_with("boom"),
            "{ids:?}: expected code error at tail, got {excerpt:?}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn fast_and_full_modes_pass_the_documented_arguments() -> TestResult {
    let (repo, base) = jig_repo()?;
    let args_file = repo.scratch().join("args.txt");
    let wt = repo.path.display().to_string();
    let t = Duration::from_secs(30);

    run(&repo, &base, &["args"], JigMode::Fast, t).await?;
    let fast = std::fs::read_to_string(&args_file)?;
    assert_eq!(fast, format!("fast|--mode|fast|--base|{base}|{wt}|"));

    run(&repo, &base, &["args"], JigMode::Full, t).await?;
    let full = std::fs::read_to_string(&args_file)?;
    assert_eq!(full, format!("full|--mode|full|{wt}|"));
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn swift_jig_rejects_unregistered_xcodegen_swift_files_until_in_pbxproj() -> TestResult {
    let repo = Repo::new()?;
    let args_log = repo.scratch().join("swift-args.log");
    crate::common::script(
        repo.scratch(),
        "bin/swift",
        &format!("printf '%s\\n' \"$*\" >> '{}'\nexit 0", args_log.display()),
    )?;
    let bin = repo.scratch().join("bin");
    let path_env = format!(
        "{}:{}",
        bin.display(),
        swarm_sandbox::platform::login_shell_path()
    );
    let env = BTreeMap::from([("PATH".to_owned(), path_env)]);

    repo.write("ios/Package.swift", "// swift-tools-version: 5.9\n")?;
    repo.write("ios/project.yml", "name: App\n")?;
    repo.write("ios/Sources/Core/Core.swift", "public struct Core {}\n")?;
    repo.write("ios/Tests/CoreTests/CoreTests.swift", "struct T {}\n")?;
    repo.write("ios/App/ExistingView.swift", "struct ExistingView {}\n")?;
    repo.write(
        "ios/App.xcodeproj/project.pbxproj",
        "/* ExistingView.swift in Sources */\n",
    )?;
    let base = repo.commit("xcodegen base")?;

    // Unregistered `ios/App/NewFile.swift` fails fast in both Fast and Full modes.
    repo.write("ios/App/NewFile.swift", "struct NewFile {}\n")?;
    let head = repo.commit("add unregistered file")?;
    let jigs = JigRegistry::load_at_base(&repo.path, &base, &["swift".to_owned()]).await?;
    let ctx = repo.ctx(&base, &head).await?;

    for mode in [JigMode::Fast, JigMode::Full] {
        let out = jigs.run(mode, &ctx, Some(&base), &env).await?;
        assert_eq!(out.status, CheckStatus::Failed, "{mode:?}: {out:?}");
        let excerpt = out.output_excerpt.as_deref().unwrap_or_default();
        assert!(
            excerpt.contains(
                "swift jig: 'ios/App/NewFile.swift' is not registered in ios/App.xcodeproj/project.pbxproj — run 'xcodegen generate'"
            ),
            "{mode:?}: {excerpt}"
        );
    }
    assert!(
        !args_log.exists(),
        "swift must not run when pbxproj is stale"
    );

    // Substring `MyNewFile.swift` in pbxproj must not satisfy `NewFile.swift`.
    repo.write(
        "ios/App.xcodeproj/project.pbxproj",
        "/* ExistingView.swift in Sources */\n/* MyNewFile.swift in Sources */\n",
    )?;
    let head_sub = repo.commit("substring only")?;
    let ctx_sub = repo.ctx(&base, &head_sub).await?;
    let out_sub = jigs.run(JigMode::Full, &ctx_sub, Some(&base), &env).await?;
    assert_eq!(out_sub.status, CheckStatus::Failed, "{out_sub:?}");

    // Registering `NewFile.swift` in `project.pbxproj` passes in both Fast and Full modes.
    repo.write(
        "ios/App.xcodeproj/project.pbxproj",
        "/* ExistingView.swift in Sources */\n/* NewFile.swift in Sources */\n",
    )?;
    let head2 = repo.commit("register file in pbxproj")?;
    let ctx2 = repo.ctx(&base, &head2).await?;
    for mode in [JigMode::Fast, JigMode::Full] {
        let out = jigs.run(mode, &ctx2, Some(&base), &env).await?;
        assert_eq!(out.status, CheckStatus::Passed, "{mode:?}: {out:?}");
    }
    let logged = std::fs::read_to_string(&args_log)?;
    assert!(logged.contains("--config-path"), "{logged}");
    assert!(logged.contains("--security-path"), "{logged}");
    Ok(())
}

/// Built-in jigs without structured reports (`openapi`, `sql-migrations`) stay untrusted, and
/// declared test/lint stages whose tool is missing return `MissingTool` rather than passing.
#[cfg(unix)]
fn path_without(
    scratch: &std::path::Path,
    excluded: &str,
) -> crate::common::Res<BTreeMap<String, String>> {
    let mut kept = Vec::new();
    for (i, dir) in swarm_sandbox::platform::login_shell_path()
        .split(':')
        .filter(|d| !d.is_empty())
        .enumerate()
    {
        let p = std::path::Path::new(dir);
        if !p.join(excluded).exists() {
            kept.push(dir.to_owned());
            continue;
        }
        let f = scratch.join(format!("path-{excluded}-{i}"));
        std::fs::create_dir_all(&f)?;
        for ent in std::fs::read_dir(p)?.flatten() {
            if ent.file_name() != excluded {
                let _ = std::os::unix::fs::symlink(ent.path(), f.join(ent.file_name()));
            }
        }
        kept.push(f.to_string_lossy().into_owned());
    }
    Ok(BTreeMap::from([("PATH".to_owned(), kept.join(":"))]))
}

#[cfg(unix)]
#[tokio::test]
async fn untrusted_jigs_and_missing_declared_stage_tools() -> TestResult {
    for (id, want) in [
        ("openapi", false),
        ("sql-migrations", false),
        ("rust", true),
    ] {
        assert_eq!(
            JigRegistry::builtin(id)
                .ok_or(id)?
                .emits_structured_report(),
            want
        );
    }

    let (miss, pass) = (CheckStatus::MissingTool, CheckStatus::Passed);
    for (jig_id, files, excluded, want) in [
        (
            "python",
            vec![
                ("pyproject.toml", "[tool.pytest.ini_options]\n"),
                ("a.py", "X = 1\n"),
            ],
            "pytest",
            miss,
        ),
        (
            "python",
            vec![("tests/test_a.py", "def test_x(): assert 1 == 2\n")],
            "pytest",
            miss,
        ),
        (
            "python",
            vec![
                (
                    "tests/test_u.py",
                    "import unittest\n\n\nclass T(unittest.TestCase):\n    def test_ok(self):\n        self.assertEqual(1, 1)\n",
                ),
                ("tests/test_p.py", "import pytest\n"),
            ],
            "pytest",
            miss,
        ),
        (
            "python",
            vec![(
                "tests/test_u.py",
                "import unittest\n\n\nclass T(unittest.TestCase):\n    def test_ok(self):\n        self.assertEqual(1, 1)\n",
            )],
            "pytest",
            pass,
        ),
        (
            "python",
            vec![("pyproject.toml", "[tool.ruff]\n"), ("a.py", "X = 1\n")],
            "ruff",
            miss,
        ),
        (
            "typescript",
            vec![
                ("package.json", r#"{"name":"x"}"#),
                ("tsconfig.json", "{}"),
                ("a.ts", "export const x = 1;\n"),
            ],
            "tsc",
            miss,
        ),
        (
            "swift",
            vec![
                (
                    "Package.swift",
                    "// swift-tools-version: 6.0\nimport PackageDescription\nlet package = Package(name: \"S\", targets: [.target(name: \"S\")])\n",
                ),
                ("Sources/S/S.swift", "public let x = 1\n"),
                (".swiftlint.yml", "disabled_rules: []\n"),
            ],
            "swiftlint",
            miss,
        ),
    ] {
        let r = Repo::new()?;
        for (p, c) in files {
            r.write(p, c)?;
        }
        let base = r.commit(jig_id)?;
        let env = path_without(r.scratch(), excluded)?;
        let jigs = JigRegistry::load_at_base(&r.path, &base, &[jig_id.to_owned()]).await?;
        let out = jigs
            .run(JigMode::Full, &r.ctx(&base, &base).await?, None, &env)
            .await?;
        assert_eq!(out.status, want, "{jig_id}/{excluded}: {out:?}");
    }
    Ok(())
}
