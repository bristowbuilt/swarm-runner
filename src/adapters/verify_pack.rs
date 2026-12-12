//! Discovery and isolated lifecycle execution for `.swarm/verify/<pack>/ctl` verification packs.

#[cfg(unix)]
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use std::{env, fs};

use chrono::Utc;
use thiserror::Error;
use uuid::Uuid;

use crate::adapters::config::{CacheConfig, load_or_detect_project_config};
use crate::adapters::git;
use crate::adapters::platform::{self, canonicalize, is_executable_file};
use crate::adapters::worktree_cache;
use crate::core::error::CoreError;
use crate::core::verify_pack::{
    VerificationPackRun, VerifyPackDescriptor, VerifyPackFeatureResult, parse_leaked_processes,
    parse_verify_summary_json, validate_pack_name, validate_verify_target,
};

/// Options for executing a repository-local `.swarm/verify/<pack_name>/ctl` pack.
#[derive(Debug, Clone)]
pub struct VerifyPackRunOptions {
    pub repo_root: PathBuf,
    pub run_dir: PathBuf,
    pub pack_name: String,
    pub target: String,
    pub seed: Option<bool>,
    pub runner: Option<String>,
}

/// Errors returned while validating, preparing, or launching a verification pack.
#[derive(Debug, Error)]
pub enum VerifyPackError {
    #[error("{0}")]
    InvalidInput(#[from] CoreError),
    #[error("verification pack '{0}' not found or non-executable ctl at '{1}'")]
    PackNotFound(String, PathBuf),
    #[error("unsafe verification pack path '{0}': {1}")]
    UnsafePath(PathBuf, &'static str),
    #[error("verification pack step '{0}' failed to spawn: {1}")]
    Spawn(&'static str, std::io::Error),
    #[error("verification pack I/O error: {0}")]
    Io(#[from] std::io::Error),
}

use VerifyPackError as E;

struct TempDir(PathBuf);
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn new_state_dir(repo: &Path) -> Result<TempDir, E> {
    let uid = Uuid::new_v4().simple();
    let dir = env::temp_dir().join(format!("swarm-vpack-{}-{uid}", std::process::id()));
    fs::create_dir_all(&dir)?;
    #[cfg(unix)]
    fs::set_permissions(&dir, std::os::unix::fs::PermissionsExt::from_mode(0o700))?;
    let c = canonicalize(&dir)?;
    if c.starts_with(repo) {
        let _ = fs::remove_dir_all(&c);
        return Err(E::UnsafePath(c, "state dir inside repo"));
    }
    Ok(TempDir(c))
}

/// Discovers valid, symlink-contained verification packs under `<repo_root>/.swarm/verify/`.
pub fn discover_verification_packs(repo_root: &Path) -> Vec<VerifyPackDescriptor> {
    let Ok(repo) = canonicalize(repo_root) else {
        return Vec::new();
    };
    let Ok(root) = canonicalize(repo.join(".swarm/verify")) else {
        return Vec::new();
    };
    let Ok(rd) = fs::read_dir(&root) else {
        return Vec::new();
    };
    if !root.starts_with(&repo) {
        return Vec::new();
    }
    let mut packs = Vec::new();
    for entry in rd.flatten() {
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        if validate_pack_name(&name).is_err() || resolve_pack_ctl(&repo, &name).is_err() {
            continue;
        }
        let Ok(pack) = canonicalize(root.join(&name)) else {
            continue;
        };
        let ok = |p: PathBuf| canonicalize(p).is_ok_and(|c| c.starts_with(&pack) && c.is_file());
        let skill_rel_path =
            ok(pack.join("SKILL.md")).then(|| format!(".swarm/verify/{name}/SKILL.md"));
        let mut features = Vec::new();
        if let Ok(fd) = canonicalize(pack.join("features"))
            && fd.starts_with(&pack)
            && let Ok(frd) = fs::read_dir(&fd)
        {
            for fe in frd.flatten() {
                let p = fe.path();
                let is_md = p.extension().is_some_and(|x| x.eq_ignore_ascii_case("md"));
                if is_md
                    && ok(p)
                    && let Ok(f) = fe.file_name().into_string()
                {
                    features.push(f);
                }
            }
            features.sort();
        }
        packs.push(VerifyPackDescriptor {
            rel_dir: format!(".swarm/verify/{name}"),
            ctl_rel_path: format!(".swarm/verify/{name}/ctl"),
            skill_rel_path,
            features,
            name,
        });
    }
    packs.sort_by(|a, b| a.name.cmp(&b.name));
    packs
}

/// Runs a verification pack through `up -> [seed] -> doctor -> verify -> down` (with unconditional
/// `down` teardown), recording evidence persistence, leaked processes, and git cleanliness.
pub fn run_verification_pack(opts: VerifyPackRunOptions) -> Result<VerificationPackRun, E> {
    validate_pack_name(&opts.pack_name)?;
    let target = validate_verify_target(&opts.target)?;
    let repo = canonicalize(&opts.repo_root)?;
    let project_config = load_or_detect_project_config(&repo).ok();
    let cache_cfg = project_config.as_ref().map(|cfg| &cfg.cache);
    let ctl = resolve_pack_ctl(&repo, &opts.pack_name)?;
    fs::create_dir_all(&opts.run_dir)?;
    let run_dir = canonicalize(&opts.run_dir)?;
    let ev_raw = run_dir.join("evidence").join(&opts.pack_name);
    fs::create_dir_all(&ev_raw)?;
    let ev_dir = canonicalize(&ev_raw)?;
    if !ev_dir.starts_with(&run_dir) {
        return Err(E::UnsafePath(ev_dir, "evidence escapes run_dir"));
    }
    let state = new_state_dir(&repo)?;
    let st = state.0.to_string_lossy().into_owned();
    let ev = ev_dir.to_string_lossy().into_owned();
    let secs = env::var("SWARM_VERIFY_PACK_TIMEOUT_SECS")
        .ok()
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(600u64);
    let lim = (secs > 0).then(|| Duration::from_secs(secs));
    let (mut tags, mut step_failures) = (Vec::new(), Vec::new());
    let mut exec = |n: &'static str, a: &[&str]| -> Result<(bool, String), E> {
        let (ok, tag, out) = run_ctl(&ctl, &repo, cache_cfg, n, a, lim)?;
        tags.push(format!("{n}={tag}"));
        if !ok && let Some(excerpt) = summarize_step_output(&out, 400) {
            step_failures.push(format!("{n}: {excerpt}"));
        }
        Ok((ok, out))
    };
    let up_ok = exec("up", &["up", "--state-dir", &st])?.0;
    let do_seed = opts
        .seed
        .unwrap_or_else(|| ctl_supports_seed(&ctl, &repo, cache_cfg));
    let seed_ok = !do_seed || (up_ok && exec("seed", &["seed", "--state-dir", &st])?.0);
    let doctor_passed = up_ok && seed_ok && exec("doctor", &["doctor", "--state-dir", &st])?.0;
    let _ = fs::remove_file(ev_dir.join("summary.json"));
    let vargs = ["verify", &target, "--state-dir", &st, "--evidence-dir", &ev];
    let verify_ok = doctor_passed && exec("verify", &vargs)?.0;
    // Teardown always runs unconditionally regardless of earlier step failure or timeout.
    let (down_ok, down_out) = exec("down", &["down", "--state-dir", &st])?;
    let leaked_processes = parse_leaked_processes(&down_out)
        .unwrap_or(0)
        .max(alive_pids(&state.0));
    let teardown_clean = down_ok && leaked_processes == 0;
    let ev_ok = ev_dir.is_dir();
    let features = if doctor_passed {
        fs::read_to_string(ev_dir.join("summary.json"))
            .map_or_else(|_| Vec::new(), |r| parse_verify_summary_json(&r))
    } else {
        Vec::new()
    };
    let git_clean = check_git_clean(&repo);
    let passed = up_ok
        && seed_ok
        && doctor_passed
        && verify_ok
        && teardown_clean
        && git_clean
        && ev_ok
        && features.iter().all(|f| f.passed);
    let (f_ok, f_len) = (features.iter().filter(|f| f.passed).count(), features.len());
    let mut summary = format!(
        "pack '{}' target '{target}': {} (features={f_ok}/{f_len}, leaked={leaked_processes}, git_clean={git_clean}, ev_ok={ev_ok})",
        opts.pack_name,
        tags.join(", ")
    );
    if !passed {
        append_failure_detail(&mut summary, &features, &step_failures);
    }
    Ok(VerificationPackRun {
        pack_name: opts.pack_name,
        target,
        head_sha: git::head_sha(&repo).ok(),
        passed,
        doctor_passed,
        teardown_clean,
        git_clean,
        leaked_processes,
        evidence_dir: ev,
        features,
        summary,
        recorded_at_utc: Utc::now().to_rfc3339(),
        runner: opts.runner,
    })
}

fn append_failure_detail(
    summary: &mut String,
    features: &[VerifyPackFeatureResult],
    step_failures: &[String],
) {
    let failed: Vec<String> = features
        .iter()
        .filter(|f| !f.passed)
        .map(|f| {
            if f.detail.is_empty() {
                f.id.clone()
            } else {
                format!("{} ({})", f.id, f.detail)
            }
        })
        .collect();
    if !failed.is_empty() {
        summary.push_str("; failed features: ");
        summary.push_str(&failed.join(", "));
    }
    if !step_failures.is_empty() {
        summary.push_str("; step output: ");
        summary.push_str(&step_failures.join(" | "));
    }
}

fn summarize_step_output(raw: &str, max_chars: usize) -> Option<String> {
    let lines: Vec<&str> = raw
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    if lines.is_empty() {
        return None;
    }
    let joined = lines[lines.len().saturating_sub(6)..].join(" | ");
    Some(if joined.chars().count() <= max_chars {
        joined
    } else {
        format!("{}...", joined.chars().take(max_chars).collect::<String>())
    })
}

fn resolve_pack_ctl(repo: &Path, pack: &str) -> Result<PathBuf, E> {
    let check = |base: &Path, child: PathBuf, reason| {
        let c = canonicalize(&child)
            .ok()
            .ok_or_else(|| E::PackNotFound(pack.to_owned(), child))?;
        if c.starts_with(base) {
            Ok(c)
        } else {
            Err(E::UnsafePath(c, reason))
        }
    };
    let cv = check(repo, repo.join(".swarm/verify"), "verify dir escapes repo")?;
    let cp = check(&cv, cv.join(pack), "pack dir escapes .swarm/verify")?;
    if !cp.is_dir() || cp == cv {
        return Err(E::UnsafePath(cp, "invalid pack dir"));
    }
    let cc = check(&cp, cp.join("ctl"), "ctl escapes pack dir")?;
    if cc.is_file() && is_executable_file(&cc) {
        Ok(cc)
    } else {
        Err(E::PackNotFound(pack.to_owned(), cc))
    }
}

fn ctl_supports_seed(ctl: &Path, repo: &Path, cache: Option<&CacheConfig>) -> bool {
    if let Ok((ok, _, out)) = run_ctl(
        ctl,
        repo,
        cache,
        "help",
        &["help"],
        Some(Duration::from_secs(15)),
    ) {
        let sep = |c: char| !c.is_ascii_alphanumeric() && !matches!(c, '_' | '-');
        if out.split(sep).any(|t| t == "seed") {
            return true;
        }
        if ok && !out.trim().is_empty() {
            return false;
        }
    }
    let hit = |l: &str| {
        !l.starts_with('#')
            && (l.contains("seed)") || l.contains("\"seed\"") || l.contains("'seed'"))
    };
    fs::read_to_string(ctl).is_ok_and(|s| s.lines().map(str::trim).any(hit))
}

fn run_ctl(
    ctl: &Path,
    cwd: &Path,
    cache: Option<&CacheConfig>,
    step: &'static str,
    args: &[&str],
    limit: Option<Duration>,
) -> Result<(bool, String, String), E> {
    let io_dir = new_state_dir(cwd)?;
    let (out_p, err_p) = (io_dir.0.join("stdout.log"), io_dir.0.join("stderr.log"));
    let (out_f, err_f) = (fs::File::create(&out_p)?, fs::File::create(&err_p)?);
    let mut cmd = Command::new(ctl);
    cmd.args(args).current_dir(cwd).stdin(Stdio::null());
    cmd.stdout(Stdio::from(out_f)).stderr(Stdio::from(err_f));
    platform::configure_background_command(&mut cmd);
    worktree_cache::apply_build_cache_env(&mut cmd, cache, cwd);
    #[cfg(unix)]
    if limit.is_some() {
        std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
    }
    let mut child = cmd.spawn().map_err(|e| E::Spawn(step, e))?;
    drop(cmd);
    let dl = limit.map(|d| Instant::now() + d);
    let mut sleep_ms = 1u64;
    let (st, to) = loop {
        if let Some(s) = child.try_wait()? {
            break (Some(s), false);
        }
        if dl.is_some_and(|t| Instant::now() >= t) {
            #[cfg(unix)]
            let _ = Command::new("kill")
                .args(["-s", "KILL", "--", &format!("-{}", child.id())])
                .stderr(Stdio::null())
                .status();
            let _ = child.kill();
            let _ = child.wait();
            break (None, true);
        }
        std::thread::sleep(Duration::from_millis(sleep_ms));
        sleep_ms = (sleep_ms * 2).min(20);
    };
    let ok = !to && st.is_some_and(|s| s.success());
    let tag = if ok {
        "ok".to_owned()
    } else if to {
        "timeout".to_owned()
    } else {
        format!("exit({})", st.and_then(|s| s.code()).unwrap_or(-1))
    };
    let o = fs::read_to_string(&out_p).unwrap_or_default();
    let e = fs::read_to_string(&err_p).unwrap_or_default();
    Ok((ok, tag, format!("{o}\n{e}")))
}

#[cfg(not(unix))]
fn alive_pids(_dir: &Path) -> u32 {
    0
}

#[cfg(unix)]
fn alive_pids(dir: &Path) -> u32 {
    let (mut alive, mut stack) = (BTreeSet::<u32>::new(), vec![dir.to_path_buf()]);
    while let Some(d) = stack.pop() {
        let Ok(rd) = fs::read_dir(d) else { continue };
        for p in rd.flatten().map(|e| e.path()) {
            if p.is_dir() {
                stack.push(p);
                continue;
            }
            if !p.extension().is_some_and(|x| x.eq_ignore_ascii_case("pid")) {
                continue;
            }
            let raw = fs::read_to_string(&p).unwrap_or_default();
            for pid in raw.split_whitespace().filter_map(|t| t.parse::<u32>().ok()) {
                if pid > 1 {
                    let mut c = Command::new("kill");
                    c.args(["-0", &pid.to_string()]);
                    c.stdout(Stdio::null()).stderr(Stdio::null());
                    if c.status().is_ok_and(|s| s.success()) {
                        alive.insert(pid);
                    }
                }
            }
        }
    }
    u32::try_from(alive.len()).unwrap_or(u32::MAX)
}

fn check_git_clean(repo: &Path) -> bool {
    if !git::is_git_repo(repo) {
        return true;
    }
    let mut cmd = platform::background_std_command("git");
    cmd.arg("-C").arg(repo);
    cmd.args(["status", "--porcelain", "--untracked-files=normal"]);
    let Ok(out) = cmd.output() else { return false };
    let ok = |p: &str| {
        let n = p.trim().trim_matches('"').replace('\\', "/");
        matches!(
            n.as_str(),
            ".swarm/runs" | ".swarm/mechanics" | ".swarm/advisor.db"
        ) || n.starts_with(".swarm/runs/")
            || n.starts_with(".swarm/mechanics/")
            || n.starts_with(".swarm/advisor.db-")
    };
    let line_ok = |l: &str| {
        let Some(r) = l.get(3..) else { return false };
        r.split_once(" -> ")
            .map_or_else(|| ok(r), |(a, b)| ok(a) && ok(b))
    };
    let txt = String::from_utf8_lossy(&out.stdout);
    out.status.success() && txt.lines().filter(|l| !l.trim().is_empty()).all(line_ok)
}

#[cfg(all(test, unix))]
#[allow(clippy::unwrap_used, clippy::expect_used, reason = "unit tests")]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};

    #[test]
    fn discovers_packs_rejects_symlinks_and_runs_unconditional_down() {
        let tmp = tempfile::TempDir::new().expect("tmp");
        let (repo, run_dir) = (tmp.path().join("r"), tmp.path().join("run"));
        let (log, flog) = (tmp.path().join("s.log"), tmp.path().join("f.log"));
        let mk = |d: PathBuf, b: &str| {
            fs::create_dir_all(&d).expect("m");
            let ctl = d.join("ctl");
            fs::write(&ctl, b).expect("w");
            fs::set_permissions(ctl, fs::Permissions::from_mode(0o755)).expect("c");
        };
        let (log_s, flog_s) = (log.display(), flog.display());
        let pack = repo.join(".swarm/verify/web");
        mk(
            pack.clone(),
            &format!(
                "#!/bin/sh\necho \"$1\" >> \"{log_s}\"\ncase \"$1\" in\nhelp) echo \"up seed doctor verify down\" ;;\nverify) echo '{{\"features\":[{{\"id\":\"auth\",\"passed\":true}}]}}' > \"$6/summary.json\" ;;\ndown) echo '{{\"lingeringProcesses\":0}}' ;;\nesac\n"
            ),
        );
        fs::create_dir_all(pack.join("features")).expect("m");
        for f in ["features/b.md", "features/a.md", "SKILL.md"] {
            fs::write(pack.join(f), "x").expect("w");
        }
        mk(tmp.path().join("out"), "#!/bin/sh\nexit 0\n");
        symlink(tmp.path().join("out"), repo.join(".swarm/verify/esc")).expect("s");
        let found = discover_verification_packs(&repo);
        assert_eq!((found.len(), found[0].features[0].as_str()), (1, "a.md"));
        let opts = |n: &str, seed| VerifyPackRunOptions {
            repo_root: repo.clone(),
            run_dir: run_dir.clone(),
            pack_name: n.to_owned(),
            target: "all".to_owned(),
            seed,
            runner: Some("qa".to_owned()),
        };
        let esc = run_verification_pack(opts("esc", Some(false)));
        assert!(matches!(esc, Err(E::UnsafePath(..))));
        let res = run_verification_pack(opts("web", None)).expect("web");
        assert!(res.passed && res.doctor_passed && res.teardown_clean && res.git_clean);
        assert_eq!(res.features[0].id, "auth");
        let steps = fs::read_to_string(&log).expect("l");
        assert!(steps.contains("up\nhelp\nseed\ndoctor\nverify\ndown\n"));
        mk(
            repo.join(".swarm/verify/bad"),
            &format!(
                "#!/bin/sh\necho \"$1\" >> \"{flog_s}\"\n[ \"$1\" = \"doctor\" ] && exit 1\n[ \"$1\" = \"down\" ] && echo '{{\"lingeringProcesses\":0}}'\nexit 0\n"
            ),
        );
        let bad = run_verification_pack(opts("bad", Some(false))).expect("bad");
        assert!(!bad.passed && !bad.doctor_passed && bad.teardown_clean);
        assert_eq!(fs::read_to_string(&flog).expect("f"), "up\ndoctor\ndown\n");
    }

    #[test]
    fn failed_doctor_clears_stale_summary_and_bg_daemon_does_not_hang_io() {
        let tmp = tempfile::TempDir::new().expect("tmp");
        let (repo, run_dir) = (tmp.path().join("r"), tmp.path().join("run"));
        let pack = repo.join(".swarm/verify/stale");
        fs::create_dir_all(&pack).expect("m");
        let ctl = pack.join("ctl");
        fs::write(
            &ctl,
            "#!/bin/sh\ncase \"$1\" in\nup) (sleep 5 >/dev/null 2>&1 &) ;;\ndoctor) exit 1 ;;\ndown) echo '{\"lingeringProcesses\":0}' ;;\nesac\n",
        )
        .expect("w");
        fs::set_permissions(&ctl, fs::Permissions::from_mode(0o755)).expect("chmod");
        let stale_ev = run_dir.join("evidence/stale");
        fs::create_dir_all(&stale_ev).expect("ev");
        fs::write(
            stale_ev.join("summary.json"),
            r#"{"features":[{"id":"stale-feat","passed":true}]}"#,
        )
        .expect("stale");
        let t0 = Instant::now();
        let res = run_verification_pack(VerifyPackRunOptions {
            repo_root: repo,
            run_dir,
            pack_name: "stale".to_owned(),
            target: "all".to_owned(),
            seed: Some(false),
            runner: Some("qa".to_owned()),
        })
        .expect("run");
        assert!(!res.passed && !res.doctor_passed);
        assert_eq!(
            res.features,
            Vec::new(),
            "stale summary.json must be cleared"
        );
        assert!(t0.elapsed() < Duration::from_secs(3), "bg fd must not hang");
    }
}
