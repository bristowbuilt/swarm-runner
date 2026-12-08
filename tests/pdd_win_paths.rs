//! PDD Layer 1 proof suite for T2 (#12 + #18), Proof Tier: `Stateful`.
//! - `INV-WP1`: Antigravity T3 `win32-*` platform mapping, search paths, `agy.exe`/`agy` lookup,
//!   and not-found diagnostics naming searched locations (never repeating `auth`).
//! - `INV-WP2`: `RegisteredRepo` legacy `\\?\<drive>:\` normalization, preserved `id`s, atomic
//!   persistence, and `SwarmHub::open` self-healing startup.
//! - `INV-WP3`: Jig target root normalization and loud `CodeFailure` reporting for bad/mangled
//!   target roots or harness faults (never silently `MissingTool`).
//! - `INV-WP4` (`#[cfg(windows)]`): Native Windows canonicalize, repo migration, `agy.exe` lookup,
//!   and live jig execution with a `\\?\<drive>:\...` target path.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::too_many_lines,
    reason = "PDD proof suite assertions use expect/unwrap/panic for explicit counterexample diagnostics"
)]

use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use proptest::prelude::*;
use proptest::test_runner::RngSeed;
use tempfile::TempDir;

use swarm_runner::adapters::config::ProjectConfig;
use swarm_runner::adapters::drivers::MultiDriverExecutor;
use swarm_runner::adapters::drivers::acp::{
    antigravity_search_paths, discover_antigravity_acp_command_in,
    format_antigravity_not_found_detail, t3_antigravity_platform_dir,
};
use swarm_runner::adapters::hub::{RegisteredRepo, SwarmHub};
use swarm_runner::adapters::jigs::{
    CheckStatus, CheckSuiteReport, JigStepReport, run_check_suite_with_mode,
};
use swarm_runner::adapters::packs_loader::PacksLoader;
use swarm_runner::core::check_mode::CheckMode;

fn drive_rel_strategy() -> impl Strategy<Value = (char, String)> {
    let drive = prop::sample::select(vec!['C', 'D', 'E', 'Z', 'c', 'd']);
    let rel = prop::collection::vec("[A-Za-z0-9._-]{1,12}", 1..5).prop_map(|v| v.join("\\"));
    (drive, rel)
}

fn seeded_config(seed: u64) -> ProptestConfig {
    ProptestConfig {
        cases: 64,
        rng_seed: RngSeed::Fixed(seed),
        ..ProptestConfig::default()
    }
}

fn path_contains_segments(path: &Path, expected: &[&str]) -> bool {
    let segs: Vec<String> = path
        .components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect();
    segs.windows(expected.len())
        .any(|win| win.iter().zip(expected).all(|(a, b)| a == b))
}

fn seed_t3_antigravity(home: &Path, platform: &str, release_id: &str, bin: &str) -> PathBuf {
    let base = home.join(".t3/tools/antigravity-acp").join(platform);
    let ver = base.join("versions").join(release_id);
    fs::create_dir_all(&ver).expect("mkdir t3 version");
    let json = format!(r#"{{"releaseId":"{release_id}"}}"#);
    fs::write(base.join("active.json"), json).expect("write active.json");
    let path = ver.join(bin);
    fs::write(&path, "MZ").expect("write antigravity bin");
    path
}

fn write_custom_jig(extra_root: &Path, jig_name: &str, body: &str) {
    let dir = extra_root.join(jig_name);
    fs::create_dir_all(&dir).expect("mkdir custom jig");
    let script = dir.join("check");
    fs::write(&script, body).expect("write jig script");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).expect("chmod jig");
    }
}

fn run_fast_jig(target: &Path, jig: &str, extra_dirs: Vec<PathBuf>) -> CheckSuiteReport {
    let mut cfg = ProjectConfig::default();
    cfg.project.jigs = vec![jig.to_owned()];
    cfg.oracle.extra_jig_dirs = extra_dirs;
    let packs = PacksLoader::default_from_env_or_cwd();
    run_check_suite_with_mode(target, &cfg, &packs, None, &[], true, CheckMode::Fast)
}

fn sample_repo(id: &str, name: &str, path: &str) -> RegisteredRepo {
    RegisteredRepo {
        id: id.to_owned(),
        name: name.to_owned(),
        path: path.to_owned(),
        added_at_utc: "2026-12-01T00:00:00Z".to_owned(),
    }
}

// INV-WP1: Antigravity T3 Platform Mapping, Discovery & Diagnostics (#12)

#[test]
fn inv_wp1_t3_platform_dir_concrete_and_proptest() {
    for (os, arch, want) in [
        ("windows", "x86_64", "win32-x64"),
        ("windows", "aarch64", "win32-arm64"),
        ("macos", "aarch64", "darwin-arm64"),
        ("macos", "x86_64", "darwin-x64"),
        ("linux", "x86_64", "linux-x64"),
        ("linux", "aarch64", "linux-arm64"),
    ] {
        assert_eq!(t3_antigravity_platform_dir(os, arch), want);
    }

    let os_s = prop_oneof![
        Just("windows".to_owned()),
        Just("macos".to_owned()),
        Just("linux".to_owned()),
        "[a-z]{3,10}"
    ];
    let arch_s = prop_oneof![
        Just("x86_64".to_owned()),
        Just("aarch64".to_owned()),
        "[a-z0-9_]{2,10}"
    ];
    proptest::test_runner::TestRunner::new(seeded_config(0x2026_0012))
        .run(&(os_s, arch_s), |(os, arch)| {
            let mapped = t3_antigravity_platform_dir(&os, &arch);
            let want_os = match os.as_str() {
                "windows" => "win32",
                "macos" => "darwin",
                other => other,
            };
            let want_arch = match arch.as_str() {
                "x86_64" => "x64",
                "aarch64" => "arm64",
                other => other,
            };
            prop_assert_eq!(&mapped, &format!("{want_os}-{want_arch}"));
            prop_assert!(
                os != "windows"
                    || (mapped.starts_with("win32-") && !mapped.starts_with("windows-"))
            );
            prop_assert!(
                os != "macos" || (mapped.starts_with("darwin-") && !mapped.starts_with("macos-"))
            );
            Ok(())
        })
        .expect("t3_antigravity_platform_dir proptest failed");
}

#[test]
fn inv_wp1_search_paths_and_not_found_detail_name_searched_locations() {
    let home = PathBuf::from("/fake/home/alice");
    let paths = antigravity_search_paths(&home, "windows", "x86_64");
    assert!(!paths.is_empty() && paths.iter().all(|p| p.starts_with(&home)));
    let has_win32 = paths
        .iter()
        .any(|p| path_contains_segments(p, &[".t3", "tools", "antigravity-acp", "win32-x64"]));
    assert!(has_win32, "must include win32-x64: {paths:?}");
    assert!(
        paths
            .iter()
            .all(|p| !p.to_string_lossy().contains("windows-x64"))
    );

    let detail = format_antigravity_not_found_detail(Some(&home), "windows", "x86_64");
    assert!(detail.contains("PATH"), "must mention PATH: {detail}");
    for searched in &paths {
        let rendered = searched.display().to_string();
        assert!(detail.contains(&rendered), "missing '{rendered}': {detail}");
    }
    assert!(
        !detail.contains("swarm-runner auth antigravity"),
        "{detail}"
    );

    let no_home = format_antigravity_not_found_detail(None, "windows", "x86_64");
    assert!(no_home.contains("PATH") && !no_home.contains("swarm-runner auth antigravity"));
}

#[test]
fn inv_wp1_discover_antigravity_locates_win32_x64_and_arm64_binaries() {
    let tmp = TempDir::new().expect("tempdir");
    let home = tmp.path().join("home");
    let profile = tmp.path().join("profile");

    // Buggy `windows-x64` directory must NOT match.
    seed_t3_antigravity(&home, "windows-x64", "rev-wrong", "agy.exe");
    assert_eq!(
        discover_antigravity_acp_command_in(&home, &profile, "windows", "x86_64"),
        None
    );

    // Real T3 Code layout: win32-x64/active.json -> versions/<hash>/agy.exe
    let agy_exe = seed_t3_antigravity(&home, "win32-x64", "abc123def", "agy.exe");
    let cmd = discover_antigravity_acp_command_in(&home, &profile, "windows", "x86_64")
        .expect("must discover win32-x64 agy.exe");
    assert_eq!(cmd[0], agy_exe.to_string_lossy());
    assert_eq!(cmd[1], "acp");
    let prof_s = profile.to_string_lossy();
    assert!(cmd.windows(2).any(|w| w == ["--gemini-dir", &prof_s]));
    assert!(
        cmd.windows(2)
            .any(|w| w == ["--app-data-dir", "antigravity-acp"])
    );

    // Windows bare `agy` fallback + macOS/Linux layouts.
    for (plat, rev, bin, os, arch) in [
        ("win32-arm64", "arm-hash", "agy", "windows", "aarch64"),
        ("darwin-arm64", "mac-1", "antigravity", "macos", "aarch64"),
        ("linux-x64", "lin-1", "antigravity", "linux", "x86_64"),
    ] {
        let bin_path = seed_t3_antigravity(&home, plat, rev, bin);
        let found = discover_antigravity_acp_command_in(&home, &profile, os, arch)
            .expect("must discover T3 antigravity binary");
        assert_eq!(found[0], bin_path.to_string_lossy());
    }

    // Malformed active.json cleanly returns None.
    fs::write(
        home.join(".t3/tools/antigravity-acp/win32-x64/active.json"),
        "{bad-json",
    )
    .expect("corrupt active.json");
    assert_eq!(
        discover_antigravity_acp_command_in(&home, &profile, "windows", "x86_64"),
        None
    );
}

// INV-WP2: Legacy Verbatim Repo Path Normalization & Self-Healing (#18)

#[test]
fn inv_wp2_normalize_stored_path_concrete_and_proptest() {
    for (raw, want) in [
        (r"\\?\C:\Users\me\repo", r"C:\Users\me\repo"),
        (r"\\?\UNC\server\share\repo", r"\\?\UNC\server\share\repo"),
        ("/Users/me/repo", "/Users/me/repo"),
    ] {
        assert_eq!(RegisteredRepo::normalize_stored_path(raw), want);
    }

    let mut runner = proptest::test_runner::TestRunner::new(seeded_config(0x2026_0018));
    runner
        .run(&drive_rel_strategy(), |(drive, rel)| {
            let verbatim = format!(r"\\?\{drive}:\{rel}");
            let plain = format!(r"{drive}:\{rel}");
            let norm = RegisteredRepo::normalize_stored_path(&verbatim);
            prop_assert_eq!(&norm, &plain);
            prop_assert_eq!(RegisteredRepo::normalize_stored_path(&norm), norm);
            let unc = format!(r"\\?\UNC\srv\share\{rel}");
            prop_assert_eq!(RegisteredRepo::normalize_stored_path(&unc), unc);
            let unix = format!("/{}", rel.replace('\\', "/"));
            prop_assert_eq!(RegisteredRepo::normalize_stored_path(&unix), unix);
            Ok(())
        })
        .expect("normalize_stored_path proptest failed");
}

#[test]
fn inv_wp2_load_repos_file_migrates_persists_and_preserves_ids() {
    let tmp = TempDir::new().expect("tempdir");
    let repos_path = tmp.path().join("repos.json");

    let empty = RegisteredRepo::load_repos_file(&repos_path).expect("missing file ok");
    assert_eq!(empty, Vec::<RegisteredRepo>::new());

    let seeded = vec![
        sample_repo("legacy-win-id-1234", "app", r"\\?\C:\Users\me\repo"),
        sample_repo("unc-id-5678", "share", r"\\?\UNC\server\share\repo"),
        sample_repo("unix-id-9012", "mac-app", "/Users/me/repo"),
    ];
    fs::write(
        &repos_path,
        serde_json::to_string_pretty(&seeded).expect("json"),
    )
    .expect("write");

    let loaded = RegisteredRepo::load_repos_file(&repos_path).expect("load_repos_file");
    let expected = vec![
        sample_repo("legacy-win-id-1234", "app", r"C:\Users\me\repo"),
        sample_repo("unc-id-5678", "share", r"\\?\UNC\server\share\repo"),
        sample_repo("unix-id-9012", "mac-app", "/Users/me/repo"),
    ];
    assert_eq!(loaded, expected);

    let disk_raw = fs::read_to_string(&repos_path).expect("read migrated repos.json");
    assert!(!disk_raw.contains(r"\\?\C:") && !disk_raw.contains(r"\\\\?\\C:"));
    let disk_parsed: Vec<RegisteredRepo> = serde_json::from_str(&disk_raw).expect("parse disk");
    assert_eq!(disk_parsed, expected);
    let files: Vec<String> = fs::read_dir(tmp.path())
        .expect("readdir")
        .flatten()
        .filter_map(|e| e.file_name().into_string().ok())
        .collect();
    assert_eq!(files, vec!["repos.json".to_owned()]);

    let hub = SwarmHub::open(
        tmp.path().to_path_buf(),
        Arc::new(MultiDriverExecutor::new()),
    )
    .expect("SwarmHub::open");
    let listed: Vec<_> = hub
        .list_repos()
        .expect("list")
        .into_iter()
        .map(|e| e.repo)
        .collect();
    assert_eq!(listed, expected);
}

// INV-WP3: Jig Target Root Normalization & Loud Harness Faults (#18)

#[test]
fn inv_wp3_normalize_jig_target_root_concrete_and_proptest() {
    for (raw, want) in [
        (r"\\?\C:\Users\me\repo", r"C:\Users\me\repo"),
        (r"\\?\UNC\server\share", r"\\?\UNC\server\share"),
        ("/Users/me/repo", "/Users/me/repo"),
    ] {
        assert_eq!(
            JigStepReport::normalize_jig_target_root(Path::new(raw)),
            PathBuf::from(want)
        );
    }

    let mut runner = proptest::test_runner::TestRunner::new(seeded_config(0x2026_1803));
    runner
        .run(&drive_rel_strategy(), |(drive, rel)| {
            let verbatim = PathBuf::from(format!(r"\\?\{drive}:\{rel}"));
            let norm = JigStepReport::normalize_jig_target_root(&verbatim);
            prop_assert_eq!(&norm, &PathBuf::from(format!(r"{drive}:\{rel}")));
            prop_assert_eq!(JigStepReport::normalize_jig_target_root(&norm), norm);
            Ok(())
        })
        .expect("normalize_jig_target_root proptest failed");
}

#[test]
fn inv_wp3_classify_exit_and_launch_error_surface_harness_faults_loudly() {
    let check = |c, m, w| assert_eq!(JigStepReport::classify_jig_exit(c, m), w, "{m}");
    check(0, "", CheckStatus::Pass);
    check(1, "typecheck failed", CheckStatus::CodeFailure);
    for m in [
        "typescript jig: missing required package manager 'npm'",
        "rust jig: missing required tool 'cargo'",
        "python jig: missing required tool 'pytest'",
    ] {
        check(2, m, CheckStatus::MissingTool);
    }
    for m in [
        r"typescript jig: target directory '\?C:Users\me\repo' does not exist",
        "rust jig: target directory '/nonexistent/path' does not exist",
        "typescript jig: --base 'deadbeef' does not resolve",
        "usage: check [--mode fast|full] [--base <sha>] <dir>",
        "typescript jig: invalid --mode 'bogus'",
    ] {
        check(2, m, CheckStatus::CodeFailure);
    }

    let tmp = TempDir::new().expect("tempdir");
    let missing_dir = tmp.path().join("does-not-exist");
    let missing_s = missing_dir.display().to_string();
    let assert_launch = |dir: &Path, kind, detail, want, needle: &str| {
        let rep = JigStepReport::from_jig_launch_error("jig:ts".to_owned(), dir, kind, detail);
        assert_eq!(rep.status, want, "{rep:?}");
        assert!(rep.output.contains(needle), "{rep:?}");
        if want == CheckStatus::MissingTool {
            assert_eq!(rep.exit_code, 2);
        }
    };
    let (cf, mt) = (CheckStatus::CodeFailure, CheckStatus::MissingTool);
    assert_launch(
        &missing_dir,
        ErrorKind::NotFound,
        "No such file",
        cf,
        &missing_s,
    );
    assert_launch(
        tmp.path(),
        ErrorKind::PermissionDenied,
        "denied",
        cf,
        "denied",
    );
    assert_launch(
        tmp.path(),
        ErrorKind::NotFound,
        "sh not found",
        mt,
        "sh not found",
    );
}

#[test]
fn inv_wp3_run_check_suite_reports_bad_root_loudly_not_missing_tool() {
    let tmp = TempDir::new().expect("tempdir");
    let extra_jigs = tmp.path().join("extra_jigs");
    let valid_repo = tmp.path().join("valid_repo");
    fs::create_dir_all(&valid_repo).expect("mkdir valid_repo");
    let missing_repo = tmp.path().join("mangled_missing_repo");

    // 1. Missing/mangled target root fails loudly as CodeFailure, never MissingTool.
    let report = run_fast_jig(&missing_repo, "typescript", Vec::new());
    assert_eq!(report.status, CheckStatus::CodeFailure, "{report:?}");
    let missing_s = missing_repo.display().to_string();
    assert!(
        report
            .jig_steps
            .iter()
            .any(|s| s.status == CheckStatus::CodeFailure && s.output.contains(&missing_s))
    );

    // 2. Jig exiting 2 for mangled target dir -> CodeFailure; genuine missing tool -> MissingTool.
    write_custom_jig(
        &extra_jigs,
        "badroot",
        "#!/bin/sh\necho \"badroot jig: target directory '\\\\?C:Users\\\\me' does not exist\"\nexit 2\n",
    );
    write_custom_jig(
        &extra_jigs,
        "notool",
        "#!/bin/sh\necho \"notool jig: missing required tool 'fake-compiler'\"\nexit 2\n",
    );

    let bad_rep = run_fast_jig(&valid_repo, "badroot", vec![extra_jigs.clone()]);
    assert_eq!(bad_rep.status, CheckStatus::CodeFailure);

    let tool_rep = run_fast_jig(&valid_repo, "notool", vec![extra_jigs]);
    assert_eq!(tool_rep.status, CheckStatus::MissingTool);
}

// INV-WP4: Windows-Native Verification (`windows-latest` CI)

#[cfg(windows)]
#[test]
fn inv_wp4_windows_canonicalize_migration_antigravity_and_jig_root() {
    use swarm_runner::adapters::platform;

    let tmp = TempDir::new().expect("tempdir");
    let repo_dir = tmp.path().join("win_repo");
    fs::create_dir_all(&repo_dir).expect("mkdir win_repo");

    let canonical = platform::canonicalize(&repo_dir).expect("canonicalize");
    let canonical_str = canonical.to_string_lossy().into_owned();
    assert!(!canonical_str.starts_with(r"\\?\"));

    let hub_home = tmp.path().join("hub_home");
    fs::create_dir_all(&hub_home).expect("mkdir hub_home");
    let repos_json = hub_home.join("repos.json");
    let verbatim_repo = format!(r"\\?\{canonical_str}");
    let seeded = [sample_repo("legacy-win-id-ci", "win_repo", &verbatim_repo)];
    let json = serde_json::to_string_pretty(&seeded).expect("json");
    fs::write(&repos_json, json).expect("write");

    let migrated = RegisteredRepo::load_repos_file(&repos_json).expect("load_repos_file");
    assert_eq!(
        migrated,
        [sample_repo("legacy-win-id-ci", "win_repo", &canonical_str)]
    );

    let hub = SwarmHub::open(hub_home, Arc::new(MultiDriverExecutor::new())).expect("open hub");
    let reg = hub.register_repo(&repo_dir).expect("register");
    assert_eq!(reg.id, "legacy-win-id-ci");
    assert_eq!(hub.list_repos().expect("list").len(), 1);

    let (os, arch) = (std::env::consts::OS, std::env::consts::ARCH);
    let plat = t3_antigravity_platform_dir(os, arch);
    assert!(plat.starts_with("win32-"));
    let fake_home = tmp.path().join("fake_home");
    let profile = tmp.path().join("agy_profile");
    let agy_exe = seed_t3_antigravity(&fake_home, &plat, "win-ci-rev", "agy.exe");
    let discovered = discover_antigravity_acp_command_in(&fake_home, &profile, os, arch)
        .expect("Windows Antigravity discovery must find agy.exe");
    assert_eq!(discovered[0], agy_exe.to_string_lossy());

    let extra_jigs = tmp.path().join("win_jigs");
    write_custom_jig(
        &extra_jigs,
        "echo_root",
        "#!/bin/sh\nwhile [ \"$#\" -gt 1 ]; do shift; done\ndir=\"$1\"\necho \"ROOT=$dir\"\n[ -d \"$dir\" ] || exit 2\nexit 0\n",
    );
    let report = run_fast_jig(Path::new(&verbatim_repo), "echo_root", vec![extra_jigs]);
    assert_eq!(report.status, CheckStatus::Pass, "{report:?}");
    let out = &report.jig_steps[0].output;
    assert!(!out.contains(r"\\?\") && !out.contains(r"\?"), "{out}");
}
