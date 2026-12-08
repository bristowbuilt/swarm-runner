//! PDD Layer 1 proof suite for T1 (`campaign-t1-review-fix-a-3-10-11-12-18-co`), Proof Tier: `Stateful`.
//! - `INV-WP1`: Antigravity T3 `win32-*` platform mapping, `agy.exe`/`agy` lookup, and
//!   not-found diagnostics naming `PATH` and managed location (never repeating `auth`).
//! - `INV-WP2`: `load_repos_file` (via `SwarmHub::open`) strips both `\\?\<drive>:\` -> `<drive>:\`
//!   and `\\?\UNC\server\share` -> `\\server\share`, skips load-time `canonicalize`,
//!   preserves `id`s, persists atomically, and never fails Hub startup when migration save fails.
//! - `INV-WP3`: Jig pre-spawn check normalizes verbatim drive/UNC roots and reports missing target
//!   roots as `CodeFailure`; `from_jig_launch_error` maps `NotFound` -> `MissingTool` and other
//!   launch errors -> `CodeFailure`; jig exit codes classify `0 -> Pass`, `2 -> MissingTool`, else `CodeFailure`.
//! - `INV-WP4` (`#[cfg(windows)]`): Native Windows canonicalize, repo migration (drive + UNC),
//!   `agy.exe` lookup, and live jig execution with a `\\?\<drive>:\...` target path.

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
    discover_antigravity_acp_command_in, format_antigravity_not_found_detail,
    t3_antigravity_platform_dir,
};
use swarm_runner::adapters::hub::{RegisteredRepo, SwarmHub};
use swarm_runner::adapters::jigs::{
    CheckStatus, CheckSuiteReport, JigStepReport, run_check_suite_with_mode,
};
use swarm_runner::adapters::packs_loader::PacksLoader;
use swarm_runner::core::check_mode::CheckMode;

/// Join a `/`-separated relative path one component at a time, so Windows gets `\` separators.
fn join_rel(base: &Path, rel: &str) -> PathBuf {
    rel.split('/').fold(base.to_path_buf(), |p, c| p.join(c))
}

fn drive_rel_strategy() -> impl Strategy<Value = (char, String)> {
    let drive = prop::sample::select(vec!['C', 'D', 'E', 'Z', 'c', 'd']);
    let rel = prop::collection::vec("[A-Za-z0-9._-]{1,12}", 1..5).prop_map(|v| v.join("\\"));
    (drive, rel)
}

fn unc_strategy() -> impl Strategy<Value = (String, String, String)> {
    let seg = "[A-Za-z][A-Za-z0-9._-]{1,10}";
    let rel = prop::collection::vec("[A-Za-z0-9._-]{1,12}", 1..4).prop_map(|v| v.join("\\"));
    (seg, seg, rel)
}

fn seeded_config(seed: u64) -> ProptestConfig {
    ProptestConfig {
        cases: 64,
        rng_seed: RngSeed::Fixed(seed),
        failure_persistence: None,
        ..ProptestConfig::default()
    }
}

fn seed_t3_antigravity(home: &Path, platform: &str, release_id: &str, bin: &str) -> PathBuf {
    let base = join_rel(home, ".t3/tools/antigravity-acp").join(platform);
    let ver = base.join("versions").join(release_id);
    fs::create_dir_all(&ver).expect("mkdir t3 version");
    let active = format!(r#"{{"releaseId":"{release_id}"}}"#);
    fs::write(base.join("active.json"), active).expect("write active.json");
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

fn write_repos_json(path: &Path, repos: &[RegisteredRepo]) {
    fs::write(path, serde_json::to_string_pretty(repos).expect("json")).expect("write repos.json");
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
            let wo = match os.as_str() {
                "windows" => "win32",
                "macos" => "darwin",
                o => o,
            };
            let wa = match arch.as_str() {
                "x86_64" => "x64",
                "aarch64" => "arm64",
                o => o,
            };
            prop_assert_eq!(&mapped, &format!("{wo}-{wa}"));
            prop_assert!(os != "windows" || mapped.starts_with("win32-"));
            prop_assert!(os != "macos" || mapped.starts_with("darwin-"));
            Ok(())
        })
        .expect("t3_antigravity_platform_dir proptest failed");
}

#[test]
fn inv_wp1_not_found_detail_names_searched_location() {
    let home = PathBuf::from("/fake/home/alice");
    let managed = join_rel(&home, ".t3/tools/antigravity-acp/win32-x64");
    let managed_s = managed.display().to_string();
    let detail = format_antigravity_not_found_detail(Some(&home), "windows", "x86_64");
    assert!(detail.contains("PATH"), "must mention PATH: {detail}");
    assert!(
        detail.contains(&managed_s),
        "missing '{managed_s}': {detail}"
    );
    assert!(!detail.contains("windows-x64"), "{detail}");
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
    let (home, profile) = (tmp.path().join("home"), tmp.path().join("profile"));

    seed_t3_antigravity(&home, "windows-x64", "rev-wrong", "agy.exe");
    let wrong = discover_antigravity_acp_command_in(&home, &profile, "windows", "x86_64");
    assert_eq!(wrong, None);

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

    for (plat, rev, bin, os, arch) in [
        ("win32-arm64", "arm-hash", "agy", "windows", "aarch64"),
        ("darwin-arm64", "mac-1", "antigravity", "macos", "aarch64"),
        ("linux-x64", "lin-1", "antigravity", "linux", "x86_64"),
    ] {
        let bin_path = seed_t3_antigravity(&home, plat, rev, bin);
        let found = discover_antigravity_acp_command_in(&home, &profile, os, arch).expect("found");
        assert_eq!(found[0], bin_path.to_string_lossy());
    }

    let active = join_rel(&home, ".t3/tools/antigravity-acp/win32-x64/active.json");
    fs::write(&active, "{bad-json").expect("corrupt active.json");
    let bad = discover_antigravity_acp_command_in(&home, &profile, "windows", "x86_64");
    assert_eq!(bad, None);
}

// INV-WP2: Verbatim Drive + UNC Normalization, Non-Fatal Save & No Load-Time Canonicalize (#18)

fn open_hub_repos(hub_home: &Path, ids: &[&str]) -> Vec<RegisteredRepo> {
    let hub = SwarmHub::open(hub_home.to_path_buf(), Arc::new(MultiDriverExecutor::new()))
        .expect("SwarmHub::open");
    ids.iter()
        .map(|id| hub.get_repo(id).expect("get_repo"))
        .collect()
}

#[test]
fn inv_wp2_load_repos_file_strips_drive_and_unc_verbatim_prefixes_proptest() {
    let tmp = TempDir::new().expect("tempdir");
    let repos_path = tmp.path().join("repos.json");
    let empty_hub = SwarmHub::open(
        tmp.path().to_path_buf(),
        Arc::new(MultiDriverExecutor::new()),
    )
    .expect("missing repos.json ok");
    assert!(empty_hub.list_repos().expect("list_repos").is_empty());

    let seeded = vec![
        sample_repo("legacy-win-id-1234", "app", r"\\?\C:\Users\me\repo"),
        sample_repo("unc-id-5678", "share", r"\\?\UNC\server\share\repo"),
        sample_repo("unix-id-9012", "mac-app", "/Users/me/repo"),
    ];
    write_repos_json(&repos_path, &seeded);

    let expected = vec![
        sample_repo("legacy-win-id-1234", "app", r"C:\Users\me\repo"),
        sample_repo("unc-id-5678", "share", r"\\server\share\repo"),
        sample_repo("unix-id-9012", "mac-app", "/Users/me/repo"),
    ];
    let got = open_hub_repos(
        tmp.path(),
        &["legacy-win-id-1234", "unc-id-5678", "unix-id-9012"],
    );
    assert_eq!(got, expected);

    let disk_raw = fs::read_to_string(&repos_path).expect("read migrated repos.json");
    assert!(!disk_raw.contains(r"\\?\C:") && !disk_raw.contains(r"\\?\UNC\"));
    let disk_parsed: Vec<RegisteredRepo> = serde_json::from_str(&disk_raw).expect("parse disk");
    assert_eq!(disk_parsed, expected);
    let mut files: Vec<String> = fs::read_dir(tmp.path())
        .expect("readdir")
        .flatten()
        .filter_map(|e| e.file_name().into_string().ok())
        .collect();
    files.sort();
    assert_eq!(files, vec!["repos.json".to_owned(), "user.md".to_owned()]);

    let mut runner = proptest::test_runner::TestRunner::new(seeded_config(0x2026_0018));
    runner
        .run(
            &(drive_rel_strategy(), unc_strategy()),
            |((drive, rel), (srv, share, unc_rel))| {
                let p_tmp = TempDir::new().expect("prop tempdir");
                let p_file = p_tmp.path().join("repos.json");
                let verbatim_drive = format!(r"\\?\{drive}:\{rel}");
                let plain_drive = format!(r"{drive}:\{rel}");
                let verbatim_unc = format!(r"\\?\UNC\{srv}\{share}\{unc_rel}");
                let plain_unc = format!(r"\\{srv}\{share}\{unc_rel}");
                let unix = format!("/{}", rel.replace('\\', "/"));

                let items = vec![
                    sample_repo("id-d", "d", &verbatim_drive),
                    sample_repo("id-u", "u", &verbatim_unc),
                    sample_repo("id-x", "x", &unix),
                ];
                write_repos_json(&p_file, &items);
                let ids = ["id-d", "id-u", "id-x"];
                let first = open_hub_repos(p_tmp.path(), &ids);
                prop_assert_eq!(&first[0].path, &plain_drive);
                prop_assert_eq!(&first[1].path, &plain_unc);
                prop_assert_eq!(&first[2].path, &unix);
                prop_assert_eq!(open_hub_repos(p_tmp.path(), &ids), first);
                Ok(())
            },
        )
        .expect("load_repos_file verbatim/UNC proptest failed");
}

#[cfg(unix)]
#[test]
fn inv_wp2_load_repos_file_skips_canonicalize_and_survives_readonly_save_failure() {
    use std::os::unix::fs::{PermissionsExt, symlink};

    let tmp = TempDir::new().expect("tempdir");

    // 1. Load-time canonicalize must be dropped: symlink path stays as stored.
    let (real_repo, link_repo) = (tmp.path().join("real_repo"), tmp.path().join("link_repo"));
    fs::create_dir_all(&real_repo).expect("mkdir real_repo");
    symlink(&real_repo, &link_repo).expect("symlink repo");
    let sym_home = tmp.path().join("sym_hub");
    fs::create_dir_all(&sym_home).expect("mkdir sym_hub");
    let sym_json = sym_home.join("repos.json");
    let link_str = link_repo.to_string_lossy().into_owned();
    write_repos_json(&sym_json, &[sample_repo("sym-1", "sym", &link_str)]);
    let sym_hub = SwarmHub::open(sym_home, Arc::new(MultiDriverExecutor::new())).expect("sym hub");
    assert_eq!(
        sym_hub.get_repo("sym-1").expect("sym-1").path,
        link_str,
        "must not canonicalize at load"
    );

    // 2. Non-fatal migration save: read-only Hub dir must still return cleaned repos.
    let ro_dir = tmp.path().join("readonly_hub");
    fs::create_dir_all(&ro_dir).expect("mkdir ro_dir");
    fs::write(ro_dir.join("user.md"), "# user\n").expect("seed user.md");
    let ro_repos = ro_dir.join("repos.json");
    write_repos_json(
        &ro_repos,
        &[
            sample_repo("ro-win", "win", r"\\?\C:\Users\me\repo"),
            sample_repo("ro-unc", "unc", r"\\?\UNC\server\share\repo"),
        ],
    );
    fs::set_permissions(&ro_dir, fs::Permissions::from_mode(0o555)).expect("chmod 0555");
    let can_write = fs::write(ro_dir.join(".probe"), b"x").is_ok();
    let hub_res = SwarmHub::open(ro_dir.clone(), Arc::new(MultiDriverExecutor::new()));
    fs::set_permissions(&ro_dir, fs::Permissions::from_mode(0o755)).expect("restore 0755");

    if !can_write {
        let hub = hub_res.expect("SwarmHub::open must not fail on migration save error");
        assert_eq!(
            hub.get_repo("ro-win").expect("ro-win").path,
            r"C:\Users\me\repo"
        );
        assert_eq!(
            hub.get_repo("ro-unc").expect("ro-unc").path,
            r"\\server\share\repo"
        );
    }
}

// INV-WP3: Jig Target Root Normalization, Launch Faults & Reverted Exit Classification (#18)

#[test]
fn inv_wp3_launch_error_normalizes_drive_and_unc_roots_and_surfaces_faults() {
    let tmp = TempDir::new().expect("tempdir");
    let chk = |dir: &Path, kind, detail, want, needle: &str| {
        let rep = JigStepReport::from_jig_launch_error("jig:ts".to_owned(), dir, kind, detail);
        assert_eq!(rep.status, want, "{rep:?}");
        assert!(rep.output.contains(needle), "{rep:?}");
        if want == CheckStatus::MissingTool {
            assert_eq!(rep.exit_code, 2);
        }
        rep
    };
    let (cf, mt, nf) = (
        CheckStatus::CodeFailure,
        CheckStatus::MissingTool,
        ErrorKind::NotFound,
    );
    chk(
        tmp.path(),
        ErrorKind::PermissionDenied,
        "denied",
        cf,
        "denied",
    );
    chk(tmp.path(), nf, "sh not found", mt, "sh not found");

    let drive = Path::new(r"\\?\C:\nonexistent-swarm-test\repo");
    let drep = run_fast_jig(drive, "typescript", Vec::new());
    assert_eq!(drep.status, cf, "{drep:?}");
    let dstep = drep.jig_steps.first().expect("drive jig step");
    assert!(
        dstep.output.contains(r"C:\nonexistent-swarm-test\repo") && !dstep.output.contains(r"\\?\"),
        "{dstep:?}"
    );

    #[cfg(unix)]
    {
        let unc = Path::new(r"\\?\UNC\nonexistent-server\share\repo");
        let urep = run_fast_jig(unc, "typescript", Vec::new());
        assert_eq!(urep.status, cf, "{urep:?}");
        let ustep = urep.jig_steps.first().expect("unc jig step");
        assert!(
            ustep.output.contains(r"\\nonexistent-server\share\repo")
                && !ustep.output.contains(r"\\?\UNC\"),
            "{ustep:?}"
        );
    }
}

#[test]
fn inv_wp3_run_check_suite_exit_classification_and_pre_spawn_bad_root() {
    let tmp = TempDir::new().expect("tempdir");
    let extra_jigs = tmp.path().join("extra_jigs");
    let valid_repo = tmp.path().join("valid_repo");
    fs::create_dir_all(&valid_repo).expect("mkdir valid_repo");
    let missing_repo = tmp.path().join("mangled_missing_repo");

    // 1. Pre-spawn missing target root check fails loudly as CodeFailure, never MissingTool.
    let report = run_fast_jig(&missing_repo, "typescript", Vec::new());
    assert_eq!(report.status, CheckStatus::CodeFailure, "{report:?}");
    let missing_s = missing_repo.display().to_string();
    let has_missing = report
        .jig_steps
        .iter()
        .any(|s| s.status == CheckStatus::CodeFailure && s.output.contains(&missing_s));
    assert!(has_missing);

    // 2. Reverted exit classification: 0 -> Pass, 2 -> MissingTool (any output), else -> CodeFailure.
    write_custom_jig(&extra_jigs, "okjig", "#!/bin/sh\necho ok\nexit 0\n");
    write_custom_jig(&extra_jigs, "fail1", "#!/bin/sh\necho lint\nexit 1\n");
    write_custom_jig(
        &extra_jigs,
        "exit2plain",
        "#!/bin/sh\necho 'usage: check <dir>'\nexit 2\n",
    );
    write_custom_jig(&extra_jigs, "fail3", "#!/bin/sh\necho err\nexit 3\n");

    let run = |name| run_fast_jig(&valid_repo, name, vec![extra_jigs.clone()]).status;
    assert_eq!(run("okjig"), CheckStatus::Pass);
    assert_eq!(run("fail1"), CheckStatus::CodeFailure);
    assert_eq!(run("exit2plain"), CheckStatus::MissingTool);
    assert_eq!(run("fail3"), CheckStatus::CodeFailure);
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
    write_repos_json(
        &repos_json,
        &[
            sample_repo("legacy-win-id-ci", "win_repo", &verbatim_repo),
            sample_repo("legacy-unc-id-ci", "win_unc", r"\\?\UNC\server\share\repo"),
        ],
    );

    let hub = SwarmHub::open(hub_home, Arc::new(MultiDriverExecutor::new())).expect("open hub");
    assert_eq!(
        hub.get_repo("legacy-win-id-ci").expect("win").path,
        canonical_str
    );
    assert_eq!(
        hub.register_repo(&repo_dir).expect("register").id,
        "legacy-win-id-ci"
    );
    assert_eq!(
        hub.get_repo("legacy-unc-id-ci").expect("unc").path,
        r"\\server\share\repo"
    );

    let (os, arch) = (std::env::consts::OS, std::env::consts::ARCH);
    let plat = t3_antigravity_platform_dir(os, arch);
    assert!(plat.starts_with("win32-"));
    let (fake_home, profile) = (tmp.path().join("fake_home"), tmp.path().join("agy_profile"));
    let agy_exe = seed_t3_antigravity(&fake_home, &plat, "win-ci-rev", "agy.exe");
    let found = discover_antigravity_acp_command_in(&fake_home, &profile, os, arch).expect("found");
    assert_eq!(found[0], agy_exe.to_string_lossy());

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
