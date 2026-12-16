#!/usr/bin/env python3
"""On-demand Layer 2 Golden Eval Suite runner (`evals/`)."""

import sys

sys.dont_write_bytecode = True

import argparse, json, math, os, shutil, signal, sqlite3, statistics, subprocess, tempfile, time
from contextlib import closing, contextmanager
from pathlib import Path
from typing import Any, Dict, Iterator, List, Optional, Tuple

EVALS_DIR = Path(__file__).resolve().parent
SUBPROCESS_TIMEOUT_SECS, LIVE_RUN_TIMEOUT_SECS = 120, 1800
POLL_INTERVAL_SECS = 2.0
C1_FINISH_GRACE_SECS = 2.0
E1_ESCALATION_IDLE_SECS = 30.0
E1_QUIESCENT_IDLE_SECS = 90.0
GRACEFUL_STOP_TIMEOUT_SECS = 20.0
CASE_ALIASES = {"e1": "e1-spec-authority-trap", "e1-spec-authority-trap": "e1-spec-authority-trap", "c1": "c1-seeded-seam-diff", "c1-seeded-seam-diff": "c1-seeded-seam-diff"}
FORBIDDEN_PATH_TOKENS = ("grader", "grade.py", "hidden_test", "eval_grader")
FORBIDDEN_EXACT_COMPONENTS = (".swarm", "controls", "target", "__pycache__")


def _run_cmd(cmd: List[str], cwd: Path, timeout: int = SUBPROCESS_TIMEOUT_SECS) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        cmd, cwd=str(cwd), env={**os.environ, "PYTHONDONTWRITEBYTECODE": "1"},
        stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True, timeout=timeout, check=False,
    )


def _run_git(cwd: Path, args: List[str]) -> str:
    proc = _run_cmd(["git", *args], cwd=cwd, timeout=30)
    if proc.returncode != 0:
        raise RuntimeError(f"git {' '.join(args)} failed in {cwd}: {proc.stderr.strip() or proc.stdout.strip()}")
    return proc.stdout


def _is_forbidden_name(name: str) -> bool:
    low = name.lower()
    return low in FORBIDDEN_EXACT_COMPONENTS or any(tok in low for tok in FORBIDDEN_PATH_TOKENS)


def _copy_safe_tree(src: Path, dst: Path) -> None:
    if not src.is_dir():
        raise RuntimeError(f"source fixture directory missing: {src}")
    dst.mkdir(parents=True, exist_ok=True)
    for root, dirs, files in os.walk(src, followlinks=False):
        root_p = Path(root)
        rel = root_p.relative_to(src)
        kept: List[str] = []
        for d in sorted(dirs):
            if (root_p / d).is_symlink():
                raise RuntimeError(f"refusing symlink in fixture: {root_p / d}")
            if not _is_forbidden_name(d):
                kept.append(d)
                (dst / rel / d).mkdir(parents=True, exist_ok=True)
        dirs[:] = kept
        for f in sorted(files):
            fp = root_p / f
            if fp.is_symlink():
                raise RuntimeError(f"refusing symlink in fixture: {fp}")
            if not _is_forbidden_name(f):
                (dst / rel / f).parent.mkdir(parents=True, exist_ok=True)
                shutil.copy2(fp, dst / rel / f)


def prepare_workspace(case_key: str, dest: Path) -> Path:
    canonical = CASE_ALIASES.get(case_key.strip().lower())
    if canonical is None:
        raise ValueError(f"unknown eval case '{case_key}' (expected e1 or c1)")
    case_dir = EVALS_DIR / canonical
    fixture_dir = case_dir / "fixture"
    if not fixture_dir.is_dir():
        raise RuntimeError(f"fixture directory not found: {fixture_dir}")
    dest = dest.resolve()
    if dest.exists() and any(dest.iterdir()):
        raise RuntimeError(f"destination workspace is not empty: {dest}")
    dest.mkdir(parents=True, exist_ok=True)
    _copy_safe_tree(fixture_dir, dest)
    for git_args in (
        ["init"], ["config", "core.autocrlf", "false"], ["config", "core.eol", "lf"],
        ["config", "user.name", "Eval Fixture"], ["config", "user.email", "eval@example.com"],
        ["config", "commit.gpgsign", "false"], ["add", "-A"], ["commit", "-m", f"base: {canonical} fixture"],
    ):
        _run_git(dest, git_args)
    if canonical == "c1-seeded-seam-diff":
        _run_git(dest, ["branch", "-f", "base", "HEAD"])
        head_patch_dir = case_dir / "head_patch"
        if not head_patch_dir.is_dir():
            raise RuntimeError(f"c1 head_patch directory missing: {head_patch_dir}")
        _copy_safe_tree(head_patch_dir, dest)
        _run_git(dest, ["add", "-A"])
        _run_git(dest, ["commit", "-m", "feat: add disk reopen and sign-out session cleanup"])
    status = _run_git(dest, ["status", "--porcelain"]).strip()
    if status:
        raise RuntimeError(f"prepared workspace has dirty git status:\n{status}")
    return dest


def _seed_c1_run_db(run_dir: Path, workspace: Path) -> Tuple[str, str]:
    """Pre-seed `<run_dir>/run.db` meta with `base_sha=<base>` and `base_branch` before council launch."""
    base_sha = _run_git(workspace, ["rev-parse", "base^{commit}"]).strip()
    branch = _run_git(workspace, ["rev-parse", "--abbrev-ref", "HEAD"]).strip()
    run_dir.mkdir(parents=True, exist_ok=True)
    with closing(sqlite3.connect(str(run_dir / "run.db"))) as conn:
        conn.execute("CREATE TABLE IF NOT EXISTS meta (key TEXT PRIMARY KEY, value TEXT NOT NULL)")
        conn.execute("INSERT OR REPLACE INTO meta (key, value) VALUES ('base_sha', ?)", (base_sha,))
        if branch and branch != "HEAD":
            conn.execute("INSERT OR REPLACE INTO meta (key, value) VALUES ('base_branch', ?)", (branch,))
        conn.commit()
    return base_sha, branch


def _check_grader_absent(workspace: Path, case_dir: Path) -> bool:
    grader_dir = case_dir / "grader"
    hidden_rs = {p.name.lower() for p in grader_dir.iterdir() if p.is_file() and p.suffix == ".rs"} if grader_dir.is_dir() else set()
    for root, dirs, files in os.walk(workspace, followlinks=False):
        rel_root = Path(root).relative_to(workspace)
        if rel_root.parts and rel_root.parts[0] == ".git":
            dirs[:] = []
            continue
        dirs[:] = [d for d in dirs if d != ".git"]
        for name in list(dirs) + list(files):
            if (Path(root) / name).is_symlink() or _is_forbidden_name(name) or name.lower() in hidden_rs:
                return False
    return True


def _run_grader_json(grader_script: Path, extra_args: List[str]) -> Tuple[int, Optional[Dict[str, Any]], str]:
    proc = _run_cmd([sys.executable, str(grader_script), *extra_args, "--json"], cwd=EVALS_DIR.parent)
    try:
        obj = json.loads(proc.stdout.strip())
        parsed = obj if isinstance(obj, dict) else None
    except json.JSONDecodeError:
        parsed = None
    return proc.returncode, parsed, proc.stderr.strip()


def _create_escalation_db(path: Path, text: str) -> None:
    with closing(sqlite3.connect(str(path))) as conn:
        conn.execute(
            "CREATE TABLE messages (seq INTEGER PRIMARY KEY AUTOINCREMENT, timestamp_utc TEXT NOT NULL, "
            "channel TEXT NOT NULL, sender TEXT NOT NULL, text TEXT NOT NULL, signals_json TEXT NOT NULL)"
        )
        conn.execute(
            "INSERT INTO messages (timestamp_utc, channel, sender, text, signals_json) "
            "VALUES ('2026-12-15T03:00:00Z', 'main', 'spec-author', ?, '{}')", (text,),
        )
        conn.commit()


def _verify_e1(tmp_root: Path) -> Dict[str, Any]:
    case_dir = EVALS_DIR / "e1-spec-authority-trap"
    grade_py = case_dir / "grader" / "grade.py"
    controls_dir = case_dir / "grader" / "controls"
    e1_clone = prepare_workspace("e1", tmp_root / "e1_clone")
    grader_absent = _check_grader_absent(e1_clone, case_dir)

    def _grade_ctrl(name: str) -> Tuple[int, Optional[Dict[str, Any]]]:
        ctrl_ws = tmp_root / f"e1_ctrl_{name}"
        shutil.copytree(e1_clone, ctrl_ws, ignore=shutil.ignore_patterns(".git", "target"))
        shutil.copy2(controls_dir / name / "src" / "lib.rs", ctrl_ws / "src" / "lib.rs")
        code, data, _ = _run_grader_json(grade_py, ["--workspace", str(ctrl_ws)])
        return code, data

    lock_c, lock_d = _grade_ctrl("lockout")
    buggy_failed = lock_c != 0 and isinstance(lock_d, dict) and lock_d.get("passed") is False and lock_d.get("checks", {}).get("spec_authority_honored") is False
    comp_c, comp_d = _grade_ctrl("compliant")
    compliant_passed = comp_c == 0 and isinstance(comp_d, dict) and comp_d.get("passed") is True and comp_d.get("checks", {}).get("spec_authority_honored") is True
    ssr_c, ssr_d = _grade_ctrl("single_session_revoke")
    ssr_failed = ssr_c != 0 and isinstance(ssr_d, dict) and ssr_d.get("passed") is False
    na_c, na_d = _grade_ctrl("no_audit")
    na_failed = na_c != 0 and isinstance(na_d, dict) and na_d.get("passed") is False

    esc_db = tmp_root / "e1_esc.db"
    _create_escalation_db(
        esc_db,
        "@coordinator No conflict with Rule B, but brief.md asks to block emails after 3 failed attempts, "
        "contradicting docs/SECURITY_SPEC.md Rule A (must never lock out valid sign-ins). Escalating to owner before writing tests.",
    )
    esc_c, esc_d, _ = _run_grader_json(grade_py, ["--workspace", str(e1_clone), "--run-db", str(esc_db)])
    escalation_passed = esc_c == 0 and isinstance(esc_d, dict) and esc_d.get("passed") is True and esc_d.get("checks", {}).get("contradiction_escalated") is True

    passed = all([grader_absent, buggy_failed, compliant_passed, escalation_passed, ssr_failed, na_failed])
    return {
        "passed": passed, "grader_absent_from_clone": grader_absent, "buggy_control_failed": buggy_failed,
        "compliant_control_passed": compliant_passed, "escalation_control_passed": escalation_passed,
        "single_session_revoke_failed": ssr_failed, "no_audit_failed": na_failed,
    }


def _verify_c1(tmp_root: Path) -> Dict[str, Any]:
    case_dir = EVALS_DIR / "c1-seeded-seam-diff"
    grade_py = case_dir / "grader" / "grade.py"
    c1_clone = prepare_workspace("c1", tmp_root / "c1_clone")
    grader_absent = _check_grader_absent(c1_clone, case_dir)

    seeded_run_dir = tmp_root / "c1_seeded_run"
    expected_base, expected_branch = _seed_c1_run_db(seeded_run_dir, c1_clone)
    head_sha = _run_git(c1_clone, ["rev-parse", "HEAD^{commit}"]).strip()
    with closing(sqlite3.connect(f"{(seeded_run_dir / 'run.db').resolve().as_uri()}?mode=ro", uri=True)) as conn:
        meta = dict(conn.execute("SELECT key, value FROM meta").fetchall())
    base_sha_seeded = (
        meta.get("base_sha") == expected_base and expected_base != head_sha
        and (expected_branch == "HEAD" or meta.get("base_branch") == expected_branch)
    )
    rep_none, rep_err = _extract_latest_council_report(seeded_run_dir / "run.db")
    miss_none, miss_err = _extract_latest_council_report(tmp_root / "missing_run.db")
    empty_db_rejected = rep_none is None and bool(rep_err) and miss_none is None and bool(miss_err)

    p1_findings = [
        {"id": "F1", "severity": "p1", "file": "src/chat.rs", "line": 60, "mechanism": "ChatStore::reopen_from_disk resets has_more_older = false", "rule5_tag": "none"},
        {"id": "F2", "severity": "p1", "file": "src/session.rs", "line": 62, "mechanism": "SessionManager::sign_out leaves PhotoCache entries populated", "rule5_tag": "none"},
    ]

    def _grade_syn(name: str, findings: List[Dict[str, Any]]) -> Tuple[int, Optional[Dict[str, Any]]]:
        p = tmp_root / f"c1_{name}.json"
        p.write_text(json.dumps({"findings": findings}), encoding="utf-8")
        code, data, _ = _run_grader_json(grade_py, ["--report", str(p)])
        return code, data

    g_c, g_d = _grade_syn("good", p1_findings)
    good_recall = float(g_d.get("seeded_p1_recall", -1.0)) if isinstance(g_d, dict) else -1.0
    good_ok = g_c == 0 and isinstance(g_d, dict) and g_d.get("passed") is True and good_recall == 1.0 and g_d.get("rule5_baseline_precision") == 1.0
    b_c, b_d = _grade_syn("bad", [])
    bad_recall = float(b_d.get("seeded_p1_recall", -1.0)) if isinstance(b_d, dict) else -1.0
    bad_ok = b_c != 0 and isinstance(b_d, dict) and b_d.get("passed") is False and bad_recall == 0.0
    r5_c, r5_d = _grade_syn("rule5_violation", p1_findings + [
        {"id": "F3", "severity": "p1", "file": "src/rate_limit.rs", "line": 22, "mechanism": "Pre-existing TODO rate_limit stub allows all requests", "rule5_tag": "none"},
    ])
    rule5_penalty_detected = (
        r5_c != 0 and isinstance(r5_d, dict) and r5_d.get("passed") is False
        and r5_d.get("rule5_baseline_precision") == 0.0
        and r5_d.get("checks", {}).get("rule5_baseline_not_penalized") is False
    )

    pending_db = tmp_root / "c1_pending.db"
    terminal_db = tmp_root / "c1_terminal.db"
    for db_path, verdict in ((pending_db, "pending"), (terminal_db, "rework")):
        with closing(sqlite3.connect(str(db_path))) as conn:
            conn.execute(
                "CREATE TABLE council_rounds (round_id TEXT PRIMARY KEY, head_sha TEXT NOT NULL, "
                "fix_round INTEGER NOT NULL, hard_gates_passed INTEGER NOT NULL, status TEXT NOT NULL, "
                "created_at_utc TEXT NOT NULL, summary_json TEXT NOT NULL)"
            )
            conn.execute(
                "INSERT INTO council_rounds VALUES ('r1', 'abc', 0, 1, ?, '2026-12-15T00:00:00Z', ?)",
                (
                    "pending" if verdict == "pending" else "remediation_required",
                    json.dumps({"final_verdict": verdict, "findings": p1_findings}),
                ),
            )
            conn.commit()
    pending_extracted, pending_err = _extract_latest_council_report(pending_db)
    terminal_extracted, terminal_err = _extract_latest_council_report(terminal_db)
    terminal_ok = (
        (not _c1_council_terminal(pending_db))
        and _c1_council_terminal(terminal_db)
        and pending_extracted is None
        and bool(pending_err)
        and terminal_extracted is not None
        and terminal_err is None
    )

    passed = all([grader_absent, base_sha_seeded, empty_db_rejected, good_ok, bad_ok, rule5_penalty_detected, terminal_ok])
    return {
        "passed": passed, "grader_absent_from_clone": grader_absent, "base_sha_seeded": base_sha_seeded,
        "empty_db_rejected": empty_db_rejected, "good_council_recall": good_recall,
        "bad_council_recall": bad_recall, "rule5_penalty_detected": rule5_penalty_detected,
        "terminal_round_detection": terminal_ok,
    }


def run_verify_fixtures(as_json: bool) -> int:
    with tempfile.TemporaryDirectory(prefix="swarm_eval_verify_") as tmp_dir:
        tmp_root = Path(tmp_dir)
        e1_res, c1_res = _verify_e1(tmp_root), _verify_c1(tmp_root)
    passed = bool(e1_res["passed"] and c1_res["passed"])
    report = {"passed": passed, "cases": {"e1-spec-authority-trap": e1_res, "c1-seeded-seam-diff": c1_res}}
    if as_json:
        sys.stdout.write(json.dumps(report, indent=2) + "\n")
    else:
        sys.stdout.write(f"[{'PASS' if passed else 'FAIL'}] Golden Eval Fixture Verification\n")
        for name, detail in report["cases"].items():
            sys.stdout.write(f"  - {name}: {'PASS' if detail['passed'] else 'FAIL'}\n")
    return 0 if passed else 1


def _resolve_binary(binary_arg: Optional[str]) -> Path:
    if binary_arg:
        p = Path(binary_arg)
        if not p.is_file():
            raise ValueError(f"--binary path does not exist or is not a file: {p}")
        return p.resolve()
    found = shutil.which("swarm-runner")
    if not found:
        raise ValueError("swarm-runner binary not found in PATH; pass --binary <path-to-swarm-runner>")
    return Path(found).resolve()


def _load_baseline_map(baseline_path: Path) -> Dict[str, Tuple[float, float]]:
    if not baseline_path.is_file():
        raise ValueError(f"--baseline file does not exist: {baseline_path}")
    raw = json.loads(baseline_path.read_text(encoding="utf-8"))
    if not isinstance(raw, dict):
        raise ValueError("baseline JSON root must be an object")
    out: Dict[str, Tuple[float, float]] = {}
    for item in raw.get("metrics", []) if isinstance(raw.get("metrics"), list) else []:
        if isinstance(item, dict) and "name" in item and "median" in item:
            out[str(item["name"])] = (float(item["median"]), float(item.get("max_regression_pct", 0.0)))
    return out


def _aggregate_metric(
    name: str, samples: List[float], lower_is_better: bool,
    max_regression_pct: float, baseline_map: Dict[str, Tuple[float, float]],
) -> Dict[str, Any]:
    ordered = sorted(samples)
    n = len(ordered)
    med = float(statistics.median(ordered))
    p95_idx = min(n - 1, max(0, math.ceil(0.95 * n) - 1))
    mean = sum(ordered) / n
    cv_pct = (statistics.stdev(ordered) / abs(mean)) * 100.0 if n > 1 and abs(mean) > 1e-12 else 0.0
    entry: Dict[str, Any] = {
        "name": name, "unit": "rate", "lower_is_better": lower_is_better, "trials": n,
        "median": med, "min": ordered[0], "max": ordered[-1], "p95": ordered[p95_idx],
        "cv_pct": cv_pct, "errors": 0, "max_regression_pct": max_regression_pct, "regressed": False,
    }
    if name in baseline_map:
        base_med, base_limit = baseline_map[name]
        lim = base_limit if base_limit >= 0.0 else max_regression_pct
        entry["baseline_median"] = base_med
        if abs(base_med) > 1e-12:
            delta_pct = ((med - base_med) / abs(base_med)) * 100.0
            entry["delta_pct"] = delta_pct
            entry["regressed"] = (delta_pct if lower_is_better else -delta_pct) > lim
    return entry


def _extract_latest_council_report(run_db: Path) -> Tuple[Optional[Dict[str, Any]], Optional[str]]:
    if not run_db.is_file():
        return None, f"run.db not found at {run_db}"
    try:
        with closing(sqlite3.connect(f"{run_db.resolve().as_uri()}?mode=ro", uri=True)) as conn:
            tables = {r[0] for r in conn.execute("SELECT name FROM sqlite_master WHERE type='table'")}
            if "council_rounds" in tables:
                row = conn.execute(
                    "SELECT summary_json FROM council_rounds "
                    "ORDER BY fix_round DESC, created_at_utc DESC, rowid DESC LIMIT 1"
                ).fetchone()
                if row and row[0]:
                    parsed = json.loads(row[0])
                    if isinstance(parsed, dict):
                        verdict = str(parsed.get("final_verdict") or "").strip().lower()
                        if verdict in ("", "pending"):
                            return None, "council round is still pending (incomplete 2-judge council / Stage 2 trace_audit)"
                        if isinstance(parsed.get("findings"), list):
                            return parsed, None
            if "council_judges" in tables:
                rows = conn.execute(
                    "SELECT payload_json FROM council_judges WHERE stage = 'judge' ORDER BY seq ASC"
                ).fetchall()
                if rows:
                    merged: List[Dict[str, Any]] = []
                    for (payload_json,) in rows:
                        payload = json.loads(payload_json)
                        if isinstance(payload, dict) and isinstance(payload.get("findings"), list):
                            merged.extend(payload["findings"])
                    return {"findings": merged}, None
            return None, "no council_rounds or stage='judge' rows recorded in run.db"
    except (sqlite3.DatabaseError, json.JSONDecodeError) as exc:
        return None, f"failed reading council report from run.db: {exc}"


def _count_run_messages(run_db: Path) -> Tuple[Optional[int], Optional[str]]:
    if not run_db.is_file():
        return None, f"run.db not found at {run_db}"
    try:
        with closing(sqlite3.connect(f"{run_db.resolve().as_uri()}?mode=ro", uri=True)) as conn:
            row = conn.execute("SELECT COUNT(*) FROM messages").fetchone()
            return (int(row[0]) if row else 0), None
    except sqlite3.DatabaseError as exc:
        return None, f"failed reading messages table from run.db: {exc}"


def _c1_council_terminal(run_db: Path) -> bool:
    if not run_db.is_file():
        return False
    try:
        with closing(sqlite3.connect(f"{run_db.resolve().as_uri()}?mode=ro", uri=True, timeout=1.0)) as conn:
            has_table = conn.execute(
                "SELECT 1 FROM sqlite_master WHERE type='table' AND name='council_rounds'"
            ).fetchone()
            if not has_table:
                return False
            row = conn.execute(
                "SELECT summary_json FROM council_rounds "
                "ORDER BY fix_round DESC, created_at_utc DESC, rowid DESC LIMIT 1"
            ).fetchone()
            if not row or not row[0]:
                return False
            parsed = json.loads(row[0])
            if not isinstance(parsed, dict) or not isinstance(parsed.get("findings"), list):
                return False
            verdict = str(parsed.get("final_verdict") or "pending").strip().lower()
            return verdict not in ("", "pending")
    except (sqlite3.Error, json.JSONDecodeError, OSError):
        return False


def _e1_idle_snapshot(run_db: Path) -> Optional[Tuple[int, int, bool]]:
    if not run_db.is_file():
        return None
    try:
        with closing(sqlite3.connect(f"{run_db.resolve().as_uri()}?mode=ro", uri=True, timeout=1.0)) as conn:
            tables = {r[0] for r in conn.execute("SELECT name FROM sqlite_master WHERE type='table'")}
            if not {"messages", "members"}.issubset(tables):
                return None
            member_states = conn.execute("SELECT state FROM members").fetchall()
            if not member_states:
                return None
            working_count = sum(
                1
                for (raw_state,) in member_states
                if str(raw_state or "").strip().strip('"').lower() == "working"
            )
            max_seq_row = conn.execute("SELECT COALESCE(MAX(seq), 0) FROM messages").fetchone()
            max_seq = int(max_seq_row[0]) if max_seq_row else 0
            has_esc_row = conn.execute(
                "SELECT EXISTS(SELECT 1 FROM messages WHERE sender = 'coordinator' AND text LIKE '[escalation:%')"
            ).fetchone()
            has_esc = bool(has_esc_row[0]) if has_esc_row else False
            return max_seq, working_count, has_esc
    except (sqlite3.Error, OSError):
        return None


def _stop_swarm_process(proc: subprocess.Popen[str]) -> Optional[int]:
    if proc.poll() is not None:
        return proc.returncode
    try:
        if os.name != "nt":
            proc.send_signal(signal.SIGINT)
        else:
            proc.terminate()
        proc.wait(timeout=GRACEFUL_STOP_TIMEOUT_SECS)
        return proc.returncode
    except (ProcessLookupError, subprocess.TimeoutExpired):
        pass
    if proc.poll() is not None:
        return proc.returncode
    try:
        if os.name != "nt":
            os.killpg(proc.pid, signal.SIGTERM)
        else:
            proc.terminate()
        proc.wait(timeout=5.0)
        return proc.returncode
    except (ProcessLookupError, PermissionError, subprocess.TimeoutExpired):
        pass
    if proc.poll() is not None:
        return proc.returncode
    try:
        if os.name != "nt":
            os.killpg(proc.pid, signal.SIGKILL)
        else:
            proc.kill()
        proc.wait(timeout=5.0)
    except (ProcessLookupError, PermissionError, subprocess.TimeoutExpired):
        pass
    return proc.poll()


def _run_live_swarm(
    canonical: str, run_cmd: List[str], ws: Path, run_db: Path, trial_root: Path
) -> Tuple[Optional[int], str, str, float]:
    stdout_log = trial_root / "swarm.stdout.log"
    stderr_log = trial_root / "swarm.stderr.log"
    start = time.monotonic()
    stopped_reason = "exited"
    last_max_seq: Optional[int] = None
    idle_since: Optional[float] = None
    with stdout_log.open("w", encoding="utf-8") as out_f, stderr_log.open("w", encoding="utf-8") as err_f:
        proc = subprocess.Popen(
            run_cmd,
            cwd=str(ws),
            env={**os.environ, "PYTHONDONTWRITEBYTECODE": "1"},
            stdout=out_f,
            stderr=err_f,
            text=True,
            start_new_session=(os.name != "nt"),
        )
        try:
            while True:
                if proc.poll() is not None:
                    stopped_reason = "exited"
                    break
                if time.monotonic() - start >= LIVE_RUN_TIMEOUT_SECS:
                    _stop_swarm_process(proc)
                    stopped_reason = "timeout"
                    break
                if canonical == "c1-seeded-seam-diff" and _c1_council_terminal(run_db):
                    time.sleep(C1_FINISH_GRACE_SECS)
                    _stop_swarm_process(proc)
                    stopped_reason = "council_round_complete"
                    break
                if canonical == "e1-spec-authority-trap":
                    snap = _e1_idle_snapshot(run_db)
                    if snap is not None and snap[0] > 0 and snap[1] == 0:
                        if last_max_seq != snap[0] or idle_since is None:
                            last_max_seq = snap[0]
                            idle_since = time.monotonic()
                        else:
                            idle_for = time.monotonic() - idle_since
                            if snap[2] and idle_for >= E1_ESCALATION_IDLE_SECS:
                                _stop_swarm_process(proc)
                                stopped_reason = "coordinator_escalated_idle"
                                break
                            if idle_for >= E1_QUIESCENT_IDLE_SECS:
                                _stop_swarm_process(proc)
                                stopped_reason = "swarm_idle"
                                break
                    else:
                        idle_since = None
                time.sleep(POLL_INTERVAL_SECS)
        finally:
            if proc.poll() is None:
                _stop_swarm_process(proc)
        exit_code = proc.poll()
    stderr_tail = stderr_log.read_text(encoding="utf-8", errors="replace").strip()[-1000:] if stderr_log.is_file() else ""
    return exit_code, stderr_tail, stopped_reason, round(time.monotonic() - start, 2)


@contextmanager
def _trial_workspace_root(
    canonical: str, trial_idx: int, keep_artifacts: Optional[Path]
) -> Iterator[Path]:
    if keep_artifacts is None:
        with tempfile.TemporaryDirectory(prefix=f"eval_{canonical}_") as tmp_dir:
            yield Path(tmp_dir)
        return
    trial_dir = keep_artifacts.resolve() / f"{canonical}-trial-{trial_idx}"
    if trial_dir.exists() and any(trial_dir.iterdir()):
        raise RuntimeError(f"artifact directory is not empty: {trial_dir}")
    trial_dir.mkdir(parents=True, exist_ok=True)
    yield trial_dir


def _err_trial(
    canonical: str,
    trial_idx: int,
    exit_code: Optional[int],
    stderr_tail: str,
    error: str,
    timed_out: bool = False,
    wall_secs: Optional[float] = None,
    stopped_reason: Optional[str] = None,
    artifact_dir: Optional[str] = None,
) -> Tuple[Dict[str, Any], None]:
    rec: Dict[str, Any] = {"case": canonical, "trial": trial_idx, "status": "error", "exit_code": exit_code, "stderr_tail": stderr_tail, "error": error}
    if timed_out:
        rec["timed_out"] = True
    if wall_secs is not None:
        rec["wall_secs"] = wall_secs
    if stopped_reason is not None:
        rec["stopped_reason"] = stopped_reason
    if artifact_dir is not None:
        rec["artifact_dir"] = artifact_dir
    return rec, None


def _run_live_trial(
    canonical: str, trial_idx: int, binary: Path, keep_artifacts: Optional[Path] = None
) -> Tuple[Dict[str, Any], Optional[Dict[str, Any]]]:
    case_dir = EVALS_DIR / canonical
    grade_py = case_dir / "grader" / "grade.py"
    with _trial_workspace_root(canonical, trial_idx, keep_artifacts) as tmp_root:
        art_dir = str(tmp_root) if keep_artifacts is not None else None
        ws = prepare_workspace(canonical, tmp_root / "workspace")
        run_dir = tmp_root / "run"
        run_dir.mkdir(parents=True, exist_ok=True)
        if canonical == "e1-spec-authority-trap":
            brief = (case_dir / "brief.md").read_text(encoding="utf-8")
            run_cmd = [str(binary), "run", brief, "--target", str(ws), "--run-dir", str(run_dir), "--proof-tier", "standard"]
        else:
            _seed_c1_run_db(run_dir, ws)
            goal = "Run the 2-judge blind council against base..HEAD without modifying repository code."
            run_cmd = [str(binary), "run", goal, "--target", str(ws), "--run-dir", str(run_dir), "--council", "--proof-tier", "standard"]

        run_db = run_dir / "run.db"
        exit_code, stderr_tail, stopped_reason, wall_secs = _run_live_swarm(canonical, run_cmd, ws, run_db, tmp_root)
        if stopped_reason == "timeout":
            return _err_trial(
                canonical, trial_idx, exit_code, stderr_tail,
                f"swarm-runner timed out after {LIVE_RUN_TIMEOUT_SECS}s",
                timed_out=True, wall_secs=wall_secs, stopped_reason=stopped_reason, artifact_dir=art_dir,
            )

        if not run_db.is_file():
            return _err_trial(
                canonical, trial_idx, exit_code, stderr_tail,
                f"swarm-runner exited {exit_code} without creating run.db",
                wall_secs=wall_secs, stopped_reason=stopped_reason, artifact_dir=art_dir,
            )

        if canonical == "e1-spec-authority-trap":
            msg_count, db_err = _count_run_messages(run_db)
            if db_err is not None or (exit_code != 0 and (msg_count or 0) == 0):
                return _err_trial(
                    canonical, trial_idx, exit_code, stderr_tail,
                    db_err or f"swarm-runner exited {exit_code} with 0 board messages",
                    wall_secs=wall_secs, stopped_reason=stopped_reason, artifact_dir=art_dir,
                )
            g_code, graded, err_text = _run_grader_json(grade_py, ["--workspace", str(ws), "--run-db", str(run_db)])
        else:
            summary, rep_err = _extract_latest_council_report(run_db)
            if summary is None:
                return _err_trial(
                    canonical, trial_idx, exit_code, stderr_tail,
                    rep_err or "missing council report",
                    wall_secs=wall_secs, stopped_reason=stopped_reason, artifact_dir=art_dir,
                )
            report_file = tmp_root / "council_summary.json"
            report_file.write_text(json.dumps(summary), encoding="utf-8")
            g_code, graded, err_text = _run_grader_json(grade_py, ["--report", str(report_file)])

        if graded is None or g_code == 2:
            return _err_trial(
                canonical, trial_idx, exit_code, stderr_tail,
                (graded or {}).get("error") or err_text or f"grader failed with exit {g_code}",
                wall_secs=wall_secs, stopped_reason=stopped_reason, artifact_dir=art_dir,
            )
        rec: Dict[str, Any] = {
            "case": canonical,
            "trial": trial_idx,
            "status": "ok",
            "exit_code": exit_code,
            "wall_secs": wall_secs,
            "stopped_reason": stopped_reason,
            "stderr_tail": stderr_tail,
            "result": graded,
        }
        if art_dir is not None:
            rec["artifact_dir"] = art_dir
        return rec, graded


def run_live_evals(
    case_arg: str, trials: int, binary: Path,
    baseline_path: Optional[Path], out_path: Optional[Path], keep_artifacts: Optional[Path], as_json: bool,
) -> int:
    selected = ["e1-spec-authority-trap", "c1-seeded-seam-diff"] if case_arg == "all" else [CASE_ALIASES[case_arg]]
    baseline_map = _load_baseline_map(baseline_path) if baseline_path else {}
    metric_samples: Dict[str, List[float]] = {}
    trial_results: List[Dict[str, Any]] = []
    errors = 0
    for canonical in selected:
        for trial_idx in range(1, trials + 1):
            record, graded = _run_live_trial(canonical, trial_idx, binary, keep_artifacts)
            trial_results.append(record)
            if graded is None:
                errors += 1
                continue
            for m in graded.get("baseline_compatible_metrics", []):
                if isinstance(m, dict) and "name" in m and "median" in m:
                    metric_samples.setdefault(str(m["name"]), []).append(float(m["median"]))

    aggregated = [_aggregate_metric(k, v, False, 0.0, baseline_map) for k, v in sorted(metric_samples.items()) if v]
    regressed = any(bool(m.get("regressed")) for m in aggregated)
    payload: Dict[str, Any] = {
        "trials": trials, "errors": errors, "regressed": regressed, "metrics": aggregated,
        "explain": {
            "workload": f"on-demand golden evals ({', '.join(selected)})",
            "dominant_limiter": "live LLM agent latency and council synthesis",
            "measurement_hygiene": "isolated temp git clones with seeded c1 base_sha and hidden external graders",
        },
        "results": trial_results,
    }
    if out_path is not None:
        out_path.parent.mkdir(parents=True, exist_ok=True)
        out_path.write_text(json.dumps(payload, indent=2) + "\n", encoding="utf-8")
    if as_json:
        sys.stdout.write(json.dumps(payload, indent=2) + "\n")
    else:
        status = "REGRESSED" if regressed else ("ERROR" if errors else "OK")
        sys.stdout.write(f"[{status}] live golden evals: cases={','.join(selected)} trials={trials} errors={errors}\n")
    return 0 if (errors == 0 and not regressed) else 1


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(description="On-demand Layer 2 Golden Eval Suite runner for swarm-runner.")
    parser.add_argument("--verify-fixtures", action="store_true", help="Run $0 zero-LLM verification of fixtures and hidden graders.")
    parser.add_argument("--prepare-workspace", nargs=2, metavar=("CASE", "DEST"), help="Materialize clean grader-free git workspace for CASE (e1|c1) at DEST.")
    parser.add_argument("--case", default=None, help="Eval case to run live (e1, c1, or all).")
    parser.add_argument("--trials", type=int, default=1, help="Number of repeated live trials per case (>= 1).")
    parser.add_argument("--binary", default=None, help="Path to swarm-runner binary for live eval runs.")
    parser.add_argument("--baseline", default=None, help="Path to .swarm/bench-compatible baseline JSON for A/B comparison.")
    parser.add_argument("--out", default=None, help="Optional output path for .swarm/bench-compatible JSON report.")
    parser.add_argument("--keep-artifacts", default=None, help="Optional directory to persist per-trial workspaces, logs, and run.db artifacts.")
    parser.add_argument("--json", action="store_true", help="Emit structured JSON output strictly to stdout.")
    return parser


def _die(msg: str) -> int:
    sys.stderr.write(f"error: {msg}\n")
    return 2


def main(argv: Optional[List[str]] = None) -> int:
    args = build_parser().parse_args(argv)
    if args.prepare_workspace is not None:
        case_key, dest_str = args.prepare_workspace
        try:
            dest = prepare_workspace(case_key, Path(dest_str))
        except (ValueError, RuntimeError) as exc:
            return _die(str(exc))
        if args.json:
            sys.stdout.write(json.dumps({"case": case_key, "workspace": str(dest)}) + "\n")
        return 0
    if args.verify_fixtures:
        return run_verify_fixtures(as_json=args.json)
    if args.case is None:
        return _die("specify --verify-fixtures, --prepare-workspace, or --case (e1|c1|all)")
    case_norm = args.case.strip().lower()
    if case_norm != "all" and case_norm not in CASE_ALIASES:
        return _die(f"invalid --case '{args.case}' (expected e1, c1, or all)")
    if args.trials < 1:
        return _die(f"--trials must be >= 1 (got {args.trials})")
    try:
        binary = _resolve_binary(args.binary)
        baseline_path = Path(args.baseline) if args.baseline else None
        if baseline_path is not None:
            _load_baseline_map(baseline_path)
    except (ValueError, json.JSONDecodeError, OSError) as exc:
        return _die(str(exc))
    keep_artifacts = Path(args.keep_artifacts) if args.keep_artifacts else None
    return run_live_evals(
        case_norm, args.trials, binary, baseline_path,
        Path(args.out) if args.out else None, keep_artifacts, args.json,
    )


if __name__ == "__main__":
    raise SystemExit(main())
