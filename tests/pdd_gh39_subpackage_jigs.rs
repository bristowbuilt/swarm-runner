//! PDD Layer 1 proof suite for T2 (`campaign-t2-gh-39-typescript-rust-jigs-on`, GH #39),
//! Proof Tier: `Standard`.
//!
//! - `INV-SJ1`: `[project] jigs` accepts both legacy string entries (`"rust"`) and
//!   sub-package table entries (`{ kind = "typescript", dir = "server" }`), normalizes
//!   relative paths, rejects unsafe paths/kinds/unknown fields, deduplicates `load_jig_hints`
//!   by jig kind, and round-trips through JSON and `.swarm.toml` parsing.
//! - `INV-SJ2`: `detect_jigs` discovers `Cargo.toml`, `package.json`, and `pyproject.toml` /
//!   `requirements.txt` at both root (depth 0) and 1 level down (depth 1), skips hidden and
//!   build/vendor directories, never descends to depth >= 2, and is deterministic.
//! - `INV-SJ3`: `select_jigs_for_diff` preserves strictly additive root jig coverage (`dir: None`
//!   runs on any non-empty diff, while explicit sub-package-only `[project] jigs` omits root),
//!   scopes sub-package jigs (`dir: Some(d)`) strictly to diff-touched directories without
//!   sibling-prefix collisions, and runs all configured jigs when `changed_files` is `None` or empty.
//! - `INV-SJ4`: End-to-end sub-package jig execution in `run_check_suite_with_mode` and the
//!   `swarm-runner check` CLI runs TypeScript (`server/`) and Rust (`engine/`) jigs inside their
//!   sub-package directories, scopes to diff-touched directories (including uncommitted worktree
//!   edits and purely untracked files), never silently passes on unresolvable `--base` or missing
//!   sub-package directories, and prints the exact commands run even on pass.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::too_many_lines,
    reason = "PDD proof suite assertions use expect/unwrap/panic for explicit counterexample diagnostics"
)]

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use proptest::prelude::*;
use proptest::test_runner::{RngSeed, TestRunner};
use tempfile::TempDir;

use swarm_runner::adapters::config::{
    ConfigError, JigSpec, ProjectConfig, detect_jigs, load_or_detect_project_config,
    select_jigs_for_diff,
};
use swarm_runner::adapters::jigs::{CheckStatus, run_check_suite_with_mode, run_doctor_checks};
use swarm_runner::adapters::packs_loader::PacksLoader;
use swarm_runner::core::check_mode::CheckMode;

fn seeded_config(seed: u64, cases: u32) -> ProptestConfig {
    ProptestConfig {
        cases,
        rng_seed: RngSeed::Fixed(seed),
        failure_persistence: None,
        ..ProptestConfig::default()
    }
}

fn join_rel(base: &Path, rel: &str) -> PathBuf {
    rel.split('/').fold(base.to_path_buf(), |p, c| p.join(c))
}

fn git_cmd(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .expect("run git");
    assert!(
        out.status.success(),
        "git {args:?} failed in {}: stdout={} stderr={}",
        dir.display(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

fn init_git_repo(dir: &Path) {
    fs::create_dir_all(dir).expect("mkdir repo");
    git_cmd(dir, &["init", "-q"]);
    git_cmd(dir, &["config", "user.email", "gh39@test.local"]);
    git_cmd(dir, &["config", "user.name", "GH39 Spec"]);
}

fn commit_all(dir: &Path, msg: &str) -> String {
    git_cmd(dir, &["add", "-A"]);
    git_cmd(dir, &["commit", "-q", "-m", msg]);
    git_cmd(dir, &["rev-parse", "HEAD"])
}

fn write_file(path: &Path, content: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("mkdir parent");
    }
    fs::write(path, content).expect("write file");
}

fn write_minimal_rust_crate(dir: &Path, crate_name: &str, lib_rs: &str) {
    write_file(
        &dir.join("Cargo.toml"),
        &format!("[package]\nname = \"{crate_name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n"),
    );
    write_file(&dir.join("src/lib.rs"), lib_rs);
}

// ===========================================================================
// INV-SJ1: [project] jigs config & JigSpec schema, validation & round-trip
// ===========================================================================

#[test]
fn inv_sj1_jigs_config_parses_strings_tables_mixed_and_rejects_invalid() {
    let tmp = TempDir::new().expect("tempdir");

    // 1. Legacy string-only array remains 100% backwards-compatible.
    let legacy_dir = tmp.path().join("legacy");
    write_file(
        &legacy_dir.join(".swarm.toml"),
        r#"
[project]
name = "legacy-app"
jigs = ["rust", "typescript"]
"#,
    );
    let legacy = load_or_detect_project_config(&legacy_dir).expect("parse legacy jigs");
    assert_eq!(
        legacy.project.jigs,
        vec![JigSpec::root("rust"), JigSpec::root("typescript")]
    );
    assert_eq!(legacy.project.jigs[0].step_name(), "jig:rust");
    assert_eq!(legacy.project.jigs[1].step_name(), "jig:typescript");

    // 2. GH #39 table form: [{ kind = "typescript", dir = "server" }, { kind = "rust", dir = "engine" }].
    let subpkg_dir = tmp.path().join("subpkg");
    write_file(
        &subpkg_dir.join(".swarm.toml"),
        r#"
[project]
name = "polyglot-app"
jigs = [
  { kind = "typescript", dir = "server" },
  { kind = "rust", dir = "engine" },
]
"#,
    );
    let subpkg = load_or_detect_project_config(&subpkg_dir).expect("parse subpackage jigs");
    assert_eq!(
        subpkg.project.jigs,
        vec![
            JigSpec::in_dir("typescript", "server"),
            JigSpec::in_dir("rust", "engine"),
        ]
    );
    assert_eq!(subpkg.project.jigs[0].kind, "typescript");
    assert_eq!(subpkg.project.jigs[0].dir.as_deref(), Some("server"));
    assert_eq!(subpkg.project.jigs[0].step_name(), "jig:typescript@server");
    assert_eq!(subpkg.project.jigs[1].step_name(), "jig:rust@engine");
    assert_eq!(subpkg.project.jigs[0].as_ref(), "typescript");

    // 3. Mixed string + table entries, plus `.` / empty / `./dir/` / backslash normalization.
    let mixed_dir = tmp.path().join("mixed");
    write_file(
        &mixed_dir.join(".swarm.toml"),
        r#"
[project]
jigs = [
  "python",
  { kind = "rust" },
  { kind = "typescript", dir = "." },
  { kind = "typescript", dir = "" },
  { kind = "typescript", dir = "./server/" },
  { kind = "rust", dir = "packages\\engine\\" },
]
"#,
    );
    let mixed = load_or_detect_project_config(&mixed_dir).expect("parse mixed jigs");
    assert_eq!(
        mixed.project.jigs,
        vec![
            JigSpec::root("python"),
            JigSpec::root("rust"),
            JigSpec::root("typescript"),
            JigSpec::root("typescript"),
            JigSpec::in_dir("typescript", "server"),
            JigSpec::in_dir("rust", "packages/engine"),
        ]
    );

    // 4. Invalid entries MUST be rejected at parse time (never silently ignored or traversed).
    let invalid_configs = [
        (
            "parent_traversal",
            r#"[project]\njigs = [{ kind = "rust", dir = "../escape" }]"#,
        ),
        (
            "nested_traversal",
            r#"[project]\njigs = [{ kind = "typescript", dir = "server/../../etc" }]"#,
        ),
        (
            "abs_unix_dir",
            r#"[project]\njigs = [{ kind = "rust", dir = "/etc" }]"#,
        ),
        (
            "abs_win_dir",
            r#"[project]\njigs = [{ kind = "rust", dir = "C:\\Windows" }]"#,
        ),
        ("empty_kind_str", r#"[project]\njigs = [""]"#),
        ("unsafe_kind", r#"[project]\njigs = ["../evil"]"#),
        (
            "empty_kind_table",
            r#"[project]\njigs = [{ kind = "   ", dir = "server" }]"#,
        ),
        (
            "unknown_field_typo",
            r#"[project]\njigs = [{ kind = "typescript", path = "server" }]"#,
        ),
    ];
    for (case_name, raw_escaped) in invalid_configs {
        let raw = raw_escaped.replace("\\n", "\n");
        let bad_dir = tmp.path().join(format!("bad-{case_name}"));
        write_file(&bad_dir.join(".swarm.toml"), &raw);
        let res = load_or_detect_project_config(&bad_dir);
        assert!(
            matches!(
                res,
                Err(ConfigError::Parse { .. } | ConfigError::Invalid { .. })
            ),
            "invalid config case `{case_name}` must fail cleanly, got {res:?}"
        );
    }

    // 5. Doctor checks still detect `typescript` when configured only as a sub-package jig.
    let checks = run_doctor_checks(&subpkg);
    assert!(
        checks.iter().any(|c| c.tool == "node"),
        "doctor must check `node` when a sub-package typescript jig is configured: {checks:?}"
    );

    // 6. `load_jig_hints` deduplicates duplicate kinds across root + sub-package entries.
    let packs = PacksLoader::default_from_env_or_cwd();
    let single_ts = packs.load_jig_hints(&subpkg_dir, &[JigSpec::root("typescript")]);
    let dup_ts = packs.load_jig_hints(
        &subpkg_dir,
        &[
            JigSpec::root("typescript"),
            JigSpec::in_dir("typescript", "server"),
        ],
    );
    assert_eq!(
        dup_ts, single_ts,
        "load_jig_hints must deduplicate repeated jig kinds across root and sub-packages"
    );
}

#[test]
fn inv_sj1_jig_spec_serde_roundtrip_and_normalization_proptest() {
    let kind_s = prop_oneof![
        Just("rust".to_owned()),
        Just("typescript".to_owned()),
        Just("python".to_owned()),
        "[a-z][a-z0-9_-]{1,12}",
    ];
    let dir_s = prop::option::of(
        prop::collection::vec("[a-z][a-z0-9_-]{0,10}", 1..=2).prop_map(|parts| parts.join("/")),
    );
    let list_s = prop::collection::vec((kind_s, dir_s), 0..=6);

    TestRunner::new(seeded_config(0x39_0001, 64))
        .run(&list_s, |entries| {
            let specs: Vec<JigSpec> = entries
                .into_iter()
                .map(|(k, d)| match d {
                    Some(dir) => JigSpec::in_dir(k, dir),
                    None => JigSpec::root(k),
                })
                .collect();

            for spec in &specs {
                prop_assert!(spec.validate().is_ok(), "valid JigSpec rejected: {spec:?}");
                prop_assert_eq!(spec.as_ref(), spec.kind.as_str());
                match &spec.dir {
                    None => prop_assert_eq!(spec.step_name(), format!("jig:{}", spec.kind)),
                    Some(d) => prop_assert_eq!(spec.step_name(), format!("jig:{}@{d}", spec.kind)),
                }
            }

            // JSON round-trip (root serializes as plain string, sub-package as object).
            for spec in &specs {
                let json_val = serde_json::to_value(spec).expect("json serialize");
                if spec.dir.is_none() {
                    prop_assert!(
                        json_val.is_string(),
                        "root JigSpec must serialize as legacy string: {json_val}"
                    );
                } else {
                    prop_assert!(
                        json_val.is_object(),
                        "sub-package JigSpec must serialize as object: {json_val}"
                    );
                }
                let back: JigSpec = serde_json::from_value(json_val).expect("json deserialize");
                prop_assert_eq!(&back, spec);
            }

            // TOML parsing via `.swarm.toml` inline array syntax (mixing strings and `{ kind, dir }` tables).
            let toml_items: Vec<String> = specs
                .iter()
                .map(|s| match &s.dir {
                    None => format!("\"{}\"", s.kind),
                    Some(d) => format!("{{ kind = \"{}\", dir = \"{d}\" }}", s.kind),
                })
                .collect();
            let raw_toml = format!("[project]\njigs = [{}]\n", toml_items.join(", "));
            let decoded: ProjectConfig = toml::from_str(&raw_toml).expect("toml deserialize");
            prop_assert_eq!(decoded.project.jigs, specs);
            Ok(())
        })
        .expect("INV-SJ1 proptest failed");
}

// ===========================================================================
// INV-SJ2: 1-level-down manifest auto-detection
// ===========================================================================

#[test]
fn inv_sj2_detect_jigs_covers_gh39_layout_and_explicit_override() {
    let tmp = TempDir::new().expect("tempdir");
    let repo = tmp.path().join("gh39-repo");
    fs::create_dir_all(&repo).expect("mkdir");

    // Exact GH #39 repo layout:
    //   package.json
    //   engine/Cargo.toml
    //   server/package.json
    //   server/tsconfig.json
    write_file(&repo.join("package.json"), r#"{"name":"root"}"#);
    write_file(
        &join_rel(&repo, "engine/Cargo.toml"),
        "[package]\nname = \"engine\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write_file(
        &join_rel(&repo, "server/package.json"),
        r#"{"name":"server"}"#,
    );
    write_file(&join_rel(&repo, "server/tsconfig.json"), "{}");

    // Hidden, excluded, and 2-levels-down manifests that MUST NOT be detected.
    write_file(
        &join_rel(&repo, ".hidden/Cargo.toml"),
        "[package]\nname=\"h\"\n",
    );
    write_file(&join_rel(&repo, "node_modules/pkg/package.json"), "{}");
    write_file(
        &join_rel(&repo, "target/Cargo.toml"),
        "[package]\nname=\"t\"\n",
    );
    write_file(&join_rel(&repo, "dist/package.json"), "{}");
    write_file(
        &join_rel(&repo, "packages/nested/Cargo.toml"),
        "[package]\nname=\"n\"\n",
    );
    write_file(&join_rel(&repo, "apps/web/package.json"), "{}");
    write_file(
        &join_rel(&repo, "services/ml/pyproject.toml"),
        "[project]\nname=\"ml\"\n",
    );

    let detected = detect_jigs(&repo);
    let expected = vec![
        JigSpec::root("typescript"),
        JigSpec::in_dir("rust", "engine"),
        JigSpec::in_dir("typescript", "server"),
    ];
    assert_eq!(
        detected, expected,
        "GH #39 layout must detect root typescript + engine rust + server typescript only"
    );

    // Without .swarm.toml, load_or_detect_project_config populates the same detected jigs.
    let auto_cfg = load_or_detect_project_config(&repo).expect("auto-detect config");
    assert_eq!(auto_cfg.project.jigs, expected);

    // Explicit non-empty jigs in .swarm.toml override auto-detection.
    write_file(
        &repo.join(".swarm.toml"),
        r#"
[project]
jigs = [{ kind = "typescript", dir = "server" }]
"#,
    );
    let explicit_cfg = load_or_detect_project_config(&repo).expect("explicit config");
    assert_eq!(
        explicit_cfg.project.jigs,
        vec![JigSpec::in_dir("typescript", "server")]
    );
}

#[test]
fn inv_sj2_detect_jigs_depth1_boundary_and_exclusions_proptest() {
    #[derive(Debug, Clone, Copy)]
    enum Manifest {
        Cargo,
        PackageJson,
        Pyproject,
        Requirements,
    }
    impl Manifest {
        fn file_name(self) -> &'static str {
            match self {
                Self::Cargo => "Cargo.toml",
                Self::PackageJson => "package.json",
                Self::Pyproject => "pyproject.toml",
                Self::Requirements => "requirements.txt",
            }
        }
        fn jig_kind(self) -> &'static str {
            match self {
                Self::Cargo => "rust",
                Self::PackageJson => "typescript",
                Self::Pyproject | Self::Requirements => "python",
            }
        }
    }

    let manifest_s = prop_oneof![
        Just(Manifest::Cargo),
        Just(Manifest::PackageJson),
        Just(Manifest::Pyproject),
        Just(Manifest::Requirements),
    ];
    let subdir_name_s = prop_oneof![
        Just("server".to_owned()),
        Just("engine".to_owned()),
        Just("api".to_owned()),
        Just("web".to_owned()),
        Just("worker".to_owned()),
        Just("cli".to_owned()),
    ];
    let excluded_dir_s = prop_oneof![
        Just(".git".to_owned()),
        Just(".swarm".to_owned()),
        Just(".venv".to_owned()),
        Just("target".to_owned()),
        Just("node_modules".to_owned()),
        Just("dist".to_owned()),
        Just("build".to_owned()),
        Just("vendor".to_owned()),
        Just("venv".to_owned()),
        Just("__pycache__".to_owned()),
    ];

    let case_s = (
        prop::collection::vec(manifest_s.clone(), 0..=3),
        prop::collection::vec((subdir_name_s.clone(), manifest_s.clone()), 0..=5),
        prop::collection::vec((excluded_dir_s, manifest_s.clone()), 0..=3),
        prop::collection::vec((subdir_name_s, manifest_s), 0..=3),
    );

    TestRunner::new(seeded_config(0x39_0002, 48))
        .run(&case_s, |(root_m, depth1_m, excluded_m, depth2_m)| {
            let tmp = TempDir::new().expect("tempdir");
            let repo = tmp.path();
            let mut expected = BTreeSet::new();

            for m in root_m {
                write_file(&repo.join(m.file_name()), "# manifest\n");
                expected.insert(JigSpec::root(m.jig_kind()));
            }
            for (dir, m) in depth1_m {
                write_file(&repo.join(&dir).join(m.file_name()), "# manifest\n");
                expected.insert(JigSpec::in_dir(m.jig_kind(), &dir));
            }
            for (ex, m) in excluded_m {
                write_file(&repo.join(&ex).join(m.file_name()), "# excluded\n");
            }
            for (parent, m) in depth2_m {
                write_file(
                    &repo.join(&parent).join("nested").join(m.file_name()),
                    "# depth2\n",
                );
            }

            let first = detect_jigs(repo);
            let second = detect_jigs(repo);
            prop_assert_eq!(&first, &second, "detect_jigs must be deterministic");

            let got_set: BTreeSet<JigSpec> = first.iter().cloned().collect();
            prop_assert_eq!(
                got_set.len(),
                first.len(),
                "detect_jigs must not return duplicate entries: {:?}",
                first
            );
            prop_assert_eq!(got_set, expected);
            Ok(())
        })
        .expect("INV-SJ2 proptest failed");
}

// ===========================================================================
// INV-SJ3: Pure diff-scoped jig selection (`select_jigs_for_diff`)
// ===========================================================================

#[test]
fn inv_sj3_select_jigs_for_diff_concrete_and_proptest() {
    // 1. Auto-detected layout (root + sub-packages): root jig is strictly additive (always runs
    //    on any non-empty diff, preserving existing root coverage), while untouched sub-packages
    //    are skipped.
    let auto_jigs = vec![
        JigSpec::root("typescript"),
        JigSpec::in_dir("rust", "engine"),
        JigSpec::in_dir("typescript", "server"),
    ];

    // None or empty diff -> runs all configured jigs (never silently skips all checks).
    assert_eq!(select_jigs_for_diff(&auto_jigs, None), auto_jigs);
    assert_eq!(select_jigs_for_diff(&auto_jigs, Some(&[])), auto_jigs);

    // Touching only `server/` keeps root coverage AND adds `typescript@server`, skipping `engine`.
    assert_eq!(
        select_jigs_for_diff(&auto_jigs, Some(&["server/src/auth.ts".to_owned()])),
        vec![
            JigSpec::root("typescript"),
            JigSpec::in_dir("typescript", "server"),
        ]
    );
    // Touching only `engine/` keeps root coverage AND adds `rust@engine`, skipping `server`.
    assert_eq!(
        select_jigs_for_diff(&auto_jigs, Some(&["engine/src/lib.rs".to_owned()])),
        vec![
            JigSpec::root("typescript"),
            JigSpec::in_dir("rust", "engine"),
        ]
    );
    // Sibling prefix (`server-docs/`) does NOT match `dir = "server"`.
    assert_eq!(
        select_jigs_for_diff(&auto_jigs, Some(&["server-docs/readme.md".to_owned()])),
        vec![JigSpec::root("typescript")]
    );

    // 2. Explicit sub-package-only config (GH #39's `.swarm.toml`: omits slow root suite):
    let sub_only = vec![
        JigSpec::in_dir("typescript", "server"),
        JigSpec::in_dir("rust", "engine"),
    ];
    assert_eq!(select_jigs_for_diff(&sub_only, None), sub_only);
    assert_eq!(select_jigs_for_diff(&sub_only, Some(&[])), sub_only);
    assert_eq!(
        select_jigs_for_diff(&sub_only, Some(&["server/src/auth.ts".to_owned()])),
        vec![JigSpec::in_dir("typescript", "server")]
    );
    // Windows backslashes and leading `./` normalize identically.
    assert_eq!(
        select_jigs_for_diff(&sub_only, Some(&[r".\server\src\rate_limit.ts".to_owned()])),
        vec![JigSpec::in_dir("typescript", "server")]
    );
    assert_eq!(
        select_jigs_for_diff(&sub_only, Some(&["engine/src/lib.rs".to_owned()])),
        vec![JigSpec::in_dir("rust", "engine")]
    );
    assert_eq!(
        select_jigs_for_diff(
            &sub_only,
            Some(&["server/src/a.ts".to_owned(), "engine/Cargo.toml".to_owned()])
        ),
        sub_only
    );
    assert_eq!(
        select_jigs_for_diff(&sub_only, Some(&["server-docs/readme.md".to_owned()])),
        Vec::<JigSpec>::new()
    );
    assert_eq!(
        select_jigs_for_diff(&sub_only, Some(&["README.md".to_owned()])),
        Vec::<JigSpec>::new()
    );

    // 3. Traditional single-package root-only config always runs on any non-empty diff.
    let root_only = vec![JigSpec::root("rust")];
    assert_eq!(
        select_jigs_for_diff(&root_only, Some(&["src/main.rs".to_owned()])),
        root_only
    );

    // 4. Seeded property test over arbitrary configs and changed file lists.
    let sub_dirs = ["server", "engine", "api", "web"];
    let jig_s = prop_oneof![
        Just(JigSpec::root("rust")),
        Just(JigSpec::root("typescript")),
        Just(JigSpec::in_dir("typescript", "server")),
        Just(JigSpec::in_dir("rust", "engine")),
        Just(JigSpec::in_dir("python", "api")),
        Just(JigSpec::in_dir("typescript", "web")),
    ];
    let file_s = prop_oneof![
        Just("package.json".to_owned()),
        Just("src/index.ts".to_owned()),
        Just("server/src/auth.ts".to_owned()),
        Just("server/package.json".to_owned()),
        Just("server-extra/foo.ts".to_owned()),
        Just("engine/src/lib.rs".to_owned()),
        Just("engine2/Cargo.toml".to_owned()),
        Just("api/app.py".to_owned()),
        Just("web/src/App.tsx".to_owned()),
        Just("./server/tsconfig.json".to_owned()),
        Just(r"engine\src\main.rs".to_owned()),
    ];

    TestRunner::new(seeded_config(0x39_0003, 96))
        .run(
            &(
                prop::collection::vec(jig_s, 0..=6),
                prop::option::of(prop::collection::vec(file_s, 0..=6)),
            ),
            |(jigs, changed)| {
                let selected = select_jigs_for_diff(&jigs, changed.as_deref());

                // Order preservation: `selected` is always a subsequence of `jigs`.
                let mut cursor = 0;
                for s in &selected {
                    while cursor < jigs.len() && &jigs[cursor] != s {
                        cursor += 1;
                    }
                    prop_assert!(
                        cursor < jigs.len(),
                        "selected jig {s:?} not found in order in {jigs:?}"
                    );
                    cursor += 1;
                }

                let Some(changed_slice) = changed.as_deref().filter(|f| !f.is_empty()) else {
                    prop_assert_eq!(selected, jigs);
                    return Ok(());
                };

                let norm_files: Vec<String> = changed_slice
                    .iter()
                    .map(|f| {
                        let s = f.replace('\\', "/");
                        s.strip_prefix("./").unwrap_or(&s).to_owned()
                    })
                    .collect();

                let in_dir =
                    |file: &str, dir: &str| file == dir || file.starts_with(&format!("{dir}/"));

                for jig in &jigs {
                    // Root jigs (dir: None) always run on any non-empty diff (strictly additive);
                    // sub-package jigs (dir: Some(d)) run iff a changed file lies under `d`.
                    let expected_selected = match jig.dir.as_deref() {
                        Some(d) => norm_files.iter().any(|f| in_dir(f, d)),
                        None => true,
                    };
                    prop_assert_eq!(
                        selected.contains(jig),
                        expected_selected,
                        "mismatch for jig={:?}, files={:?}, selected={:?}",
                        jig,
                        norm_files,
                        selected
                    );
                }

                // Sanity: none of the sub_dirs accidentally matched sibling prefixes.
                for d in sub_dirs {
                    let sibling_only = norm_files.iter().all(|f| !in_dir(f, d));
                    if sibling_only {
                        prop_assert!(
                            !selected.iter().any(|j| j.dir.as_deref() == Some(d)),
                            "dir `{d}` must not match sibling prefixes in {norm_files:?}"
                        );
                    }
                }
                Ok(())
            },
        )
        .expect("INV-SJ3 proptest failed");
}

// ===========================================================================
// INV-SJ4: End-to-end sub-package Rust & TypeScript jig execution + command output
// ===========================================================================

#[test]
fn inv_sj4_rust_subpackage_engine_diff_scoped_and_prints_commands() {
    let tmp = TempDir::new().expect("tempdir");
    let repo = tmp.path().join("polyglot");
    init_git_repo(&repo);

    // Explicit GH #39 config: sub-package jigs only (omits slow/failing root `package.json`).
    write_file(
        &repo.join(".swarm.toml"),
        r#"
[project]
jigs = [
  { kind = "typescript", dir = "server" },
  { kind = "rust", dir = "engine" },
]
"#,
    );
    write_file(
        &repo.join("package.json"),
        r#"{"name":"root","scripts":{"test":"exit 1"}}"#,
    );
    write_file(
        &join_rel(&repo, "server/package.json"),
        r#"{"name":"server","scripts":{"typecheck":"exit 1","test":"exit 1"}}"#,
    );
    write_minimal_rust_crate(
        &repo.join("engine"),
        "engine_crate",
        "pub fn double(x: i32) -> i32 {\n    x * 2\n}\n\n#[cfg(test)]\nmod tests {\n    use super::double;\n\n    #[test]\n    fn doubles() {\n        assert_eq!(double(3), 6);\n    }\n}\n",
    );
    let base_sha = commit_all(&repo, "initial polyglot layout");

    // Edit ONLY engine/src/lib.rs (valid Rust change).
    write_minimal_rust_crate(
        &repo.join("engine"),
        "engine_crate",
        "pub fn double(x: i32) -> i32 {\n    x + x\n}\n\n#[cfg(test)]\nmod tests {\n    use super::double;\n\n    #[test]\n    fn doubles() {\n        assert_eq!(double(4), 8);\n    }\n}\n",
    );
    let _after_engine_edit = commit_all(&repo, "update engine");

    let cfg = load_or_detect_project_config(&repo).expect("load polyglot config");
    let packs = PacksLoader::default_from_env_or_cwd();

    let report = run_check_suite_with_mode(
        &repo,
        &cfg,
        &packs,
        Some(&base_sha),
        &[],
        true,
        CheckMode::Full,
    );
    assert_eq!(
        report.status,
        CheckStatus::Pass,
        "engine-only diff must pass without invoking root/server jigs: {report:?}"
    );
    let step_names: Vec<&str> = report.jig_steps.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(
        step_names,
        vec!["jig:rust@engine"],
        "only jig:rust@engine should run for engine-only diff, got {step_names:?}"
    );
    let engine_step = &report.jig_steps[0];
    assert!(
        engine_step.output.contains("cargo fmt"),
        "passing rust jig output must print `cargo fmt` command: {:?}",
        engine_step.output
    );
    assert!(
        engine_step.output.contains("cargo clippy"),
        "passing full rust jig output must print `cargo clippy` command: {:?}",
        engine_step.output
    );
    assert!(
        engine_step.output.contains("cargo test") || engine_step.output.contains("cargo nextest"),
        "passing full rust jig output must print `cargo test`/`cargo nextest` command: {:?}",
        engine_step.output
    );

    // CLI `swarm-runner check --target <repo> --base <base_sha>` must visibly print the executed
    // commands to stdout even when passing!
    let cli_out = Command::new(env!("CARGO_BIN_EXE_swarm-runner"))
        .args(["check", "--target"])
        .arg(&repo)
        .args(["--base", &base_sha, "--mode", "full"])
        .output()
        .expect("run swarm-runner check");
    let cli_stdout = String::from_utf8_lossy(&cli_out.stdout);
    assert!(
        cli_out.status.success(),
        "swarm-runner check CLI must exit 0 on passing engine diff:\nstdout={cli_stdout}\nstderr={}",
        String::from_utf8_lossy(&cli_out.stderr)
    );
    assert!(
        cli_stdout.contains("jig:rust@engine")
            && cli_stdout.contains("cargo fmt")
            && (cli_stdout.contains("cargo test") || cli_stdout.contains("cargo nextest")),
        "swarm-runner check CLI stdout must print sub-package jig and commands run on pass:\n{cli_stdout}"
    );

    // Unresolvable `--base` MUST NOT select zero jigs or silently pass.
    let bad_base = run_check_suite_with_mode(
        &repo,
        &cfg,
        &packs,
        Some("deadbeefdeadbeefdeadbeefdeadbeefdeadbeef"),
        &[],
        true,
        CheckMode::Full,
    );
    assert_ne!(
        bad_base.status,
        CheckStatus::Pass,
        "unresolvable --base must never silently pass: {bad_base:?}"
    );
    assert!(
        !bad_base.jig_steps.is_empty(),
        "unresolvable --base must record failure step(s), never empty jig_steps: {bad_base:?}"
    );
    assert!(
        bad_base
            .jig_steps
            .iter()
            .any(|s| s.name == "jig:rust@engine"),
        "unresolvable --base must still select configured sub-package jigs (not drop them): {:?}",
        bad_base.jig_steps
    );

    // Now break engine/src/lib.rs -> gate MUST fail with CodeFailure on jig:rust@engine.
    write_minimal_rust_crate(
        &repo.join("engine"),
        "engine_crate",
        "pub fn double(x: i32) -> i32 {\n    \"not_an_int\"\n}\n",
    );
    let fail_report = run_check_suite_with_mode(
        &repo,
        &cfg,
        &packs,
        Some(&base_sha),
        &[],
        true,
        CheckMode::Full,
    );
    assert_eq!(fail_report.status, CheckStatus::CodeFailure);
    assert!(
        fail_report
            .jig_steps
            .iter()
            .any(|s| s.name == "jig:rust@engine" && s.status == CheckStatus::CodeFailure),
        "broken engine crate must fail jig:rust@engine: {:?}",
        fail_report.jig_steps
    );
}

#[test]
fn inv_sj4_dirty_worktree_and_untracked_files_select_subpackage_jigs() {
    let tmp = TempDir::new().expect("tempdir");
    let repo = tmp.path().join("dirty-worktree-repo");
    init_git_repo(&repo);

    write_file(
        &repo.join(".swarm.toml"),
        r#"
[project]
jigs = [
  { kind = "rust", dir = "engine" },
]
"#,
    );
    write_file(
        &join_rel(&repo, "server/src/auth.ts"),
        "export function ok(): boolean { return true; }\n",
    );
    let clean_lib = "pub fn ok() -> i32 {\n    1\n}\n";
    write_minimal_rust_crate(&repo.join("engine"), "engine_crate", clean_lib);
    let base_sha = commit_all(&repo, "initial commit");

    // Committed diff `base..HEAD` touches ONLY `server/src/auth.ts` (NOT `engine/`).
    write_file(
        &join_rel(&repo, "server/src/auth.ts"),
        "export function ok(): boolean { return false; }\n",
    );
    let _server_only_commit = commit_all(&repo, "edit server only");

    let cfg = load_or_detect_project_config(&repo).expect("load config");
    let packs = PacksLoader::default_from_env_or_cwd();

    // Sanity: with clean worktree and base..HEAD touching only server/, engine jig is skipped.
    let before = run_check_suite_with_mode(
        &repo,
        &cfg,
        &packs,
        Some(&base_sha),
        &[],
        true,
        CheckMode::Full,
    );
    assert_eq!(before.status, CheckStatus::Pass);
    assert!(
        before.jig_steps.is_empty(),
        "clean engine/ with server-only diff should skip jig:rust@engine: {:?}",
        before.jig_steps
    );

    // 1. Write an UNTRACKED broken `engine/src/bad.rs` + uncommitted `mod bad;` in `engine/src/lib.rs`.
    //    Even though `base..HEAD` only touched `server/`, the dirty worktree MUST trigger `jig:rust@engine`
    //    and fail with `CodeFailure`!
    write_file(
        &join_rel(&repo, "engine/src/bad.rs"),
        "pub fn broken() -> i32 {\n    \"not_an_int\"\n}\n",
    );
    write_file(
        &join_rel(&repo, "engine/src/lib.rs"),
        "mod bad;\n\npub fn ok() -> i32 {\n    bad::broken()\n}\n",
    );
    let dirty_fail = run_check_suite_with_mode(
        &repo,
        &cfg,
        &packs,
        Some(&base_sha),
        &[],
        true,
        CheckMode::Full,
    );
    assert_eq!(
        dirty_fail.status,
        CheckStatus::CodeFailure,
        "dirty uncommitted + untracked broken engine code must fail gate: {dirty_fail:?}"
    );
    assert!(
        dirty_fail
            .jig_steps
            .iter()
            .any(|s| s.name == "jig:rust@engine" && s.status == CheckStatus::CodeFailure),
        "jig:rust@engine must run and fail on dirty worktree edit: {:?}",
        dirty_fail.jig_steps
    );

    // 2. Purely UNTRACKED file inside `engine/` (revert tracked edit in `engine/src/lib.rs`,
    //    remove `bad.rs`, add only an untracked `engine/notes.txt`): MUST still select `jig:rust@engine`!
    let _ = fs::remove_file(join_rel(&repo, "engine/src/bad.rs"));
    write_file(&join_rel(&repo, "engine/src/lib.rs"), clean_lib);
    write_file(&join_rel(&repo, "engine/notes.txt"), "untracked file\n");
    let untracked_only = run_check_suite_with_mode(
        &repo,
        &cfg,
        &packs,
        Some(&base_sha),
        &[],
        true,
        CheckMode::Full,
    );
    assert_eq!(
        untracked_only.status,
        CheckStatus::Pass,
        "clean engine with untracked file should pass: {untracked_only:?}"
    );
    assert_eq!(
        untracked_only
            .jig_steps
            .iter()
            .map(|s| s.name.as_str())
            .collect::<Vec<_>>(),
        vec!["jig:rust@engine"],
        "purely untracked file inside engine/ must still select jig:rust@engine"
    );
}

#[test]
fn inv_sj4_missing_subpackage_dir_fails_loudly_as_code_failure() {
    let tmp = TempDir::new().expect("tempdir");
    let repo = tmp.path().join("missing-subdir-repo");
    fs::create_dir_all(&repo).expect("mkdir");
    write_file(
        &repo.join(".swarm.toml"),
        r#"
[project]
jigs = [{ kind = "typescript", dir = "nonexistent-pkg" }]
"#,
    );
    let cfg = load_or_detect_project_config(&repo).expect("load config");
    let packs = PacksLoader::default_from_env_or_cwd();

    let report = run_check_suite_with_mode(&repo, &cfg, &packs, None, &[], true, CheckMode::Full);
    assert_eq!(
        report.status,
        CheckStatus::CodeFailure,
        "missing configured sub-package dir must fail as CodeFailure, got {report:?}"
    );
    assert!(
        report.jig_steps.iter().any(|s| {
            s.name == "jig:typescript@nonexistent-pkg"
                && s.status == CheckStatus::CodeFailure
                && s.output.contains("nonexistent-pkg")
        }),
        "missing sub-package dir step must name the directory and report CodeFailure: {:?}",
        report.jig_steps
    );
}

/// Runs the TypeScript sub-package end-to-end test in a child process with fake `npm` and `tsc`
/// shims prepended to `PATH`, so it needs zero external Node packages and never mutates the
/// parent test process's environment.
#[cfg(unix)]
#[test]
fn inv_sj4_typescript_subpackage_server_diff_scoped_and_prints_commands() {
    use std::os::unix::fs::PermissionsExt;

    const CHILD_ENV: &str = "SWARM_GH39_TS_SUBPKG_CHILD";
    const TEST_NAME: &str = "inv_sj4_typescript_subpackage_server_diff_scoped_and_prints_commands";

    if std::env::var_os(CHILD_ENV).is_none() {
        let shim_tmp = TempDir::new().expect("shim tempdir");
        let bin_dir = shim_tmp.path().join("bin");
        fs::create_dir_all(&bin_dir).expect("mkdir bin");

        // Stand-in `npm`: records `.ran-<script>` in CWD; fails with exit 1 if `.fail-<script>` exists.
        let npm_shim = bin_dir.join("npm");
        fs::write(
            &npm_shim,
            r#"#!/bin/sh
if [ "$1" = "run" ] && [ -n "$2" ]; then
  script="$2"
  : > ".ran-${script}"
  if [ -e ".fail-${script}" ]; then
    echo "simulated failure in $(pwd): npm run ${script}" >&2
    exit 1
  fi
  exit 0
fi
echo "unexpected npm args: $*" >&2
exit 1
"#,
        )
        .expect("write npm shim");
        fs::set_permissions(&npm_shim, fs::Permissions::from_mode(0o755)).expect("chmod npm");

        // Stand-in `tsc`: records `.ran-tsc` in CWD; fails if `.fail-tsc` exists.
        let tsc_shim = bin_dir.join("tsc");
        fs::write(
            &tsc_shim,
            r#"#!/bin/sh
: > ".ran-tsc"
if [ -e ".fail-tsc" ]; then
  echo "simulated tsc error in $(pwd)" >&2
  exit 1
fi
exit 0
"#,
        )
        .expect("write tsc shim");
        fs::set_permissions(&tsc_shim, fs::Permissions::from_mode(0o755)).expect("chmod tsc");

        let cur_path = std::env::var_os("PATH").unwrap_or_default();
        let mut paths = vec![bin_dir];
        paths.extend(std::env::split_paths(&cur_path));
        let joined_path = std::env::join_paths(paths).expect("join PATH");

        let out = Command::new(std::env::current_exe().expect("test exe"))
            .args([TEST_NAME, "--exact", "--test-threads=1", "--nocapture"])
            .env(CHILD_ENV, "1")
            .env("PATH", joined_path)
            .output()
            .expect("spawn child test");
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            out.status.success() && stdout.contains("1 passed"),
            "child test failed:\nstdout={stdout}\nstderr={stderr}"
        );
        return;
    }

    let tmp = TempDir::new().expect("tempdir");
    let repo = tmp.path().join("ts-subpkg-repo");
    init_git_repo(&repo);

    // Exact GH #39 layout with explicit `.swarm.toml` listing sub-package jigs (omitting slow root):
    // - root package.json has a failing `test` script (marked with `.fail-test`) so any accidental
    //   invocation of the root jig under explicit sub-package config immediately surfaces.
    // - server/package.json has `typecheck` + `test` + `tsconfig.json`.
    // - engine/Cargo.toml exists (no root Cargo.toml).
    write_file(
        &repo.join(".swarm.toml"),
        r#"
[project]
jigs = [
  { kind = "typescript", dir = "server" },
  { kind = "rust", dir = "engine" },
]
"#,
    );
    write_file(
        &repo.join("package.json"),
        r#"{"name":"root","scripts":{"test":"echo root-suite"}}"#,
    );
    write_file(
        &repo.join(".fail-test"),
        "root must not run under explicit sub-package config",
    );
    write_file(
        &join_rel(&repo, "server/package.json"),
        r#"{"name":"server","scripts":{"typecheck":"tsc --noEmit","test":"node --test"}}"#,
    );
    write_file(&join_rel(&repo, "server/tsconfig.json"), "{}");
    write_file(
        &join_rel(&repo, "server/src/auth.ts"),
        "export function allow(): boolean { return true; }\n",
    );
    write_minimal_rust_crate(
        &repo.join("engine"),
        "engine_crate",
        "pub fn ok() -> i32 {\n    1\n}\n",
    );
    let base_sha = commit_all(&repo, "initial GH39 repo");

    // 1. Diff touches ONLY `server/src/auth.ts`.
    write_file(
        &join_rel(&repo, "server/src/auth.ts"),
        "export function allow(role: string): boolean { return role === 'admin'; }\n",
    );
    let _server_commit = commit_all(&repo, "update server auth");

    let cfg = load_or_detect_project_config(&repo).expect("load explicit sub-package config");
    let packs = PacksLoader::default_from_env_or_cwd();

    // Fast mode on server-only diff: runs typecheck in server/, skips test, skips root & engine.
    let fast = run_check_suite_with_mode(
        &repo,
        &cfg,
        &packs,
        Some(&base_sha),
        &[],
        true,
        CheckMode::Fast,
    );
    assert_eq!(
        fast.status,
        CheckStatus::Pass,
        "fast server check failed: {fast:?}"
    );
    let fast_names: Vec<&str> = fast.jig_steps.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(fast_names, vec!["jig:typescript@server"]);
    assert!(join_rel(&repo, "server/.ran-typecheck").is_file());
    assert!(!join_rel(&repo, "server/.ran-test").exists());
    assert!(
        !repo.join(".ran-test").exists(),
        "root npm test must NOT run under explicit sub-package config"
    );
    assert!(
        fast.jig_steps[0].output.contains("npm run typecheck"),
        "fast ts jig must print `npm run typecheck`: {:?}",
        fast.jig_steps[0].output
    );
    assert!(
        !fast.jig_steps[0].output.contains("npm run test"),
        "fast ts jig must NOT claim `npm run test` ran: {:?}",
        fast.jig_steps[0].output
    );

    // Full mode on server-only diff: runs BOTH typecheck and test in server/, NOT root or engine.
    let _ = fs::remove_file(join_rel(&repo, "server/.ran-typecheck"));
    let full = run_check_suite_with_mode(
        &repo,
        &cfg,
        &packs,
        Some(&base_sha),
        &[],
        true,
        CheckMode::Full,
    );
    assert_eq!(
        full.status,
        CheckStatus::Pass,
        "full server check failed: {full:?}"
    );
    let full_names: Vec<&str> = full.jig_steps.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(full_names, vec!["jig:typescript@server"]);
    assert!(join_rel(&repo, "server/.ran-typecheck").is_file());
    assert!(join_rel(&repo, "server/.ran-test").is_file());
    assert!(
        !repo.join(".ran-test").exists(),
        "root npm test must NOT run under explicit sub-package config"
    );
    assert!(
        full.jig_steps[0].output.contains("npm run typecheck")
            && full.jig_steps[0].output.contains("npm run test"),
        "full ts jig must print exact commands run (`npm run typecheck`, `npm run test`): {:?}",
        full.jig_steps[0].output
    );

    // 2. Failing typecheck in server/ MUST fail the full check gate (no silent pass!).
    write_file(&join_rel(&repo, "server/.fail-typecheck"), "boom");
    let fail_tc = run_check_suite_with_mode(
        &repo,
        &cfg,
        &packs,
        Some(&base_sha),
        &[],
        true,
        CheckMode::Full,
    );
    assert_eq!(
        fail_tc.status,
        CheckStatus::CodeFailure,
        "broken server typecheck must fail full check: {fail_tc:?}"
    );
    let _ = fs::remove_file(join_rel(&repo, "server/.fail-typecheck"));

    // 3. Failing tests in server/ MUST fail the full check gate.
    write_file(&join_rel(&repo, "server/.fail-test"), "boom");
    let fail_test = run_check_suite_with_mode(
        &repo,
        &cfg,
        &packs,
        Some(&base_sha),
        &[],
        true,
        CheckMode::Full,
    );
    assert_eq!(
        fail_test.status,
        CheckStatus::CodeFailure,
        "broken server tests must fail full check: {fail_test:?}"
    );
    let _ = fs::remove_file(join_rel(&repo, "server/.fail-test"));

    // 4. Sub-package with tsconfig.json and NO `typecheck` script runs `tsc --noEmit` in `server/`
    //    and prints `tsc --noEmit` in step output.
    write_file(
        &join_rel(&repo, "server/package.json"),
        r#"{"name":"server","scripts":{"test":"node --test"}}"#,
    );
    let _ = fs::remove_file(join_rel(&repo, "server/.ran-tsc"));
    let tsc_report = run_check_suite_with_mode(
        &repo,
        &cfg,
        &packs,
        Some(&base_sha),
        &[],
        true,
        CheckMode::Full,
    );
    assert_eq!(
        tsc_report.status,
        CheckStatus::Pass,
        "tsconfig-only sub-package must run tsc --noEmit and pass: {tsc_report:?}"
    );
    assert!(
        join_rel(&repo, "server/.ran-tsc").is_file(),
        "tsc --noEmit must run inside server/"
    );
    assert!(
        tsc_report.jig_steps[0].output.contains("tsc --noEmit"),
        "step output must print `tsc --noEmit`: {:?}",
        tsc_report.jig_steps[0].output
    );

    // 5. No `--base` (base_sha = None): runs ALL configured sub-package jigs (`server` + `engine`).
    let no_base = run_check_suite_with_mode(&repo, &cfg, &packs, None, &[], true, CheckMode::Full);
    let no_base_names: BTreeSet<&str> = no_base.jig_steps.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(
        no_base_names,
        BTreeSet::from(["jig:rust@engine", "jig:typescript@server"]),
        "without --base, all configured sub-package jigs must run: {no_base_names:?}"
    );
    assert_eq!(
        no_base.status,
        CheckStatus::Pass,
        "clean server + engine sub-packages must pass when no --base is supplied: {no_base:?}"
    );

    // 6. Auto-detected mode (no `.swarm.toml`, root `package.json` passes): root jig is strictly
    //    additive on a purely server-only diff (runs root `jig:typescript` + `jig:typescript@server`,
    //    while still skipping untouched `jig:rust@engine`).
    let _ = fs::remove_file(repo.join(".swarm.toml"));
    let _ = fs::remove_file(repo.join(".fail-test"));
    let _ = fs::remove_file(repo.join(".ran-test"));
    let _ = fs::remove_file(join_rel(&repo, "server/.ran-typecheck"));
    let _ = fs::remove_file(join_rel(&repo, "server/.ran-test"));
    let _ = fs::remove_file(join_rel(&repo, "server/.ran-tsc"));
    let auto_base_sha = commit_all(&repo, "switch to auto-detect without .swarm.toml");
    write_file(
        &join_rel(&repo, "server/src/auth.ts"),
        "export function allow(role: string): boolean { return role === 'owner'; }\n",
    );
    let _auto_server_commit = commit_all(&repo, "server-only edit under auto-detect");
    let auto_cfg = load_or_detect_project_config(&repo).expect("auto-detect without .swarm.toml");
    let auto_report = run_check_suite_with_mode(
        &repo,
        &auto_cfg,
        &packs,
        Some(&auto_base_sha),
        &[],
        true,
        CheckMode::Full,
    );
    assert_eq!(
        auto_report.status,
        CheckStatus::Pass,
        "auto-detected server-only diff must pass: {auto_report:?}"
    );
    let auto_names: BTreeSet<&str> = auto_report
        .jig_steps
        .iter()
        .map(|s| s.name.as_str())
        .collect();
    assert_eq!(
        auto_names,
        BTreeSet::from(["jig:typescript", "jig:typescript@server"]),
        "auto-detected server-only diff must run root + server jigs and skip untouched engine: {auto_names:?}"
    );
    assert!(
        repo.join(".ran-test").is_file(),
        "auto-detected root jig must still run on server-only diff (strictly additive)"
    );
}
