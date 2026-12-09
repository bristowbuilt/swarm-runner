//! Toolchain discovery and execution for TLA+/TLC formal verification and falsification.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::{env, ffi::OsStr, fs, time::Duration, time::Instant};

use chrono::Utc;
use thiserror::Error;
use uuid::Uuid;

use crate::adapters::git;
use crate::adapters::platform::{self, canonicalize, find_executable_in_path, is_executable_file};
use crate::core::error::CoreError;
use crate::core::formal::{self as cf, FormalCheckRun, TlcParsedStats};

/// Resolved host binaries/JARs for formal TLA+/TLC model checking.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FormalToolchain {
    pub java: Option<PathBuf>,
    pub tla2tools: Option<PathBuf>,
    pub statechart: Option<PathBuf>,
}

/// Doctor probe status for a single formal verification dependency.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FormalToolStatus {
    pub tool: &'static str,
    pub available: bool,
    pub required_for: &'static str,
    pub detail: Option<String>,
}

/// Options for passing TLC/`statechart` verification and optional broken-variant falsification.
#[derive(Debug, Clone, Default)]
pub struct FormalCheckOptions {
    pub repo_root: PathBuf,
    pub run_dir: PathBuf,
    pub hub_home: PathBuf,
    pub spec_path: String,
    pub cfg_path: String,
    pub view_path: Option<String>,
    pub broken_spec_path: Option<String>,
    pub broken_spec_content: Option<String>,
    pub broken_cfg_path: Option<String>,
    pub sync_commit_sha: Option<String>,
    pub runner: Option<String>,
}

/// Errors produced during formal toolchain lookup, path validation, or TLC execution.
#[derive(Debug, Error)]
pub enum FormalError {
    #[error("{0}")]
    InvalidInput(#[from] CoreError),
    #[error("missing required formal tool '{0}'")]
    MissingTool(&'static str),
    #[error("unsafe or missing formal path '{0}': {1}")]
    UnsafePath(PathBuf, &'static str),
    #[error("formal verification failed: {0}")]
    VerificationFailed(String),
    #[error("broken-variant falsification failed: {0}")]
    FalsificationFailed(String),
    #[error("formal verification I/O error: {0}")]
    Io(#[from] std::io::Error),
}

use FormalError as E;
type ExecOut = (bool, Option<i32>, String);
type PassOut = (
    TlcParsedStats,
    String,
    PathBuf,
    Option<PathBuf>,
    Option<String>,
);
type SpecIn<'a> = (&'a Path, &'a Path, Option<&'a Path>, &'a str);
type FalsifyIn<'a> = (&'a Path, &'a Path, Option<&'a Path>, Option<&'a str>);
type PathPair = (String, PathBuf);

struct TempDir(PathBuf);
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct Ctx<'a>(&'a Path, &'a Path, &'a Path, &'a Path, Option<Duration>);

fn ne(s: Option<&str>) -> Option<&str> {
    s.map(str::trim).filter(|v| !v.is_empty())
}

fn new_tmp(pfx: &str, repo: Option<&Path>) -> Result<TempDir, E> {
    let dir = env::temp_dir().join(format!("{pfx}-{}", Uuid::new_v4().simple()));
    fs::create_dir_all(&dir)?;
    #[cfg(unix)]
    fs::set_permissions(&dir, std::os::unix::fs::PermissionsExt::from_mode(0o700))?;
    let c = canonicalize(&dir)?;
    if repo.is_some_and(|r| c.starts_with(r)) {
        let _ = fs::remove_dir_all(&c);
        return Err(E::UnsafePath(c, "temp dir inside repo"));
    }
    Ok(TempDir(c))
}

/// Resolves `java`, `tla2tools.jar`, and optional `statechart` CLI from env, hub tools, and PATH.
pub fn resolve_formal_toolchain(hub_home: &Path) -> FormalToolchain {
    let e = ["JAVA", "TLA2TOOLS", "STATECHART_BIN"].map(|k| env::var(k).ok());
    resolve_tc(hub_home, &e, env::var_os("PATH").as_deref(), true)
}

fn find_bin(ev: Option<&str>, hub: &Path, rels: &[&str], bin: &str, sys: bool) -> Option<PathBuf> {
    let mut p = ev.map(PathBuf::from).filter(|q| is_executable_file(q));
    p = p.or_else(|| ev.and_then(|v| find_executable_in_path(v, &[])));
    for r in rels {
        p = p.or_else(|| Some(hub.join(r)).filter(|q| is_executable_file(q)));
    }
    p.or_else(|| sys.then(|| find_executable_in_path(bin, &[])).flatten())
}

fn resolve_tc(h: &Path, e: &[Option<String>; 3], p: Option<&OsStr>, sys: bool) -> FormalToolchain {
    let hb = PathBuf::from("/opt/homebrew/share/tla2tools/tla2tools.jar");
    let ul = PathBuf::from("/usr/local/share/tla2tools/tla2tools.jar");
    let mut jars = vec![h.join("tools/tla2tools.jar"), hb, ul];
    if let Some(r) = p {
        jars.extend(env::split_paths(r).map(|d| d.join("tla2tools.jar")));
    }
    let jar = ne(e[1].as_deref())
        .map(PathBuf::from)
        .filter(|x| x.is_file());
    let j0 = "tools/jdk/current/Contents/Home/bin/java";
    let jr = [j0, "tools/jdk/bin/java", "tools/java"];
    let sr = ["tools/statechart", "tools/statechart/scripts/statechart"];
    FormalToolchain {
        java: find_bin(ne(e[0].as_deref()), h, &jr, "java", sys),
        tla2tools: jar.or_else(|| jars.into_iter().find(|x| x.is_file())),
        statechart: find_bin(ne(e[2].as_deref()), h, &sr, "statechart", sys),
    }
}

/// Probes formal toolchain readiness for `swarm-runner doctor`.
pub fn probe_formal_tools(hub_home: &Path) -> Vec<FormalToolStatus> {
    let tc = resolve_formal_toolchain(hub_home);
    let row = |tool, required_for, p: Option<PathBuf>, miss: &str| FormalToolStatus {
        tool,
        available: p.is_some(),
        required_for,
        detail: Some(p.map_or_else(|| miss.into(), |x| format!("resolved: {}", x.display()))),
    };
    vec![
        row("java", "TLA+/TLC", tc.java, "missing: JAVA"),
        row("tla2tools", "TLC JAR", tc.tla2tools, "missing: TLA2TOOLS"),
        row("statechart", "chart", tc.statechart, "opt: STATECHART_BIN"),
    ]
}

/// Runs passing TLC/`statechart` verification, optional falsification, and sync-commit check.
pub fn run_formal_check(opts: FormalCheckOptions) -> Result<FormalCheckRun, E> {
    let tc = resolve_formal_toolchain(&opts.hub_home);
    run_formal_with_tc(opts, &tc)
}

fn run_formal_with_tc(o: FormalCheckOptions, tc: &FormalToolchain) -> Result<FormalCheckRun, E> {
    let java = tc.java.as_deref().ok_or(E::MissingTool("java"))?;
    let jar = tc.tla2tools.as_deref().ok_or(E::MissingTool("tla2tools"))?;
    let repo = canonicalize(&o.repo_root)?;
    fs::create_dir_all(&o.run_dir)?;
    let run_dir = canonicalize(&o.run_dir)?;
    let (spec_rel, spec) = resolve_file(&o.spec_path, &[".tla"], &repo, None)?;
    let (cfg_rel, cfg) = resolve_file(&o.cfg_path, &[".cfg"], &repo, None)?;
    let opt = |s: Option<&str>, x, rd| ne(s).map(|v| resolve_file(v, x, &repo, rd)).transpose();
    let view = opt(o.view_path.as_deref(), &[".mjs", ".js"], None)?;
    let b_spec = opt(o.broken_spec_path.as_deref(), &[".tla"], Some(&run_dir))?;
    let b_cfg = opt(o.broken_cfg_path.as_deref(), &[".cfg"], Some(&run_dir))?;
    let sync_sha = ne(o.sync_commit_sha.as_deref())
        .map(ToOwned::to_owned)
        .or_else(|| {
            let md = fs::read_to_string(spec.parent()?.join("SKILL.md")).ok()?;
            cf::extract_sync_commit_from_skill_md(&md)
        });
    if let (Some(s), true) = (&sync_sha, git::is_git_repo(&repo)) {
        git::resolve_commit_sha(&repo, s)
            .map_err(|e| E::VerificationFailed(format!("sync: {e}")))?;
    }
    let stem = spec.file_stem().and_then(OsStr::to_str).unwrap_or("spec");
    let slug = stem.replace(|c: char| !c.is_ascii_alphanumeric(), "_");
    let uid = Uuid::new_v4().simple().to_string();
    let out_raw = run_dir.join("formal").join(format!("{slug}-{}", &uid[..8]));
    fs::create_dir_all(&out_raw)?;
    let out = canonicalize(&out_raw)?;
    if !out.starts_with(&run_dir) {
        return Err(E::UnsafePath(out, "out escapes run_dir"));
    }
    let tv = env::var("SWARM_FORMAL_TIMEOUT_SECS").ok();
    let n: u64 = tv
        .as_deref()
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(300);
    let lim = (n > 0).then(|| Duration::from_secs(n));
    let ctx = Ctx(java, jar, &repo, &out, lim);
    let (vp, bp) = (view.as_ref().map(|x| &*x.1), b_spec.as_ref().map(|x| &*x.1));
    let fc = b_cfg.as_ref().map_or(&*cfg, |x| &*x.1);
    let sc = tc.statechart.as_deref();
    let bb = ne(o.broken_spec_content.as_deref());
    let ((st, chart, cp, rp, report_md), (falsified, falsification_detail)) =
        if bb.is_some() || bp.is_some() {
            std::thread::scope(|scope| {
                let p_handle = scope.spawn(|| run_passing(&ctx, sc, (&spec, &cfg, vp, &slug)));
                let f_handle = scope.spawn(|| run_falsify(&ctx, (&spec, fc, bp, bb)));
                let pass_res = p_handle.join().unwrap_or_else(|_| {
                    Err(E::VerificationFailed("passing thread panicked".into()))
                })?;
                let fal_res = f_handle.join().unwrap_or_else(|_| {
                    Err(E::FalsificationFailed("falsify thread panicked".into()))
                })?;
                Ok::<_, E>((pass_res, fal_res))
            })?
        } else {
            (
                run_passing(&ctx, sc, (&spec, &cfg, vp, &slug))?,
                (false, None),
            )
        };
    Ok(FormalCheckRun {
        spec_path: spec_rel,
        cfg_path: cfg_rel,
        view_path: view.map(|x| x.0),
        sync_commit_sha: sync_sha,
        head_sha: git::head_sha(&repo).ok(),
        distinct_states: st.distinct_states,
        states_generated: st.states_generated,
        arrow_count: cf::count_mermaid_arrows(&chart),
        errors: st.errors,
        falsified,
        falsification_detail,
        chart_mmd_path: Some(cp.display().to_string()),
        report_path: rp.map(|p| p.display().to_string()),
        report_md,
        chart_mmd: Some(chart),
        recorded_at_utc: Utc::now().to_rfc3339(),
        runner: o.runner,
    })
}

fn run_passing(c: &Ctx<'_>, sc: Option<&Path>, s: SpecIn<'_>) -> Result<PassOut, E> {
    let (ok, code, raw, txt, cp, rp) = if let Some(sc_bin) = sc {
        let dir = c.3.join("statechart");
        fs::create_dir_all(&dir)?;
        let mut cmd = Command::new(sc_bin);
        cmd.arg(s.0).arg("--config").arg(s.1).arg("--out").arg(&dir);
        cmd.current_dir(c.2).env("JAVA", c.0).env("TLA2TOOLS", c.1);
        if let Some(v) = s.2 {
            cmd.arg("--view").arg(v);
        }
        let (ok, code, raw) = exec_timeout(&mut cmd, "statechart", c.4)?;
        let tf = dir.join("tlc.out");
        let txt = fs::read_to_string(&tf).unwrap_or_else(|_| {
            let _ = fs::write(&tf, &raw);
            raw.clone()
        });
        let (cp, rp) = (dir.join("chart.mmd"), dir.join("report.md"));
        (ok, code, raw, txt, cp, rp.is_file().then_some(rp))
    } else {
        let meta = new_tmp("swarm-formal-meta", Some(c.2))?;
        let dot = c.3.join("graph.dot");
        let (ok, code, raw) = run_tlc(c, &meta.0, s.1, s.0, Some(&dot))?;
        fs::write(c.3.join("tlc.out"), &raw)?;
        let dot_s = fs::read_to_string(&dot).unwrap_or_default();
        let (cp, rp) = (c.3.join("chart.mmd"), c.3.join("report.md"));
        fs::write(&cp, cf::dot_to_mermaid_statechart(&dot_s, Some(s.3)))?;
        (ok, code, raw.clone(), raw, cp, Some(rp))
    };
    let mut report_md = rp
        .as_ref()
        .filter(|p| p.is_file())
        .and_then(|p| fs::read_to_string(p).ok());
    let mut st = cf::parse_tlc_output(&txt);
    if let (0, Some(md)) = (st.distinct_states, report_md.as_deref()) {
        let r = cf::parse_tlc_output(md);
        if r.distinct_states > 0 {
            (st.distinct_states, st.states_generated) = (r.distinct_states, r.states_generated);
        } else if let Some(d) = cf::parse_report_distinct_states(md) {
            st.distinct_states = d;
        }
    }
    let vf = E::VerificationFailed;
    if !ok || st.errors > 0 || (sc.is_none() && !st.completed_no_error) {
        let tool = if sc.is_some() { "statechart" } else { "TLC" };
        let msg = cf::format_formal_failure(tool, code, &st, &raw, &txt, report_md.as_deref());
        return Err(vf(msg));
    }
    let existing = fs::read_to_string(&cp)
        .ok()
        .filter(|m| !m.trim().is_empty());
    let chart = if let Some(mmd) = existing {
        mmd
    } else if sc.is_some() {
        if st.distinct_states > 0 {
            let summary = cf::bounded_summary_mermaid_statechart(s.3, &st, report_md.as_deref());
            fs::write(&cp, &summary)?;
            summary
        } else {
            let detail = report_md
                .as_deref()
                .and_then(|m| cf::bounded_diagnostic_excerpt(m, 12, 800))
                .or_else(|| cf::bounded_diagnostic_excerpt(&raw, 12, 800));
            let suf = detail.map_or_else(String::new, |d| format!(": {d}"));
            return Err(vf(format!(
                "statechart exited 0 without producing chart.mmd or TLC state counts{suf}"
            )));
        }
    } else {
        return Err(vf("empty chart.mmd".into()));
    };
    if let (None, Some(p)) = (sc, &rp) {
        let md = format!(
            "# TLC {}\n{} gen, {} distinct\n",
            s.3, st.states_generated, st.distinct_states
        );
        fs::write(p, &md)?;
        report_md = Some(md);
    }
    Ok((st, chart, cp, rp, report_md))
}

fn run_falsify(c: &Ctx<'_>, (sp, cfg, bp, bb): FalsifyIn<'_>) -> Result<(bool, Option<String>), E> {
    let tmp = new_tmp("swarm-formal-falsify", Some(c.2))?;
    let (target, cfg_use) = match (bb, bp) {
        (None, None) => return Ok((false, None)),
        (None, Some(p)) if p.parent() == cfg.parent() => (p.to_path_buf(), cfg.to_path_buf()),
        (body_opt, path_opt) => {
            let work = tmp.0.join("spec");
            fs::create_dir_all(&work)?;
            if let Some(rd) = sp.parent().and_then(|d| fs::read_dir(d).ok()) {
                for p in rd.flatten().map(|e| e.path()).filter(|p| p != sp) {
                    if p.extension().is_some_and(|x| x.eq_ignore_ascii_case("tla")) {
                        let _ = p.file_name().map(|f| fs::copy(&p, work.join(f)));
                    }
                }
            }
            let cfg_name = cfg
                .file_name()
                .ok_or_else(|| E::VerificationFailed("no cfg name".into()))?;
            let cfg_dest = work.join(cfg_name);
            fs::copy(cfg, &cfg_dest)?;
            let src = if body_opt.is_some() {
                sp
            } else {
                path_opt.ok_or_else(|| E::VerificationFailed("no path".into()))?
            };
            let name = src
                .file_name()
                .ok_or_else(|| E::VerificationFailed("no name".into()))?;
            let target = work.join(name);
            if let Some(body) = body_opt {
                fs::write(&target, body)?;
            } else {
                fs::copy(src, &target)?;
            }
            (target, cfg_dest)
        }
    };
    let meta = tmp.0.join("meta");
    fs::create_dir_all(&meta)?;
    let (ok, code, txt) = run_tlc(c, &meta, &cfg_use, &target, None)?;
    fs::write(c.3.join("falsification.out"), &txt)?;
    let st = cf::parse_tlc_output(&txt);
    let jvm = txt.contains("load main class") || txt.contains("NoClassDefFoundError");
    let no_ce = st.violation_summary.is_none() && st.errors == 0;
    let err = st
        .syntax_or_semantic_error
        .map(|s| format!("SANY: {s}"))
        .or_else(|| jvm.then(|| "TLC JVM startup failed".into()))
        .or_else(|| (ok || st.completed_no_error).then(|| "broken variant exited 0".into()))
        .or_else(|| no_ce.then(|| format!("exit {code:?}, no counterexample")));
    if let Some(m) = err {
        return Err(E::FalsificationFailed(m));
    }
    Ok((
        true,
        Some(st.violation_summary.unwrap_or_else(|| "falsified".into())),
    ))
}

fn run_tlc(c: &Ctx<'_>, m: &Path, cfg: &Path, sp: &Path, dot: Option<&Path>) -> Result<ExecOut, E> {
    let mut cmd = Command::new(c.0);
    let tlc = ["tlc2.TLC", "-workers", "1", "-fp", "0", "-metadir"];
    cmd.args(["-XX:+UseParallelGC", "-cp"]).arg(c.1);
    cmd.args(tlc).arg(m);
    if let Some(d) = dot {
        cmd.args(["-dump", "dot"]).arg(d);
    }
    cmd.arg("-config").arg(cfg).arg(sp);
    cmd.current_dir(sp.parent().unwrap_or(c.2));
    exec_timeout(&mut cmd, "tlc", c.4)
}

fn resolve_file(raw: &str, xs: &[&str], repo: &Path, run: Option<&Path>) -> Result<PathPair, E> {
    let (rel, cand) = match cf::validate_repo_rel_file(raw, xs) {
        Ok(r) => {
            let p = repo.join(&r);
            let q = run.filter(|_| !p.is_file()).map_or(p, |d| d.join(&r));
            (r, q)
        }
        Err(err) if run.is_none() => return Err(err.into()),
        Err(_) => {
            let p = PathBuf::from(raw);
            let ext = p.extension().and_then(OsStr::to_str);
            if !ext.is_some_and(|e| xs.iter().any(|a| e.eq_ignore_ascii_case(&a[1..]))) {
                return Err(E::UnsafePath(p, "bad ext"));
            }
            (raw.to_owned(), p)
        }
    };
    let c = canonicalize(&cand)
        .ok()
        .ok_or(E::UnsafePath(cand, "missing"))?;
    if c.is_file() && (c.starts_with(repo) || run.is_some_and(|r| c.starts_with(r))) {
        Ok((rel, c))
    } else {
        Err(E::UnsafePath(c, "escapes allowed root"))
    }
}

fn exec_timeout(cmd: &mut Command, s: &'static str, t: Option<Duration>) -> Result<ExecOut, E> {
    let io_dir = new_tmp("swarm-formal-io", None)?;
    let (out_p, err_p) = (io_dir.0.join("stdout.log"), io_dir.0.join("stderr.log"));
    let (out_f, err_f) = (fs::File::create(&out_p)?, fs::File::create(&err_p)?);
    platform::configure_background_command(cmd);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::from(out_f))
        .stderr(Stdio::from(err_f));
    #[cfg(unix)]
    if t.is_some() {
        std::os::unix::process::CommandExt::process_group(cmd, 0);
    }
    let mut ch = cmd.spawn().map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            E::MissingTool(s)
        } else {
            E::VerificationFailed(format!("spawn {s}: {e}"))
        }
    })?;
    let dl = t.map(|d| Instant::now() + d);
    let mut sleep_ms = 1u64;
    let st = loop {
        if let Some(st) = ch.try_wait()? {
            break st;
        }
        if dl.is_some_and(|lim| Instant::now() >= lim) {
            #[cfg(unix)]
            let _ = Command::new("kill")
                .args(["-s", "KILL", "--", &format!("-{}", ch.id())])
                .stderr(Stdio::null())
                .status();
            let _ = ch.kill();
            let _ = ch.wait();
            return Err(E::VerificationFailed(format!("{s} timed out")));
        }
        std::thread::sleep(Duration::from_millis(sleep_ms));
        sleep_ms = (sleep_ms * 2).min(20);
    };
    let os = fs::read_to_string(&out_p).unwrap_or_default();
    let es = fs::read_to_string(&err_p).unwrap_or_default();
    Ok((st.success(), st.code(), format!("{os}\n{es}")))
}

#[cfg(all(test, unix))]
#[allow(clippy::unwrap_used, clippy::expect_used, reason = "unit tests")]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    const MOCK_JAVA_SH: &str = "#!/bin/sh\ndot=\"\"; spec=\"\"\nwhile [ $# -gt 0 ]; do [ \"$1\" = \"dot\" ] && dot=\"$2\" && shift 2 || { spec=\"$1\"; shift; }; done\ngrep -q SYNTAX_ERR \"$spec\" && { echo '*** Errors: 1'; echo 'Parse Error'; exit 12; }\ngrep -q BROKEN_INV \"$spec\" && { echo 'Error: Invariant Safety is violated.'; echo '10 states generated, 4 distinct states found'; exit 12; }\n[ -n \"$dot\" ] && printf 'digraph G {\\n 1 -> 2 [label=\"Go\"];\\n}\\n' > \"$dot\"\necho 'Model checking completed. No error has been found.'\necho '12 states generated, 5 distinct states found'\n";

    fn mk(p: PathBuf, b: &str, x: bool) -> PathBuf {
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(&p, b).unwrap();
        if x {
            fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
        }
        p
    }

    fn base_fixture(tmp: &Path) -> (FormalCheckOptions, FormalToolchain) {
        let (hub, repo, run_dir) = (tmp.join("hub"), tmp.join("repo"), tmp.join("run"));
        let sd = repo.join("specs");
        mk(sd.join("Lock.tla"), "---- MODULE Lock ----\n====", false);
        mk(sd.join("Lock.cfg"), "INIT Init\nNEXT Next\n", false);
        let jar = mk(hub.join("tools/tla2tools.jar"), "jar", false);
        let java = mk(tmp.join("mock-java"), MOCK_JAVA_SH, true);
        let tc = FormalToolchain {
            java: Some(java),
            tla2tools: Some(jar),
            statechart: None,
        };
        let opts = FormalCheckOptions {
            repo_root: repo,
            run_dir,
            hub_home: hub,
            spec_path: "specs/Lock.tla".into(),
            cfg_path: "specs/Lock.cfg".into(),
            runner: Some("formal-verifier".into()),
            ..Default::default()
        };
        (opts, tc)
    }

    #[test]
    fn toolchain_traversal_and_real_falsification() {
        let tmp = tempfile::TempDir::new().expect("tmp");
        let (mut o, mtc) = base_fixture(tmp.path());
        let hub = o.hub_home.clone();
        let hj = mk(hub.join("tools/jdk/bin/java"), "#!/bin/sh\n", true);
        let hsc = mk(hub.join("tools/statechart"), "#!/bin/sh\n", true);
        let tc = resolve_tc(&hub, &[None, None, None], None, false);
        assert_eq!(
            [tc.java, tc.tla2tools, tc.statechart],
            [Some(hj), mtc.tla2tools.clone(), Some(hsc)]
        );
        let ej = mk(tmp.path().join("env-java"), "#!/bin/sh\n", true);
        let ev = [Some(ej.display().to_string()), None, None];
        assert_eq!(resolve_tc(&hub, &ev, None, false).java, Some(ej));
        let r = |x| run_formal_with_tc(x, &mtc);
        o.spec_path = "../x.tla".into();
        assert!(matches!(r(o.clone()), Err(E::InvalidInput(_))));
        o.spec_path = "specs/Lock.tla".into();
        o.broken_spec_content = Some("SYNTAX_ERR".into());
        assert!(matches!(r(o.clone()), Err(E::FalsificationFailed(_))));
        o.broken_spec_content = Some("BROKEN_INV".into());
        let ok = r(o).expect("ok");
        assert!(ok.is_passing() && ok.distinct_states == 5 && ok.arrow_count == 1);
        assert_eq!(ok.states_generated, 12);
        assert!(
            ok.report_md
                .as_deref()
                .is_some_and(|m| m.contains("5 distinct"))
        );
    }

    #[test]
    fn statechart_diagnostics_missing_tool_and_budget_fallback() {
        let tmp = tempfile::TempDir::new().expect("tmp");
        let (mut o, mut tc) = base_fixture(tmp.path());
        mk(
            o.repo_root.join("specs/Lock.view.mjs"),
            "export default {};\n",
            false,
        );
        o.view_path = Some("specs/Lock.view.mjs".into());
        let bad = "#!/bin/sh\necho 'The view exports default, which the command does not read. Export only state, step, group, colors and title.' >&2\nexit 2\n";
        tc.statechart = Some(mk(tmp.path().join("bad-sc"), bad, true));
        assert!(matches!(
            run_formal_with_tc(o.clone(), &tc),
            Err(E::VerificationFailed(m)) if m.contains("statechart failed (exit 2") && m.contains("exports default")
        ));
        tc.statechart = Some(tmp.path().join("does-not-exist-statechart"));
        assert!(matches!(
            run_formal_with_tc(o.clone(), &tc),
            Err(E::MissingTool("statechart"))
        ));
        let rpt = "# Lock\nTLC reached 753 states, more than the chart budget of 500, so the command wrote no chart.mmd.\n";
        let ok_sc = format!(
            "#!/bin/sh\nout=\"\"\nwhile [ $# -gt 0 ]; do [ \"$1\" = \"--out\" ] && out=\"$2\" && shift 2 || shift; done\nprintf '%s' '{rpt}' > \"$out/report.md\"\nexit 0\n"
        );
        tc.statechart = Some(mk(tmp.path().join("ok-sc"), &ok_sc, true));
        o.broken_spec_content = Some("BROKEN_INV".into());
        let run = run_formal_with_tc(o, &tc).expect("over-budget pass");
        assert!(
            run.is_passing() && run.distinct_states == 753 && run.report_md.as_deref() == Some(rpt)
        );
    }
}
