//! Discovery and isolated execution for `.swarm/bench/<name>/bench` benchmark levers.

#[cfg(unix)]
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use std::{env, fs};

use chrono::Utc;
use thiserror::Error;
use uuid::Uuid;

use crate::adapters::git;
use crate::adapters::platform::{self, canonicalize, is_executable_file};
use crate::core::benchmark::{
    BenchNumber, BenchmarkDescriptor, BenchmarkRun, parse_benchmark_result_json,
    validate_bench_name,
};
use crate::core::error::CoreError;
use crate::core::verify_pack::parse_leaked_processes;

/// Options for executing a repository-local `.swarm/bench/<bench_name>/bench` lever.
#[derive(Debug, Clone)]
pub struct BenchmarkRunOptions {
    pub repo_root: PathBuf,
    pub run_dir: PathBuf,
    pub bench_name: String,
    pub trials: u32,
    pub baseline_path: Option<String>,
    pub max_regression_pct: Option<f64>,
    pub runner: Option<String>,
}

/// Errors returned while validating, preparing, or launching a benchmark lever.
#[derive(Debug, Error)]
pub enum BenchmarkError {
    #[error("{0}")]
    InvalidInput(#[from] CoreError),
    #[error("benchmark '{0}' not found or non-executable bench lever at '{1}'")]
    BenchNotFound(String, PathBuf),
    #[error("unsafe benchmark path '{0}': {1}")]
    UnsafePath(PathBuf, &'static str),
    #[error("benchmark baseline not found at '{0}'")]
    BaselineNotFound(PathBuf),
    #[error("benchmark step '{0}' failed to spawn: {1}")]
    Spawn(&'static str, std::io::Error),
    #[error("benchmark I/O error: {0}")]
    Io(#[from] std::io::Error),
}

use BenchmarkError as E;

struct TempDir(PathBuf);
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn new_state_dir(repo: &Path) -> Result<TempDir, E> {
    let uid = Uuid::new_v4().simple();
    let dir = env::temp_dir().join(format!("swarm-bench-{}-{uid}", std::process::id()));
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

/// Discovers valid, symlink-contained benchmark levers under `<repo_root>/.swarm/bench/`.
pub fn discover_benchmarks(repo_root: &Path) -> Vec<BenchmarkDescriptor> {
    let Ok(repo) = canonicalize(repo_root) else {
        return Vec::new();
    };
    let Ok(root) = canonicalize(repo.join(".swarm/bench")) else {
        return Vec::new();
    };
    if !root.starts_with(&repo) {
        return Vec::new();
    }
    let Ok(rd) = fs::read_dir(&root) else {
        return Vec::new();
    };
    let mut found = Vec::new();
    for entry in rd.flatten() {
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        if validate_bench_name(&name).is_err() {
            continue;
        }
        let Ok((bench_dir, _)) = resolve_bench_exec(&repo, &name) else {
            continue;
        };
        let ok =
            |p: PathBuf| canonicalize(p).is_ok_and(|c| c.starts_with(&bench_dir) && c.is_file());
        found.push(BenchmarkDescriptor {
            rel_dir: format!(".swarm/bench/{name}"),
            exec_rel_path: format!(".swarm/bench/{name}/bench"),
            skill_rel_path: ok(bench_dir.join("SKILL.md"))
                .then(|| format!(".swarm/bench/{name}/SKILL.md")),
            baseline_rel_path: ok(bench_dir.join("baseline.json"))
                .then(|| format!(".swarm/bench/{name}/baseline.json")),
            name,
        });
    }
    found.sort_by(|a, b| a.name.cmp(&b.name));
    found
}

/// Runs `<repo>/.swarm/bench/<name>/bench run ...` with isolated state, evidence persistence,
/// baseline comparison, Explain-the-Number validation, leak detection, and git cleanliness checks.
pub fn run_benchmark(opts: BenchmarkRunOptions) -> Result<BenchmarkRun, E> {
    validate_bench_opts(&opts)?;
    let repo = canonicalize(&opts.repo_root)?;
    let (bench_dir, exec) = resolve_bench_exec(&repo, &opts.bench_name)?;
    let ev_dir = prepare_evidence_dir(&opts.run_dir, &opts.bench_name)?;
    let baseline = resolve_baseline_path(
        &repo,
        &opts.run_dir,
        &bench_dir,
        opts.baseline_path.as_deref(),
    )?;
    let baseline_raw = baseline.as_deref().map(fs::read_to_string).transpose()?;
    let state = new_state_dir(&repo)?;
    let (st, ev, trials_s) = (
        state.0.to_string_lossy().into_owned(),
        ev_dir.to_string_lossy().into_owned(),
        opts.trials.to_string(),
    );
    let _ = fs::remove_file(ev_dir.join("result.json"));
    let mut args = vec![
        "run",
        "--trials",
        &trials_s,
        "--state-dir",
        &st,
        "--evidence-dir",
        &ev,
    ];
    let bp_s = baseline.as_ref().map(|p| p.to_string_lossy().into_owned());
    if let Some(bp) = bp_s.as_deref() {
        args.extend(["--baseline", bp]);
    }
    let (run_ok, timed_out, tag, stdout, stderr) =
        run_exec(&exec, &repo, "run", &args, bench_timeout())?;
    let combined = format!("{stdout}\n{stderr}");
    let leaked_processes = parse_leaked_processes(&combined)
        .unwrap_or(0)
        .max(alive_pids(&state.0));
    let (teardown_clean, git_clean, ev_ok) = (
        !timed_out && leaked_processes == 0,
        check_git_clean(&repo),
        ev_dir.is_dir(),
    );
    let raw_result = fs::read_to_string(ev_dir.join("result.json")).ok();
    let (parse_ok, metrics, explain, trials, errors, regressed, script_note) = parse_bench_outcome(
        raw_result.as_deref().unwrap_or(&stdout),
        baseline_raw.as_deref(),
        opts.max_regression_pct,
    );
    let note = script_note.map_or(String::new(), |s| format!(" — {s}"));
    let summary = format!(
        "bench '{}': run={tag} (trials={trials}, metrics={}, errors={errors}, regressed={regressed}, leaked={leaked_processes}, git_clean={git_clean}){note}",
        opts.bench_name,
        metrics.len()
    );
    let mut run = BenchmarkRun {
        bench_name: opts.bench_name,
        head_sha: git::head_sha(&repo).ok(),
        passed: run_ok && parse_ok && teardown_clean && git_clean && ev_ok,
        teardown_clean,
        git_clean,
        leaked_processes,
        trials,
        errors,
        regressed,
        evidence_dir: ev,
        metrics,
        explain,
        summary,
        recorded_at_utc: Utc::now().to_rfc3339(),
        runner: opts.runner,
    };
    run.passed = run.satisfies_gate(None);
    Ok(run)
}

fn validate_bench_opts(opts: &BenchmarkRunOptions) -> Result<(), E> {
    validate_bench_name(&opts.bench_name)?;
    if opts.trials < 1 {
        return Err(CoreError::InvalidConfig("benchmark trials must be >= 1".into()).into());
    }
    if let Some(lim) = opts.max_regression_pct {
        let n = BenchNumber::new(lim)?;
        if n.get() < 0.0 {
            return Err(CoreError::InvalidConfig("max_regression_pct must be >= 0".into()).into());
        }
    }
    Ok(())
}

fn prepare_evidence_dir(run_dir_raw: &Path, bench_name: &str) -> Result<PathBuf, E> {
    fs::create_dir_all(run_dir_raw)?;
    let run_dir = canonicalize(run_dir_raw)?;
    let ev_raw = run_dir.join("evidence").join("bench").join(bench_name);
    fs::create_dir_all(&ev_raw)?;
    let ev_dir = canonicalize(&ev_raw)?;
    if !ev_dir.starts_with(&run_dir) {
        return Err(E::UnsafePath(ev_dir, "evidence escapes run_dir"));
    }
    Ok(ev_dir)
}

fn bench_timeout() -> Option<Duration> {
    let secs = env::var("SWARM_BENCHMARK_TIMEOUT_SECS")
        .ok()
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(600u64);
    (secs > 0).then(|| Duration::from_secs(secs))
}

fn parse_bench_outcome(
    raw: &str,
    baseline_raw: Option<&str>,
    max_regression_pct: Option<f64>,
) -> (
    bool,
    Vec<crate::core::benchmark::BenchmarkMetric>,
    Option<crate::core::benchmark::ExplainTheNumber>,
    u32,
    u32,
    bool,
    Option<String>,
) {
    match parse_benchmark_result_json(raw, baseline_raw, max_regression_pct) {
        Ok(p) => (
            true,
            p.metrics,
            p.explain,
            p.trials,
            p.errors,
            p.regressed,
            p.summary,
        ),
        Err(err) => (
            false,
            Vec::new(),
            None,
            0,
            1,
            false,
            Some(format!("parse error: {err}")),
        ),
    }
}

fn resolve_bench_exec(repo: &Path, bench: &str) -> Result<(PathBuf, PathBuf), E> {
    let check = |base: &Path, child: PathBuf, reason| {
        let c = canonicalize(&child)
            .ok()
            .ok_or_else(|| E::BenchNotFound(bench.to_owned(), child))?;
        if c.starts_with(base) {
            Ok(c)
        } else {
            Err(E::UnsafePath(c, reason))
        }
    };
    let cb = check(repo, repo.join(".swarm/bench"), "bench dir escapes repo")?;
    let cd = check(&cb, cb.join(bench), "benchmark dir escapes .swarm/bench")?;
    if !cd.is_dir() || cd == cb {
        return Err(E::UnsafePath(cd, "invalid benchmark dir"));
    }
    let ce = check(
        &cd,
        cd.join("bench"),
        "bench executable escapes benchmark dir",
    )?;
    if ce.is_file() && is_executable_file(&ce) {
        Ok((cd, ce))
    } else {
        Err(E::BenchNotFound(bench.to_owned(), ce))
    }
}

fn resolve_baseline_path(
    repo: &Path,
    run_dir: &Path,
    bench_dir: &Path,
    custom: Option<&str>,
) -> Result<Option<PathBuf>, E> {
    if let Some(raw) = custom {
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.contains('\0') {
            return Err(CoreError::InvalidConfig("invalid baseline_path".into()).into());
        }
        let candidate = Path::new(trimmed);
        let full = if candidate.is_absolute() {
            candidate.to_path_buf()
        } else {
            repo.join(candidate)
        };
        let c = canonicalize(&full).ok().ok_or(E::BaselineNotFound(full))?;
        if !c.is_file() || (!c.starts_with(repo) && !c.starts_with(run_dir)) {
            return Err(E::UnsafePath(c, "baseline escapes repo and run_dir"));
        }
        return Ok(Some(c));
    }
    let default_path = bench_dir.join("baseline.json");
    if default_path.symlink_metadata().is_err() {
        return Ok(None);
    }
    let c = canonicalize(&default_path)
        .ok()
        .ok_or(E::BaselineNotFound(default_path))?;
    if !c.starts_with(bench_dir) || !c.is_file() {
        return Err(E::UnsafePath(c, "default baseline escapes benchmark dir"));
    }
    Ok(Some(c))
}

fn run_exec(
    exec: &Path,
    cwd: &Path,
    step: &'static str,
    args: &[&str],
    limit: Option<Duration>,
) -> Result<(bool, bool, String, String, String), E> {
    let io_dir = new_state_dir(cwd)?;
    let (out_p, err_p) = (io_dir.0.join("stdout.log"), io_dir.0.join("stderr.log"));
    let (out_f, err_f) = (fs::File::create(&out_p)?, fs::File::create(&err_p)?);
    let mut cmd = Command::new(exec);
    cmd.args(args).current_dir(cwd).stdin(Stdio::null());
    cmd.stdout(Stdio::from(out_f)).stderr(Stdio::from(err_f));
    platform::configure_background_command(&mut cmd);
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
    Ok((ok, to, tag, o, e))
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

    fn mk_bench(dir: &Path, body: &str) {
        fs::create_dir_all(dir).expect("mkdir");
        let exec = dir.join("bench");
        fs::write(&exec, body).expect("write");
        fs::set_permissions(&exec, fs::Permissions::from_mode(0o755)).expect("chmod");
    }

    #[test]
    fn discovers_rejects_symlinks_and_runs_with_baseline() {
        let tmp = tempfile::TempDir::new().expect("tmp");
        let (repo, run_dir) = (tmp.path().join("r"), tmp.path().join("run"));
        let bdir = repo.join(".swarm/bench/api");
        mk_bench(
            &bdir,
            "#!/bin/sh\nev=\"\"\nwhile [ $# -gt 0 ]; do case \"$1\" in --evidence-dir) ev=\"$2\"; shift 2;; *) shift;; esac; done\ncat > \"$ev/result.json\" <<'EOF'\n{\"metrics\":[{\"name\":\"latency\",\"unit\":\"ms\",\"samples\":[10,11,12,13,14]}],\"explain\":{\"workload\":\"10k rows\",\"dominant_limiter\":\"cpu parser\",\"measurement_hygiene\":\"5 trials release\"}}\nEOF\n",
        );
        fs::write(bdir.join("SKILL.md"), "# bench").expect("skill");
        fs::write(
            bdir.join("baseline.json"),
            r#"{"metrics":{"latency":{"median":12.0,"max_regression_pct":10.0}}}"#,
        )
        .expect("base");
        mk_bench(&tmp.path().join("outside"), "#!/bin/sh\nexit 0\n");
        symlink(tmp.path().join("outside"), repo.join(".swarm/bench/esc")).expect("sym");
        fs::write(tmp.path().join("ext_base.json"), r#"{"latency":10.0}"#).expect("ext");

        let found = discover_benchmarks(&repo);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].name, "api");
        assert!(found[0].skill_rel_path.is_some() && found[0].baseline_rel_path.is_some());

        let opts = |name: &str, base: Option<String>, max_reg| BenchmarkRunOptions {
            repo_root: repo.clone(),
            run_dir: run_dir.clone(),
            bench_name: name.to_owned(),
            trials: 5,
            baseline_path: base,
            max_regression_pct: max_reg,
            runner: Some("qa".into()),
        };
        assert!(matches!(
            run_benchmark(opts("esc", None, None)),
            Err(E::UnsafePath(..))
        ));
        let ext = tmp
            .path()
            .join("ext_base.json")
            .to_string_lossy()
            .into_owned();
        assert!(matches!(
            run_benchmark(opts("api", Some(ext), None)),
            Err(E::UnsafePath(..))
        ));

        let ok = run_benchmark(opts("api", None, None)).expect("ok");
        assert!(ok.passed && ok.satisfies_gate(None) && !ok.regressed);
        assert_eq!(ok.metrics[0].median.get(), 12.0);
        assert_eq!(ok.metrics[0].delta_pct.unwrap().get(), 0.0);

        fs::write(
            bdir.join("baseline.json"),
            r#"{"metrics":{"latency":{"median":10.0,"max_regression_pct":10.0}}}"#,
        )
        .expect("tight");
        let reg = run_benchmark(opts("api", None, None)).expect("reg");
        assert!(!reg.passed && reg.regressed && !reg.satisfies_gate(None));
    }

    #[test]
    fn clears_stale_result_detects_leaked_pid_and_bg_daemon_does_not_hang() {
        let tmp = tempfile::TempDir::new().expect("tmp");
        let (repo, run_dir) = (tmp.path().join("r"), tmp.path().join("run"));
        mk_bench(
            &repo.join(".swarm/bench/leak"),
            "#!/bin/sh\nst=\"\"\nwhile [ $# -gt 0 ]; do case \"$1\" in --state-dir) st=\"$2\"; shift 2;; *) shift;; esac; done\nsleep 5 >/dev/null 2>&1 &\necho $! > \"$st/bg.pid\"\nexit 1\n",
        );
        let ev = run_dir.join("evidence/bench/leak");
        fs::create_dir_all(&ev).expect("ev");
        fs::write(ev.join("result.json"), r#"{"metrics":[{"name":"x","unit":"ms","samples":[1,1,1,1,1]}],"explain":{"workload":"w","dominant_limiter":"l","measurement_hygiene":"h"}}"#).expect("stale");
        let t0 = Instant::now();
        let res = run_benchmark(BenchmarkRunOptions {
            repo_root: repo,
            run_dir,
            bench_name: "leak".into(),
            trials: 5,
            baseline_path: None,
            max_regression_pct: None,
            runner: Some("qa".into()),
        })
        .expect("run");
        assert!(!res.passed && !res.teardown_clean && res.leaked_processes >= 1);
        assert!(res.metrics.is_empty(), "stale result.json must be cleared");
        assert!(t0.elapsed() < Duration::from_secs(3), "bg fd must not hang");
    }
}
