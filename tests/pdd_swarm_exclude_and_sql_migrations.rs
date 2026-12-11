#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "PDD spec integration tests assert invariants explicitly"
)]

//! Locked PDD spec for T1 (`campaign-t1-exclude-swarm-in-static-impac`):
//!
//! 1. Unconditional `.swarm/` (and `.git/`) exclusion in config defaults, static checks
//!    (`collect_source_files`, `collect_manifest_files`, `run_check_suite*`), and `run_impact_scan`.
//! 2. `packs/jigs/sql-migrations/check` fixes:
//!    - Table-level `ALTER TABLE ... ADD [CONSTRAINT ...]` clauses never enter column-level
//!      `ADD` matching (no false positives on `constraint`/`foreign`, while real FKs and
//!      PK/UNIQUE indexes remain accurately tracked).
//!    - `--base <sha>` scopes lint errors strictly to migrations added/modified since `<base>`
//!      (tracked via `git diff` + untracked via `git ls-files`), while still parsing all
//!      `migrations/*.sql` for cross-migration `indexed_prefixes` and `seen_prefixes`.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use proptest::prelude::*;
use proptest::test_runner::{Config, RngAlgorithm, TestRng, TestRunner};
use tempfile::TempDir;

use swarm_runner::adapters::config::{ProjectConfig, RatchetConfig, load_or_detect_project_config};
use swarm_runner::adapters::impact::run_impact_scan;
use swarm_runner::adapters::jigs::{
    CheckStatus, OwnershipFence, collect_source_files, run_check_suite, run_check_suite_with_fence,
    run_check_suite_with_fence_and_mode, run_check_suite_with_mode,
};
use swarm_runner::adapters::packs_loader::PacksLoader;
use swarm_runner::core::check_mode::CheckMode;
use swarm_runner::core::checks::FindingKind;

fn seeded_runner(seed_byte: u8, cases: u32) -> TestRunner {
    TestRunner::new_with_rng(
        Config {
            cases,
            failure_persistence: None,
            ..Config::default()
        },
        TestRng::from_seed(RngAlgorithm::ChaCha, &[seed_byte; 32]),
    )
}

fn write_file(root: &Path, rel: &str, content: &str) {
    let full = root.join(rel);
    if let Some(parent) = full.parent() {
        fs::create_dir_all(parent).expect("create parent directories");
    }
    fs::write(&full, content).expect("write fixture file");
}

fn init_git_repo(dir: &Path) {
    for args in [
        &["init", "-q"][..],
        &["config", "user.email", "pdd-t1@example.com"][..],
        &["config", "user.name", "PDD T1"][..],
    ] {
        let status = Command::new("git")
            .args(args)
            .current_dir(dir)
            .status()
            .expect("run git setup");
        assert!(status.success(), "git {args:?} failed");
    }
}

fn git_commit_all(dir: &Path, msg: &str) -> String {
    let add = Command::new("git")
        .args(["add", "-A"])
        .current_dir(dir)
        .status()
        .expect("git add");
    assert!(add.success(), "git add failed");
    let commit = Command::new("git")
        .args(["commit", "-q", "-m", msg])
        .current_dir(dir)
        .status()
        .expect("git commit");
    assert!(commit.success(), "git commit failed");
    let rev = Command::new("git")
        .args(["rev-parse", "HEAD"])
        .current_dir(dir)
        .output()
        .expect("git rev-parse");
    assert!(rev.status.success(), "git rev-parse failed");
    String::from_utf8_lossy(&rev.stdout).trim().to_owned()
}

fn combined_output(out: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

fn resolve_sql_migrations_script(tmp: &Path, repo: &Path) -> PathBuf {
    let embedded = PacksLoader::new(tmp.join("missing-packs"));
    embedded
        .resolve_jig_check_script(repo, &[], "sql-migrations")
        .expect("resolve embedded sql-migrations jig script")
}

fn jig_command(script: &Path) -> Command {
    let mut cmd = Command::new(swarm_runner::adapters::platform::shell_program());
    cmd.arg(script);
    swarm_runner::adapters::platform::apply_windows_shell_env(&mut cmd);
    cmd
}

// ===========================================================================
// INV-T1-1: `default_exclude_dirs()` includes `.swarm`
// ===========================================================================

#[test]
fn inv_t1_1_default_exclude_dirs_includes_swarm() {
    let ratchet = RatchetConfig::default();
    assert!(
        ratchet.exclude_dirs.iter().any(|d| d == ".swarm"),
        "RatchetConfig::default().exclude_dirs must include \".swarm\"; got {:?}",
        ratchet.exclude_dirs
    );
    for expected in ["target", "node_modules", ".git", ".repos", "dist", ".swarm"] {
        assert!(
            ratchet.exclude_dirs.iter().any(|d| d == expected),
            "default_exclude_dirs() missing expected entry {expected:?}; got {:?}",
            ratchet.exclude_dirs
        );
    }

    // Deserializing TOML without explicit `ratchet.exclude_dirs` uses default_exclude_dirs().
    let parsed: ProjectConfig = toml::from_str("[ratchet]\nbaseline_suppressions = 0\n")
        .expect("parse minimal ProjectConfig");
    assert!(
        parsed.ratchet.exclude_dirs.iter().any(|d| d == ".swarm"),
        "serde default exclude_dirs must include \".swarm\"; got {:?}",
        parsed.ratchet.exclude_dirs
    );

    // Auto-detected config on a fresh repo without `.swarm.toml` includes `.swarm`.
    let tmp = TempDir::new().expect("tempdir");
    let detected = load_or_detect_project_config(tmp.path()).expect("detect project config");
    assert!(
        detected.ratchet.exclude_dirs.iter().any(|d| d == ".swarm"),
        "auto-detected ProjectConfig must include \".swarm\"; got {:?}",
        detected.ratchet.exclude_dirs
    );
}

// ===========================================================================
// INV-T1-2: Static scanner unconditionally excludes `.swarm/` (and `.git/`)
// ===========================================================================

#[test]
#[allow(
    clippy::too_many_lines,
    reason = "integration spec verifies all run_check_suite* entry points and falsification"
)]
fn inv_t1_2_static_scanner_unconditionally_excludes_swarm_and_git() {
    let tmp = TempDir::new().expect("tempdir");
    let repo = tmp.path().join("repo");
    fs::create_dir_all(&repo).expect("mkdir repo");
    init_git_repo(&repo);

    // Deliberately omit `.swarm/` from `.gitignore`.
    write_file(&repo, ".gitignore", "target/\n");
    write_file(
        &repo,
        "src/lib.rs",
        "pub fn healthy() -> u32 {\n    42\n}\n",
    );
    write_file(
        &repo,
        "Cargo.toml",
        "[package]\nname = \"clean_demo\"\nversion = \"0.1.0\"\n\n[dependencies]\nserde = \"1.0\"\n",
    );
    // Sibling path whose name starts with `.swarm` (but is NOT `.swarm/`) must still be scanned.
    write_file(
        &repo,
        ".swarm_extra/helper.rs",
        "pub fn sibling_ok() -> u32 {\n    7\n}\n",
    );
    git_commit_all(&repo, "initial clean repo");

    // Untracked `.swarm/` worktree with pre-implementation `todo!()`, bare suppression, and
    // forbidden manifest dependencies — must NEVER be walked or reported.
    write_file(
        &repo,
        ".swarm/runs/run-1/worktrees/spec-author/src/lib.rs",
        "#[allow(dead_code)]\npub fn pending_outline() -> u32 {\n    todo!(\"unimplemented outline\")\n}\n",
    );
    write_file(
        &repo,
        ".swarm/direct.rs",
        "pub fn direct_deferral() {\n    todo!()\n}\n",
    );
    write_file(
        &repo,
        ".swarm/runs/run-1/worktrees/spec-author/Cargo.toml",
        "[package]\nname = \"worktree_demo\"\nversion = \"0.1.0\"\n\n[dependencies]\nforbidden_crate = \"0.1\"\n",
    );
    write_file(
        &repo,
        ".swarm/package.json",
        "{\"name\": \"scratch\", \"dependencies\": {\"forbidden_pkg\": \"1.0.0\"}}\n",
    );
    // Also place a source file inside `.git/` and inside a normalized trailing-slash exclude dir.
    write_file(
        &repo,
        ".git/custom_scratch.rs",
        "pub fn git_scratch() {\n    todo!()\n}\n",
    );
    write_file(
        &repo,
        "generated/stub.rs",
        "pub fn gen_stub() {\n    todo!()\n}\n",
    );
    write_file(
        &repo,
        "generated/Cargo.toml",
        "[package]\nname = \"gen\"\nversion = \"0.1.0\"\n\n[dependencies]\nforbidden_crate = \"0.1\"\n",
    );

    let packs = PacksLoader::new(tmp.path().join("no-packs"));

    // Test both a custom exclude_dirs omitting `.swarm`/`.git` (with trailing slash on `generated/`)
    // and an empty exclude_dirs list (for `.swarm` / `.git` unconditional pruning).
    let mut cfg = ProjectConfig::default();
    cfg.ratchet.exclude_dirs = vec!["target".to_owned(), " generated/ ".to_owned()];
    cfg.boundaries.forbidden_manifest_deps = BTreeMap::from([(
        "**".to_owned(),
        vec!["forbidden_crate".to_owned(), "forbidden_pkg".to_owned()],
    )]);

    let collected = collect_source_files(&repo, &cfg.ratchet.exclude_dirs);
    let collected_paths: Vec<&str> = collected.iter().map(|f| f.path.as_str()).collect();
    assert!(
        collected_paths.contains(&"src/lib.rs"),
        "real repo source file must still be collected; got {collected_paths:?}"
    );
    assert!(
        collected_paths.contains(&".swarm_extra/helper.rs"),
        "sibling `.swarm_extra/` must NOT be falsely pruned by `.swarm` check; got {collected_paths:?}"
    );
    assert!(
        !collected_paths.iter().any(|p| {
            *p == ".swarm"
                || p.starts_with(".swarm/")
                || *p == ".git"
                || p.starts_with(".git/")
                || *p == "generated"
                || p.starts_with("generated/")
        }),
        "collect_source_files must exclude .swarm/, .git/, and normalized exclude_dirs; got {collected_paths:?}"
    );

    // Verify all `run_check_suite*` entry points return Pass with 0 static findings.
    let reports = [
        (
            "run_check_suite",
            run_check_suite(&repo, &cfg, &packs, None, &[], false),
        ),
        (
            "run_check_suite_with_mode(Fast)",
            run_check_suite_with_mode(&repo, &cfg, &packs, None, &[], false, CheckMode::Fast),
        ),
        (
            "run_check_suite_with_mode(Full)",
            run_check_suite_with_mode(&repo, &cfg, &packs, None, &[], false, CheckMode::Full),
        ),
        (
            "run_check_suite_with_fence",
            run_check_suite_with_fence(
                &repo,
                &cfg,
                &packs,
                None,
                &[],
                false,
                OwnershipFence::default(),
            ),
        ),
        (
            "run_check_suite_with_fence_and_mode",
            run_check_suite_with_fence_and_mode(
                &repo,
                &cfg,
                &packs,
                None,
                &[],
                false,
                OwnershipFence::default(),
                CheckMode::Full,
            ),
        ),
    ];

    for (label, report) in reports {
        assert_eq!(
            report.status,
            CheckStatus::Pass,
            "{label} must pass when violations live only in .swarm/, .git/, or excluded dirs; findings={:?}",
            report.static_findings
        );
        assert!(
            report.static_findings.is_empty(),
            "{label} must have 0 static findings; got {:?}",
            report.static_findings
        );
    }

    // Also verify with completely empty exclude_dirs: `.swarm/` and `.git/` remain excluded.
    let mut empty_ex_cfg = cfg.clone();
    empty_ex_cfg.ratchet.exclude_dirs.clear();
    let collected_empty = collect_source_files(&repo, &empty_ex_cfg.ratchet.exclude_dirs);
    assert!(
        !collected_empty.iter().any(|f| f.path == ".swarm"
            || f.path.starts_with(".swarm/")
            || f.path.starts_with(".git/")),
        "empty exclude_dirs must still unconditionally exclude .swarm/ and .git/; got {:?}",
        collected_empty.iter().map(|f| &f.path).collect::<Vec<_>>()
    );

    // Anti-hollow check: a real `todo!()` in `src/` and forbidden dep in root `Cargo.toml`
    // MUST still be flagged.
    write_file(&repo, "src/bad.rs", "pub fn broken() {\n    todo!()\n}\n");
    write_file(
        &repo,
        "Cargo.toml",
        "[package]\nname = \"clean_demo\"\nversion = \"0.1.0\"\n\n[dependencies]\nforbidden_crate = \"0.1\"\n",
    );
    let bad_report = run_check_suite(&repo, &cfg, &packs, None, &[], false);
    assert_eq!(bad_report.status, CheckStatus::CodeFailure);
    assert!(
        bad_report
            .static_findings
            .iter()
            .any(|f| f.kind == FindingKind::SilentDeferral && f.path == "src/bad.rs"),
        "real todo!() in src/bad.rs must be caught; findings={:?}",
        bad_report.static_findings
    );
    assert!(
        bad_report
            .static_findings
            .iter()
            .any(|f| f.kind == FindingKind::ImpureManifestDep && f.path == "Cargo.toml"),
        "forbidden dep in root Cargo.toml must be caught; findings={:?}",
        bad_report.static_findings
    );
    assert!(
        !bad_report
            .static_findings
            .iter()
            .any(|f| f.path.starts_with(".swarm/") || f.path.starts_with(".git/")),
        "findings must still never include .swarm/ or .git/; findings={:?}",
        bad_report.static_findings
    );
}

// ===========================================================================
// INV-T1-3: `run_impact_scan` unconditionally excludes `.swarm/` (and `.git/`)
// ===========================================================================

#[test]
fn inv_t1_3_impact_scan_unconditionally_excludes_swarm_and_git() {
    let tmp = TempDir::new().expect("tempdir");
    let repo = tmp.path().join("repo");
    fs::create_dir_all(&repo).expect("mkdir repo");
    init_git_repo(&repo);

    // Deliberately omit `.swarm/` from `.gitignore`.
    write_file(&repo, ".gitignore", "target/\n");
    write_file(
        &repo,
        "src/core/engine.rs",
        "pub fn vorta_dispatch_symbol() -> u32 {\n    1\n}\n",
    );
    write_file(
        &repo,
        "src/adapters/caller.rs",
        "use crate::core::engine::vorta_dispatch_symbol;\npub fn invoke() -> u32 {\n    let _r = \"/vorta/ping\";\n    vorta_dispatch_symbol()\n}\n",
    );
    write_file(
        &repo,
        ".swarm_extra/caller.rs",
        "pub fn extra_invoke() -> u32 {\n    vorta_dispatch_symbol()\n}\n",
    );
    git_commit_all(&repo, "initial repo");

    // Untracked `.swarm/` worktree files + `.git/` scratch referencing the exact same symbols/routes.
    write_file(
        &repo,
        ".swarm/runs/run-1/worktrees/spec-author/src/lib.rs",
        "use crate::core::engine::vorta_dispatch_symbol;\npub fn outline() {\n    let _r = \"/vorta/ping\";\n    let _ = vorta_dispatch_symbol();\n    todo!()\n}\n",
    );
    write_file(
        &repo,
        ".swarm/runs/run-1/worktrees/spec-author/Cargo.toml",
        "[package]\nname = \"vorta_dispatch_symbol\"\nversion = \"0.1.0\"\n",
    );
    write_file(
        &repo,
        ".swarm/direct_ref.rs",
        "fn direct() { vorta_dispatch_symbol(); }\n",
    );
    write_file(
        &repo,
        ".git/scratch_ref.rs",
        "fn in_git() { vorta_dispatch_symbol(); }\n",
    );

    let targets = vec![
        "vorta_dispatch_symbol".to_owned(),
        "src/core/engine.rs".to_owned(),
        "/vorta/ping".to_owned(),
    ];

    for exclude_dirs in [vec!["target".to_owned()], Vec::new()] {
        let mut cfg = ProjectConfig::default();
        cfg.ratchet.exclude_dirs = exclude_dirs;

        let report = run_impact_scan(&repo, &cfg, &targets, None);
        let hit_paths: Vec<&str> = report.hits.iter().map(|h| h.path.as_str()).collect();

        assert!(
            hit_paths.contains(&"src/adapters/caller.rs"),
            "real caller must be reported by impact_scan; hits={hit_paths:?}"
        );
        assert!(
            hit_paths.contains(&".swarm_extra/caller.rs"),
            "sibling `.swarm_extra/` must NOT be falsely pruned by `.swarm` check; hits={hit_paths:?}"
        );
        assert!(
            !hit_paths.iter().any(|p| {
                *p == ".swarm" || p.starts_with(".swarm/") || *p == ".git" || p.starts_with(".git/")
            }),
            "impact_scan must return 0 hits inside .swarm/ or .git/ even when omitted from exclude_dirs and .gitignore; hits={hit_paths:?}"
        );
    }
}

#[test]
fn inv_t1_2_and_3_proptest_arbitrary_swarm_worktree_paths_never_leak() {
    let mut runner = seeded_runner(0xA1, 10);
    let strategy = ("[a-z0-9]{1,8}", "[a-z0-9_-]{1,10}", "[a-z][a-z0-9_]{1,8}");

    runner
        .run(&strategy, |(run_id, worker, file_stem)| {
            let tmp = TempDir::new().expect("tempdir");
            let repo = tmp.path();
            write_file(repo, ".gitignore", "target/\n");
            write_file(repo, "src/lib.rs", "pub fn stable_symbol() -> u32 { 1 }\n");
            write_file(
                repo,
                "src/caller.rs",
                "pub fn call() -> u32 { stable_symbol() }\n",
            );

            let rel_src = format!(".swarm/runs/run-{run_id}/worktrees/{worker}/src/{file_stem}.rs");
            let rel_toml = format!(".swarm/runs/run-{run_id}/worktrees/{worker}/Cargo.toml");
            write_file(
                repo,
                &rel_src,
                "pub fn stub() { let _ = stable_symbol(); todo!() }\n",
            );
            write_file(
                repo,
                &rel_toml,
                "[package]\nname = \"stable_symbol\"\n[dependencies]\nbanned_dep = \"1\"\n",
            );

            let mut cfg = ProjectConfig::default();
            cfg.ratchet.exclude_dirs = vec!["target".to_owned()];
            cfg.boundaries.forbidden_manifest_deps =
                BTreeMap::from([("**".to_owned(), vec!["banned_dep".to_owned()])]);

            let packs = PacksLoader::new(tmp.path().join("no-packs"));
            let check_rep = run_check_suite(repo, &cfg, &packs, None, &[], false);
            prop_assert_eq!(check_rep.status, CheckStatus::Pass);
            prop_assert!(check_rep.static_findings.is_empty());

            let impact_rep = run_impact_scan(repo, &cfg, &["stable_symbol".to_owned()], None);
            prop_assert!(impact_rep.hits.iter().any(|h| h.path == "src/caller.rs"));
            prop_assert!(
                !impact_rep
                    .hits
                    .iter()
                    .any(|h| h.path == ".swarm" || h.path.starts_with(".swarm/")),
                "impact_scan leaked .swarm path: {:?}",
                impact_rep.hits
            );
            Ok(())
        })
        .unwrap();
}

// ===========================================================================
// INV-T1-4: `sql-migrations` `ALTER TABLE ... ADD` parser
// ===========================================================================

#[test]
#[allow(
    clippy::too_many_lines,
    reason = "integration spec exercises indexed, unindexed, and table-level ALTER TABLE cases"
)]
fn inv_t1_4_sql_migrations_alter_table_add_constraint_and_foreign_key() {
    let tmp = TempDir::new().expect("tempdir");

    // 1. ADD CONSTRAINT fk_name FOREIGN KEY (user_id) REFERENCES users(id) — indexed -> exit 0.
    let proj_named_indexed = tmp.path().join("named-fk-indexed");
    write_file(
        &proj_named_indexed,
        "migrations/0001_init.sql",
        "CREATE TABLE users (id BIGSERIAL PRIMARY KEY, created_at TIMESTAMPTZ NOT NULL);\n\
         CREATE TABLE orders (id BIGSERIAL PRIMARY KEY, user_id BIGINT NOT NULL, created_at TIMESTAMPTZ NOT NULL);\n\
         ALTER TABLE orders ADD CONSTRAINT fk_orders_user FOREIGN KEY (user_id) REFERENCES users(id);\n\
         CREATE INDEX idx_orders_user_id ON orders (user_id);\n",
    );
    let script = resolve_sql_migrations_script(tmp.path(), &proj_named_indexed);
    let out = jig_command(&script)
        .args(["--mode", "full"])
        .arg(&proj_named_indexed)
        .output()
        .expect("run named-fk-indexed");
    assert_eq!(
        out.status.code(),
        Some(0),
        "indexed ALTER TABLE ... ADD CONSTRAINT ... FOREIGN KEY must exit 0; output={}",
        combined_output(&out)
    );

    // 2. ADD CONSTRAINT fk_name FOREIGN KEY (user_id) REFERENCES users(id) — unindexed -> exit 1
    //    naming `orders(user_id)` and NOT `orders(constraint)`.
    let proj_named_unindexed = tmp.path().join("named-fk-unindexed");
    write_file(
        &proj_named_unindexed,
        "migrations/0001_init.sql",
        "CREATE TABLE users (id BIGSERIAL PRIMARY KEY, created_at TIMESTAMPTZ NOT NULL);\n\
         CREATE TABLE orders (id BIGSERIAL PRIMARY KEY, user_id BIGINT NOT NULL, created_at TIMESTAMPTZ NOT NULL);\n\
         ALTER TABLE orders ADD CONSTRAINT fk_orders_user FOREIGN KEY (user_id) REFERENCES users(id);\n",
    );
    let out = jig_command(&script)
        .args(["--mode", "full"])
        .arg(&proj_named_unindexed)
        .output()
        .expect("run named-fk-unindexed");
    let text = combined_output(&out);
    assert_eq!(
        out.status.code(),
        Some(1),
        "unindexed ALTER TABLE ... ADD CONSTRAINT ... FOREIGN KEY must exit 1; output={text}"
    );
    assert!(
        text.contains("orders(user_id)"),
        "expected unindexed FK diagnostic naming orders(user_id); output={text}"
    );
    assert!(
        !text.contains("(constraint)"),
        "must NOT report phantom column (constraint); output={text}"
    );

    // 3. ADD FOREIGN KEY (user_id) REFERENCES users(id) — indexed -> exit 0.
    let proj_anon_indexed = tmp.path().join("anon-fk-indexed");
    write_file(
        &proj_anon_indexed,
        "migrations/0001_init.sql",
        "CREATE TABLE users (id BIGSERIAL PRIMARY KEY, created_at TIMESTAMPTZ NOT NULL);\n\
         CREATE TABLE orders (id BIGSERIAL PRIMARY KEY, user_id BIGINT NOT NULL, created_at TIMESTAMPTZ NOT NULL);\n\
         ALTER TABLE orders ADD FOREIGN KEY (user_id) REFERENCES users(id);\n\
         CREATE INDEX idx_orders_user_id ON orders (user_id);\n",
    );
    let out = jig_command(&script)
        .args(["--mode", "full"])
        .arg(&proj_anon_indexed)
        .output()
        .expect("run anon-fk-indexed");
    assert_eq!(
        out.status.code(),
        Some(0),
        "indexed ALTER TABLE ... ADD FOREIGN KEY must exit 0; output={}",
        combined_output(&out)
    );

    // 4. ADD FOREIGN KEY (user_id) REFERENCES users(id) — unindexed -> exit 1
    //    naming `orders(user_id)` and NOT `orders(foreign)`.
    let proj_anon_unindexed = tmp.path().join("anon-fk-unindexed");
    write_file(
        &proj_anon_unindexed,
        "migrations/0001_init.sql",
        "CREATE TABLE users (id BIGSERIAL PRIMARY KEY, created_at TIMESTAMPTZ NOT NULL);\n\
         CREATE TABLE orders (id BIGSERIAL PRIMARY KEY, user_id BIGINT NOT NULL, created_at TIMESTAMPTZ NOT NULL);\n\
         ALTER TABLE orders ADD FOREIGN KEY (user_id) REFERENCES users(id);\n",
    );
    let out = jig_command(&script)
        .args(["--mode", "full"])
        .arg(&proj_anon_unindexed)
        .output()
        .expect("run anon-fk-unindexed");
    let text = combined_output(&out);
    assert_eq!(
        out.status.code(),
        Some(1),
        "unindexed ALTER TABLE ... ADD FOREIGN KEY must exit 1; output={text}"
    );
    assert!(
        text.contains("orders(user_id)"),
        "expected unindexed FK diagnostic naming orders(user_id); output={text}"
    );
    assert!(
        !text.contains("(foreign)"),
        "must NOT report phantom column (foreign); output={text}"
    );

    // 5. Table-level ADD CONSTRAINT ... PRIMARY KEY / UNIQUE / CHECK / EXCLUDE:
    //    - PK/UNIQUE still cover real FKs via m_ap,
    //    - CHECK / EXCLUDE never trigger false positives,
    //    - ADD CONSTRAINT ... UNIQUE (code) must NOT synthesize a phantom index on `(constraint)`.
    let proj_table_clauses = tmp.path().join("table-clauses-clean");
    write_file(
        &proj_table_clauses,
        "migrations/0001_init.sql",
        "CREATE TABLE users (id BIGSERIAL PRIMARY KEY, created_at TIMESTAMPTZ NOT NULL);\n\
         CREATE TABLE memberships (\n\
         \tuser_id BIGINT NOT NULL,\n\
         \torg_id BIGINT NOT NULL,\n\
         \tstatus TEXT NOT NULL,\n\
         \tcreated_at TIMESTAMPTZ NOT NULL\n\
         );\n\
         ALTER TABLE memberships ADD CONSTRAINT pk_memberships PRIMARY KEY (user_id, org_id);\n\
         ALTER TABLE memberships ADD CONSTRAINT fk_memberships_user FOREIGN KEY (user_id) REFERENCES users(id);\n\
         ALTER TABLE memberships ADD CONSTRAINT chk_memberships_status CHECK (status <> '');\n\
         ALTER TABLE memberships ADD CHECK (org_id > 0);\n\
         ALTER TABLE memberships ADD UNIQUE (org_id);\n\
         ALTER TABLE memberships ADD CONSTRAINT excl_memberships EXCLUDE USING btree (org_id WITH =);\n\
         ALTER TABLE memberships ADD EXCLUDE USING btree (user_id WITH =);\n",
    );
    let out = jig_command(&script)
        .args(["--mode", "full"])
        .arg(&proj_table_clauses)
        .output()
        .expect("run table-clauses-clean");
    assert_eq!(
        out.status.code(),
        Some(0),
        "table-level PK/UNIQUE/CHECK/EXCLUDE clauses must pass cleanly; output={}",
        combined_output(&out)
    );

    // Prove ADD CONSTRAINT ... UNIQUE (code) does NOT falsely index a column named `constraint`.
    let proj_no_phantom_index = tmp.path().join("no-phantom-constraint-index");
    write_file(
        &proj_no_phantom_index,
        "migrations/0001_init.sql",
        "CREATE TABLE users (id BIGSERIAL PRIMARY KEY, created_at TIMESTAMPTZ NOT NULL);\n\
         CREATE TABLE rules (\n\
         \tid BIGSERIAL PRIMARY KEY,\n\
         \t\"constraint\" BIGINT NOT NULL REFERENCES users(id),\n\
         \tcode TEXT NOT NULL\n\
         );\n\
         ALTER TABLE rules ADD CONSTRAINT uq_rules_code UNIQUE (code);\n",
    );
    let out = jig_command(&script)
        .args(["--mode", "full"])
        .arg(&proj_no_phantom_index)
        .output()
        .expect("run no-phantom-constraint-index");
    let text = combined_output(&out);
    assert_eq!(
        out.status.code(),
        Some(1),
        "ADD CONSTRAINT ... UNIQUE must NOT create phantom index on (constraint); output={text}"
    );
    assert!(
        text.contains("rules(constraint)"),
        "expected unindexed FK diagnostic on rules(constraint); output={text}"
    );

    // 6. Real column-level `ALTER TABLE ... ADD [COLUMN] <col> ... REFERENCES ...` is still checked.
    let proj_col_fk_unindexed = tmp.path().join("col-fk-unindexed");
    write_file(
        &proj_col_fk_unindexed,
        "migrations/0001_init.sql",
        "CREATE TABLE users (id BIGSERIAL PRIMARY KEY, created_at TIMESTAMPTZ NOT NULL);\n\
         CREATE TABLE notes (id BIGSERIAL PRIMARY KEY, created_at TIMESTAMPTZ NOT NULL);\n\
         ALTER TABLE notes ADD COLUMN author_id BIGINT REFERENCES users(id);\n",
    );
    let out = jig_command(&script)
        .args(["--mode", "full"])
        .arg(&proj_col_fk_unindexed)
        .output()
        .expect("run col-fk-unindexed");
    let text = combined_output(&out);
    assert_eq!(
        out.status.code(),
        Some(1),
        "unindexed ALTER TABLE ... ADD COLUMN ... REFERENCES must exit 1; output={text}"
    );
    assert!(
        text.contains("notes(author_id)"),
        "expected unindexed FK diagnostic on notes(author_id); output={text}"
    );

    let proj_col_fk_no_kw = tmp.path().join("col-fk-no-kw");
    write_file(
        &proj_col_fk_no_kw,
        "migrations/0001_init.sql",
        "CREATE TABLE users (id BIGSERIAL PRIMARY KEY, created_at TIMESTAMPTZ NOT NULL);\n\
         CREATE TABLE notes (id BIGSERIAL PRIMARY KEY, created_at TIMESTAMPTZ NOT NULL);\n\
         ALTER TABLE notes ADD reviewer_id BIGINT REFERENCES users(id);\n",
    );
    let out = jig_command(&script)
        .args(["--mode", "full"])
        .arg(&proj_col_fk_no_kw)
        .output()
        .expect("run col-fk-no-kw");
    let text = combined_output(&out);
    assert_eq!(
        out.status.code(),
        Some(1),
        "unindexed ALTER TABLE ... ADD <col> ... REFERENCES must exit 1; output={text}"
    );
    assert!(
        text.contains("notes(reviewer_id)"),
        "expected unindexed FK diagnostic on notes(reviewer_id); output={text}"
    );

    // 7. Keyword-prefixed column names and quoted keywords must NOT be skipped by table-level
    //    ADD lookaheads (catches missing word boundaries or overly broad keyword exclusion).
    for (dir_name, alter_stmt, expected_fk) in [
        (
            "col-fk-prefix-foreign",
            "ALTER TABLE notes ADD foreign_user_id BIGINT REFERENCES users(id);",
            "notes(foreign_user_id)",
        ),
        (
            "col-fk-prefix-constraint",
            "ALTER TABLE notes ADD COLUMN constraint_id BIGINT REFERENCES users(id);",
            "notes(constraint_id)",
        ),
        (
            "col-fk-quoted-foreign",
            "ALTER TABLE notes ADD \"foreign\" BIGINT REFERENCES users(id);",
            "notes(foreign)",
        ),
    ] {
        let proj = tmp.path().join(dir_name);
        write_file(
            &proj,
            "migrations/0001_init.sql",
            &format!(
                "CREATE TABLE users (id BIGSERIAL PRIMARY KEY, created_at TIMESTAMPTZ NOT NULL);\n\
                 CREATE TABLE notes (id BIGSERIAL PRIMARY KEY, created_at TIMESTAMPTZ NOT NULL);\n\
                 {alter_stmt}\n"
            ),
        );
        let out = jig_command(&script)
            .args(["--mode", "full"])
            .arg(&proj)
            .output()
            .expect("run keyword-prefix/quoted col fk");
        let text = combined_output(&out);
        assert_eq!(
            out.status.code(),
            Some(1),
            "unindexed '{alter_stmt}' must exit 1; output={text}"
        );
        assert!(
            text.contains(expected_fk),
            "expected unindexed FK diagnostic naming {expected_fk} for '{alter_stmt}'; output={text}"
        );
    }
}

// ===========================================================================
// INV-T1-5: `sql-migrations` `--base <sha>` diff scoping + cross-migration context
// ===========================================================================

#[test]
#[allow(
    clippy::too_many_lines,
    reason = "sequential git-history scenarios verify --base scoping end-to-end"
)]
fn inv_t1_5_sql_migrations_base_scoping_and_cross_migration_context() {
    let tmp = TempDir::new().expect("tempdir");
    let repo = tmp.path().join("mig-base-repo");
    fs::create_dir_all(&repo).expect("mkdir mig-base-repo");
    init_git_repo(&repo);

    // Baseline commit with immutable historical violations:
    // - bare TIMESTAMP
    // - unguarded DROP TABLE
    // - unindexed FK on legacy_orders(user_id)
    // Plus a valid table + index (accounts.org_id) for cross-migration index coverage tests.
    write_file(
        &repo,
        "migrations/0001_legacy_baseline.sql",
        "CREATE TABLE users (id BIGSERIAL PRIMARY KEY, created_at TIMESTAMP NOT NULL);\n\
         CREATE TABLE orgs (id BIGSERIAL PRIMARY KEY, created_at TIMESTAMPTZ NOT NULL);\n\
         CREATE TABLE accounts (id BIGSERIAL PRIMARY KEY, org_id BIGINT NOT NULL, created_at TIMESTAMPTZ NOT NULL);\n\
         CREATE INDEX idx_accounts_org_id ON accounts (org_id);\n\
         CREATE TABLE legacy_orders (id BIGSERIAL PRIMARY KEY, user_id BIGINT NOT NULL REFERENCES users(id));\n\
         DROP TABLE scratch_old;\n",
    );
    let base_sha = git_commit_all(&repo, "immutable legacy baseline");

    let script = resolve_sql_migrations_script(tmp.path(), &repo);

    // 1. Omitting --base lints ALL migrations and catches the baseline violations.
    let no_base = jig_command(&script)
        .args(["--mode", "full"])
        .arg(&repo)
        .output()
        .expect("run without --base");
    let no_base_text = combined_output(&no_base);
    assert_eq!(
        no_base.status.code(),
        Some(1),
        "omitting --base must still lint historical baseline migrations; output={no_base_text}"
    );
    assert!(
        no_base_text.contains("0001_legacy_baseline.sql"),
        "expected baseline file in output when --base omitted; output={no_base_text}"
    );

    // 2. Passing --base <base_sha> (and --base=<base_sha>) with unchanged baseline -> exit 0.
    write_file(&repo, "README.md", "non-migration change\n");
    for args in [
        vec!["--mode", "full", "--base", base_sha.as_str()],
        vec!["--mode", "fast", "--base", base_sha.as_str()],
    ] {
        let out = jig_command(&script)
            .args(&args)
            .arg(&repo)
            .output()
            .expect("run with unchanged baseline");
        assert_eq!(
            out.status.code(),
            Some(0),
            "unchanged baseline violations must be ignored under --base ({args:?}); output={}",
            combined_output(&out)
        );
    }
    let eq_arg = format!("--base={base_sha}");
    let eq_out = jig_command(&script)
        .arg(&eq_arg)
        .arg(&repo)
        .output()
        .expect("run with --base=<sha>");
    assert_eq!(
        eq_out.status.code(),
        Some(0),
        "unchanged baseline must pass with --base=<sha>; output={}",
        combined_output(&eq_out)
    );

    // 3. Invalid --base still exits 2.
    let bad_base = jig_command(&script)
        .args(["--base", "deadbeef00000000"])
        .arg(&repo)
        .output()
        .expect("run with invalid --base");
    assert_eq!(bad_base.status.code(), Some(2));

    // 4. Cross-migration index in baseline covers FK in newly added migration -> exit 0.
    //    AND index in one new migration covers FK in another new migration -> exit 0.
    write_file(
        &repo,
        "migrations/0002_add_account_fk.sql",
        "ALTER TABLE accounts ADD CONSTRAINT fk_accounts_org FOREIGN KEY (org_id) REFERENCES orgs(id);\n\
         CREATE TABLE sessions (id BIGSERIAL PRIMARY KEY, user_id BIGINT NOT NULL REFERENCES users(id), created_at TIMESTAMPTZ NOT NULL);\n",
    );
    write_file(
        &repo,
        "migrations/0003_index_sessions.sql",
        "CREATE INDEX idx_sessions_user_id ON sessions (user_id);\n",
    );
    let cross_idx_out = jig_command(&script)
        .args(["--mode", "full", "--base", &base_sha])
        .arg(&repo)
        .output()
        .expect("run cross-migration index check");
    assert_eq!(
        cross_idx_out.status.code(),
        Some(0),
        "cross-migration indexes (from baseline and from new migrations) must satisfy new FKs under --base; output={}",
        combined_output(&cross_idx_out)
    );
    let _post_clean_sha = git_commit_all(&repo, "add clean scoped migrations");

    // 5. Untracked new migration with violation -> exit 1 naming ONLY the new file.
    let untracked_bad = repo.join("migrations/0004_untracked_bad.sql");
    write_file(
        &repo,
        "migrations/0004_untracked_bad.sql",
        "CREATE TABLE audit_events (id BIGSERIAL PRIMARY KEY, seen_at TIMESTAMP NOT NULL);\n",
    );
    let out = jig_command(&script)
        .args(["--mode", "full", "--base", &base_sha])
        .arg(&repo)
        .output()
        .expect("run untracked bad migration");
    let text = combined_output(&out);
    assert_eq!(
        out.status.code(),
        Some(1),
        "untracked migration with bare TIMESTAMP must exit 1 under --base; output={text}"
    );
    assert!(
        text.contains("0004_untracked_bad.sql"),
        "output must name untracked violating migration; output={text}"
    );
    assert!(
        !text.contains("0001_legacy_baseline.sql"),
        "output must NOT report unchanged baseline violations; output={text}"
    );
    fs::remove_file(&untracked_bad).expect("remove untracked bad");

    // 6. Duplicate numeric prefix colliding with unchanged baseline migration -> exit 1,
    //    BOTH when the new filename sorts BEFORE baseline (`0001_aaa_collision.sql`)
    //    and AFTER baseline (`0001_zzz_collision.sql`).
    for colliding_name in ["0001_aaa_collision.sql", "0001_zzz_collision.sql"] {
        let colliding_path = repo.join("migrations").join(colliding_name);
        write_file(
            &repo,
            &format!("migrations/{colliding_name}"),
            "CREATE TABLE extra_ok (id BIGSERIAL PRIMARY KEY, created_at TIMESTAMPTZ NOT NULL);\n",
        );
        let out = jig_command(&script)
            .args(["--mode", "full", "--base", &base_sha])
            .arg(&repo)
            .output()
            .expect("run duplicate prefix collision");
        let text = combined_output(&out);
        assert_eq!(
            out.status.code(),
            Some(1),
            "new migration {colliding_name} colliding with baseline numeric prefix 0001 must exit 1 under --base; output={text}"
        );
        assert!(
            text.contains(colliding_name) && text.to_ascii_lowercase().contains("duplicate"),
            "duplicate prefix diagnostic must mention {colliding_name} and 'duplicate'; output={text}"
        );
        fs::remove_file(&colliding_path).expect("remove colliding migration");
    }

    // 7. Tracked new migration with violation -> exit 1 naming the tracked file, not baseline.
    write_file(
        &repo,
        "migrations/0004_tracked_bad.sql",
        "DROP TABLE old_cache;\n",
    );
    let _bad_sha = git_commit_all(&repo, "add tracked violating migration");
    let out = jig_command(&script)
        .args(["--mode", "full", "--base", &base_sha])
        .arg(&repo)
        .output()
        .expect("run tracked bad migration");
    let text = combined_output(&out);
    assert_eq!(
        out.status.code(),
        Some(1),
        "tracked migration added since --base with unguarded DROP must exit 1; output={text}"
    );
    assert!(
        text.contains("0004_tracked_bad.sql"),
        "output must name tracked violating migration; output={text}"
    );
    assert!(
        !text.contains("0001_legacy_baseline.sql"),
        "output must NOT report unchanged baseline violations; output={text}"
    );

    // 8. Modifying an existing baseline migration since --base brings it into scope -> exit 1.
    let mod_repo = tmp.path().join("mig-modified-baseline");
    fs::create_dir_all(&mod_repo).expect("mkdir mig-modified-baseline");
    init_git_repo(&mod_repo);
    write_file(
        &mod_repo,
        "migrations/0001_baseline.sql",
        "CREATE TABLE t (id BIGSERIAL PRIMARY KEY, created_at TIMESTAMP NOT NULL);\n",
    );
    let mod_base = git_commit_all(&mod_repo, "baseline");
    // Unchanged -> exit 0.
    let unchanged = jig_command(&script)
        .args(["--mode", "full", "--base", &mod_base])
        .arg(&mod_repo)
        .output()
        .expect("run mod_repo unchanged");
    assert_eq!(unchanged.status.code(), Some(0));
    // Working-tree modification -> exit 1 naming 0001_baseline.sql.
    write_file(
        &mod_repo,
        "migrations/0001_baseline.sql",
        "CREATE TABLE t (id BIGSERIAL PRIMARY KEY, created_at TIMESTAMP NOT NULL, updated_at TIMESTAMP);\n",
    );
    let modified = jig_command(&script)
        .args(["--mode", "full", "--base", &mod_base])
        .arg(&mod_repo)
        .output()
        .expect("run mod_repo modified");
    let modified_text = combined_output(&modified);
    assert_eq!(
        modified.status.code(),
        Some(1),
        "modified baseline migration must be linted under --base; output={modified_text}"
    );
    assert!(
        modified_text.contains("0001_baseline.sql"),
        "output must name modified baseline migration; output={modified_text}"
    );

    // 9. Pre-existing historical duplicate prefix in unchanged baseline does NOT fail when
    //    only a clean new migration is added since --base -> exit 0.
    let hist_dup_repo = tmp.path().join("mig-hist-dup");
    fs::create_dir_all(&hist_dup_repo).expect("mkdir mig-hist-dup");
    init_git_repo(&hist_dup_repo);
    write_file(
        &hist_dup_repo,
        "migrations/0001_hist_a.sql",
        "CREATE TABLE a (id BIGSERIAL PRIMARY KEY, created_at TIMESTAMPTZ NOT NULL);\n",
    );
    write_file(
        &hist_dup_repo,
        "migrations/0001_hist_b.sql",
        "CREATE TABLE b (id BIGSERIAL PRIMARY KEY, created_at TIMESTAMPTZ NOT NULL);\n",
    );
    let hist_base = git_commit_all(&hist_dup_repo, "historical duplicate prefix baseline");
    write_file(
        &hist_dup_repo,
        "migrations/0002_clean_new.sql",
        "CREATE TABLE c (id BIGSERIAL PRIMARY KEY, created_at TIMESTAMPTZ NOT NULL);\n",
    );
    let hist_out = jig_command(&script)
        .args(["--mode", "full", "--base", &hist_base])
        .arg(&hist_dup_repo)
        .output()
        .expect("run hist_dup_repo");
    assert_eq!(
        hist_out.status.code(),
        Some(0),
        "unchanged historical duplicate prefix in baseline must not fail clean new migration under --base; output={}",
        combined_output(&hist_out)
    );

    // 10. Monorepo subdirectory target (`R/app` with `R/app/migrations/`):
    //     `git -C R/app diff --name-only <base> -- migrations/` reports repo-root-relative
    //     `app/migrations/...` whereas `git -C R/app ls-files --others` reports `migrations/...`.
    //     Both tracked and untracked changes under `R/app/migrations/` must be linted while
    //     unchanged baseline violations in `R/app/migrations/` remain ignored.
    let mono_repo = tmp.path().join("mig-monorepo");
    let mono_app = mono_repo.join("app");
    fs::create_dir_all(&mono_app).expect("mkdir mig-monorepo/app");
    init_git_repo(&mono_repo);
    write_file(
        &mono_repo,
        "app/migrations/0001_sub_baseline.sql",
        "CREATE TABLE sub_users (id BIGSERIAL PRIMARY KEY, created_at TIMESTAMP NOT NULL);\n",
    );
    let mono_base = git_commit_all(&mono_repo, "monorepo subdirectory baseline");

    let mono_unchanged = jig_command(&script)
        .args(["--mode", "full", "--base", &mono_base])
        .arg(&mono_app)
        .output()
        .expect("run monorepo unchanged");
    assert_eq!(
        mono_unchanged.status.code(),
        Some(0),
        "unchanged baseline violation in subdirectory target R/app must be ignored under --base; output={}",
        combined_output(&mono_unchanged)
    );

    write_file(
        &mono_repo,
        "app/migrations/0002_sub_tracked_drop.sql",
        "DROP TABLE legacy_sub_tmp;\n",
    );
    let _mono_tracked = git_commit_all(&mono_repo, "add tracked bad migration in app/");

    let mono_tracked_out = jig_command(&script)
        .args(["--mode", "full", "--base", &mono_base])
        .arg(&mono_app)
        .output()
        .expect("run monorepo tracked bad");
    let mono_tracked_text = combined_output(&mono_tracked_out);
    assert_eq!(
        mono_tracked_out.status.code(),
        Some(1),
        "tracked bad migration in subdirectory target R/app must exit 1 under --base; output={mono_tracked_text}"
    );
    assert!(
        mono_tracked_text.contains("0002_sub_tracked_drop.sql"),
        "output must name tracked subdirectory migration 0002_sub_tracked_drop.sql; output={mono_tracked_text}"
    );
    assert!(
        !mono_tracked_text.contains("0001_sub_baseline.sql"),
        "output must NOT report unchanged baseline violation in R/app; output={mono_tracked_text}"
    );

    write_file(
        &mono_repo,
        "app/migrations/0003_sub_untracked_ts.sql",
        "CREATE TABLE sub_events (id BIGSERIAL PRIMARY KEY, seen_at TIMESTAMP NOT NULL);\n",
    );
    let mono_both_out = jig_command(&script)
        .args(["--mode", "full", "--base", &mono_base])
        .arg(&mono_app)
        .output()
        .expect("run monorepo tracked+untracked bad");
    let mono_both_text = combined_output(&mono_both_out);
    assert_eq!(
        mono_both_out.status.code(),
        Some(1),
        "tracked + untracked bad migrations in subdirectory target R/app must exit 1; output={mono_both_text}"
    );
    assert!(
        mono_both_text.contains("0002_sub_tracked_drop.sql")
            && mono_both_text.contains("0003_sub_untracked_ts.sql"),
        "output must name both tracked and untracked subdirectory migrations; output={mono_both_text}"
    );
    assert!(
        !mono_both_text.contains("0001_sub_baseline.sql"),
        "output must NOT report unchanged baseline violation in R/app; output={mono_both_text}"
    );
}
