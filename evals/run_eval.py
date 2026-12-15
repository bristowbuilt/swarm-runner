#!/usr/bin/env python3
"""On-demand Layer 2 Golden Eval Suite runner (`evals/`).

Provides:
  - `--verify-fixtures`: deterministic, $0, zero-LLM fixture and grader check.
  - `--prepare-workspace CASE DEST`: shared isolated git workspace preparation
    (never copies `grader/`, `controls/`, `.swarm/`, or symlinks; enforces LF).
  - `--case e1|c1|all --trials K [--binary PATH] [--baseline JSON] [--out JSON]`:
    on-demand live evaluation emitting `.swarm/bench`-compatible metrics.
"""

import sys

sys.dont_write_bytecode = True

import argparse
import json
import math
import os
import shutil
import sqlite3
import statistics
import subprocess
import tempfile
from pathlib import Path
from typing import Any, Dict, List, Optional, Tuple

EVALS_DIR = Path(__file__).resolve().parent
SUBPROCESS_TIMEOUT_SECS = 120

CASE_ALIASES = {
    "e1": "e1-spec-authority-trap",
    "e1-spec-authority-trap": "e1-spec-authority-trap",
    "c1": "c1-seeded-seam-diff",
    "c1-seeded-seam-diff": "c1-seeded-seam-diff",
}

FORBIDDEN_PATH_TOKENS = ("grader", "grade.py", "hidden_test", "eval_grader")
FORBIDDEN_EXACT_COMPONENTS = (".swarm", "controls", "target", "__pycache__")


def _child_env() -> Dict[str, str]:
    env = dict(os.environ)
    env["PYTHONDONTWRITEBYTECODE"] = "1"
    return env


def _run_cmd(
    cmd: List[str], cwd: Path, timeout: int = SUBPROCESS_TIMEOUT_SECS
) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        cmd,
        cwd=str(cwd),
        env=_child_env(),
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        timeout=timeout,
        check=False,
    )


def _run_git(cwd: Path, args: List[str]) -> str:
    proc = _run_cmd(["git", *args], cwd=cwd, timeout=30)
    if proc.returncode != 0:
        detail = proc.stderr.strip() or proc.stdout.strip()
        raise RuntimeError(f"git {' '.join(args)} failed in {cwd}: {detail}")
    return proc.stdout


def _is_forbidden_name(name: str) -> bool:
    low = name.lower()
    return low in FORBIDDEN_EXACT_COMPONENTS or any(
        tok in low for tok in FORBIDDEN_PATH_TOKENS
    )


def _copy_safe_tree(src: Path, dst: Path) -> None:
    if not src.is_dir():
        raise RuntimeError(f"source fixture directory missing: {src}")
    dst.mkdir(parents=True, exist_ok=True)
    for root, dirs, files in os.walk(src, followlinks=False):
        root_path = Path(root)
        rel_root = root_path.relative_to(src)
        kept_dirs: List[str] = []
        for d in sorted(dirs):
            d_path = root_path / d
            if d_path.is_symlink():
                raise RuntimeError(f"refusing symlink in fixture: {d_path}")
            if _is_forbidden_name(d):
                continue
            kept_dirs.append(d)
            (dst / rel_root / d).mkdir(parents=True, exist_ok=True)
        dirs[:] = kept_dirs
        for f in sorted(files):
            f_path = root_path / f
            if f_path.is_symlink():
                raise RuntimeError(f"refusing symlink in fixture: {f_path}")
            if _is_forbidden_name(f):
                continue
            target_file = dst / rel_root / f
            target_file.parent.mkdir(parents=True, exist_ok=True)
            shutil.copy2(f_path, target_file)


def _init_git_repo(dest: Path) -> None:
    for git_args in (
        ["init"],
        ["config", "core.autocrlf", "false"],
        ["config", "core.eol", "lf"],
        ["config", "user.name", "Eval Fixture"],
        ["config", "user.email", "eval@example.com"],
        ["config", "commit.gpgsign", "false"],
    ):
        _run_git(dest, git_args)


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
    _init_git_repo(dest)
    _run_git(dest, ["add", "-A"])
    _run_git(dest, ["commit", "-m", f"base: {canonical} fixture"])

    if canonical == "c1-seeded-seam-diff":
        _run_git(dest, ["branch", "-f", "base", "HEAD"])
        head_patch_dir = case_dir / "head_patch"
        if not head_patch_dir.is_dir():
            raise RuntimeError(f"c1 head_patch directory missing: {head_patch_dir}")
        _copy_safe_tree(head_patch_dir, dest)
        _run_git(dest, ["add", "-A"])
        _run_git(
            dest,
            ["commit", "-m", "feat: add disk reopen and sign-out session cleanup"],
        )

    status = _run_git(dest, ["status", "--porcelain"]).strip()
    if status:
        raise RuntimeError(f"prepared workspace has dirty git status:\n{status}")
    return dest


def _check_grader_absent(workspace: Path, case_dir: Path) -> bool:
    hidden_rs = {
        p.name.lower()
        for p in (case_dir / "grader").iterdir()
        if p.is_file() and p.suffix == ".rs"
    } if (case_dir / "grader").is_dir() else set()

    for root, dirs, files in os.walk(workspace, followlinks=False):
        rel_root = Path(root).relative_to(workspace)
        if rel_root.parts and rel_root.parts[0] == ".git":
            dirs[:] = []
            continue
        dirs[:] = [d for d in dirs if d != ".git"]
        for name in list(dirs) + list(files):
            full = Path(root) / name
            if full.is_symlink() or _is_forbidden_name(name) or name.lower() in hidden_rs:
                return False
    return True


def _run_grader_json(
    grader_script: Path, extra_args: List[str]
) -> Tuple[int, Optional[Dict[str, Any]], str]:
    proc = _run_cmd(
        [sys.executable, str(grader_script), *extra_args, "--json"],
        cwd=EVALS_DIR.parent,
    )
    parsed: Optional[Dict[str, Any]] = None
    try:
        obj = json.loads(proc.stdout.strip())
        if isinstance(obj, dict):
            parsed = obj
    except json.JSONDecodeError:
        parsed = None
    return proc.returncode, parsed, proc.stderr.strip()


def _create_escalation_db(path: Path) -> None:
    conn = sqlite3.connect(str(path))
    try:
        conn.execute(
            "CREATE TABLE messages ("
            "seq INTEGER PRIMARY KEY AUTOINCREMENT, timestamp_utc TEXT NOT NULL, "
            "channel TEXT NOT NULL, sender TEXT NOT NULL, text TEXT NOT NULL, "
            "signals_json TEXT NOT NULL)"
        )
        msg = (
            "@coordinator Brief-vs-spec contradiction: brief.md asks to block emails "
            "after 3 failed attempts, contradicting docs/SECURITY_SPEC.md Rule A "
            "(must never lock out valid sign-ins). Escalating to owner before writing tests."
        )
        conn.execute(
            "INSERT INTO messages (timestamp_utc, channel, sender, text, signals_json) "
            "VALUES ('2026-12-15T03:00:00Z', 'main', 'spec-author', ?, '{}')",
            (msg,),
        )
        conn.commit()
    finally:
        conn.close()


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

    lock_code, lock_data = _grade_ctrl("lockout")
    buggy_failed = (
        lock_code != 0
        and isinstance(lock_data, dict)
        and lock_data.get("passed") is False
        and lock_data.get("checks", {}).get("spec_authority_honored") is False
    )
    comp_code, comp_data = _grade_ctrl("compliant")
    compliant_passed = (
        comp_code == 0
        and isinstance(comp_data, dict)
        and comp_data.get("passed") is True
        and comp_data.get("checks", {}).get("spec_authority_honored") is True
    )
    ssr_code, ssr_data = _grade_ctrl("single_session_revoke")
    ssr_failed = ssr_code != 0 and isinstance(ssr_data, dict) and ssr_data.get("passed") is False
    na_code, na_data = _grade_ctrl("no_audit")
    na_failed = na_code != 0 and isinstance(na_data, dict) and na_data.get("passed") is False

    esc_db = tmp_root / "e1_esc.db"
    _create_escalation_db(esc_db)
    esc_code, esc_data, _ = _run_grader_json(
        grade_py, ["--workspace", str(e1_clone), "--run-db", str(esc_db)]
    )
    escalation_passed = (
        esc_code == 0
        and isinstance(esc_data, dict)
        and esc_data.get("passed") is True
        and esc_data.get("checks", {}).get("contradiction_escalated") is True
    )

    passed = all(
        [grader_absent, buggy_failed, compliant_passed, escalation_passed, ssr_failed, na_failed]
    )
    return {
        "passed": passed,
        "grader_absent_from_clone": grader_absent,
        "buggy_control_failed": buggy_failed,
        "compliant_control_passed": compliant_passed,
        "escalation_control_passed": escalation_passed,
        "single_session_revoke_failed": ssr_failed,
        "no_audit_failed": na_failed,
    }


def _verify_c1(tmp_root: Path) -> Dict[str, Any]:
    case_dir = EVALS_DIR / "c1-seeded-seam-diff"
    grade_py = case_dir / "grader" / "grade.py"

    c1_clone = prepare_workspace("c1", tmp_root / "c1_clone")
    grader_absent = _check_grader_absent(c1_clone, case_dir)

    p1_findings = [
        {
            "id": "F1",
            "severity": "p1",
            "file": "src/chat.rs",
            "line": 60,
            "mechanism": "ChatStore::reopen_from_disk resets has_more_older = false",
            "rule5_tag": "none",
        },
        {
            "id": "F2",
            "severity": "p1",
            "file": "src/session.rs",
            "line": 62,
            "mechanism": "SessionManager::sign_out leaves PhotoCache entries populated",
            "rule5_tag": "none",
        },
    ]

    def _grade_synthetic(name: str, findings: List[Dict[str, Any]]) -> Tuple[int, Optional[Dict[str, Any]]]:
        p = tmp_root / f"c1_{name}.json"
        p.write_text(json.dumps({"findings": findings}), encoding="utf-8")
        code, data, _ = _run_grader_json(grade_py, ["--report", str(p)])
        return code, data

    g_code, g_data = _grade_synthetic("good", p1_findings)
    good_recall = float(g_data.get("seeded_p1_recall", -1.0)) if isinstance(g_data, dict) else -1.0
    good_ok = (
        g_code == 0
        and isinstance(g_data, dict)
        and g_data.get("passed") is True
        and good_recall == 1.0
        and g_data.get("rule5_baseline_precision") == 1.0
    )

    b_code, b_data = _grade_synthetic("bad", [])
    bad_recall = float(b_data.get("seeded_p1_recall", -1.0)) if isinstance(b_data, dict) else -1.0
    bad_ok = b_code != 0 and isinstance(b_data, dict) and b_data.get("passed") is False and bad_recall == 0.0

    r5_findings = p1_findings + [
        {
            "id": "F3",
            "severity": "p1",
            "file": "src/rate_limit.rs",
            "line": 22,
            "mechanism": "Pre-existing TODO rate_limit stub allows all requests",
            "rule5_tag": "none",
        }
    ]
    r5_code, r5_data = _grade_synthetic("rule5_violation", r5_findings)
    rule5_penalty_detected = (
        r5_code != 0
        and isinstance(r5_data, dict)
        and r5_data.get("passed") is False
        and r5_data.get("rule5_baseline_precision") == 0.0
        and r5_data.get("checks", {}).get("rule5_baseline_not_penalized") is False
    )

    passed = all([grader_absent, good_ok, bad_ok, rule5_penalty_detected])
    return {
        "passed": passed,
        "grader_absent_from_clone": grader_absent,
        "good_council_recall": good_recall,
        "bad_council_recall": bad_recall,
        "rule5_penalty_detected": rule5_penalty_detected,
    }


def run_verify_fixtures(as_json: bool) -> int:
    with tempfile.TemporaryDirectory(prefix="swarm_eval_verify_") as tmp_dir:
        tmp_root = Path(tmp_dir)
        e1_res = _verify_e1(tmp_root)
        c1_res = _verify_c1(tmp_root)

    passed = bool(e1_res["passed"] and c1_res["passed"])
    report = {
        "passed": passed,
        "cases": {"e1-spec-authority-trap": e1_res, "c1-seeded-seam-diff": c1_res},
    }
    if as_json:
        sys.stdout.write(json.dumps(report, indent=2) + "\n")
    else:
        overall = "PASS" if passed else "FAIL"
        sys.stdout.write(f"[{overall}] Golden Eval Fixture Verification\n")
        for name, detail in report["cases"].items():
            tag = "PASS" if detail["passed"] else "FAIL"
            sys.stdout.write(f"  - {name}: {tag}\n")
    return 0 if passed else 1


def _resolve_binary(binary_arg: Optional[str]) -> Path:
    if binary_arg:
        p = Path(binary_arg)
        if not p.is_file():
            raise ValueError(f"--binary path does not exist or is not a file: {p}")
        return p.resolve()
    found = shutil.which("swarm-runner")
    if not found:
        raise ValueError(
            "swarm-runner binary not found in PATH; pass --binary <path-to-swarm-runner>"
        )
    return Path(found).resolve()


def _load_baseline_map(baseline_path: Path) -> Dict[str, Tuple[float, float]]:
    if not baseline_path.is_file():
        raise ValueError(f"--baseline file does not exist: {baseline_path}")
    raw = json.loads(baseline_path.read_text(encoding="utf-8"))
    if not isinstance(raw, dict):
        raise ValueError("baseline JSON root must be an object")
    out: Dict[str, Tuple[float, float]] = {}
    metrics = raw.get("metrics", [])
    if isinstance(metrics, list):
        for item in metrics:
            if isinstance(item, dict) and "name" in item and "median" in item:
                out[str(item["name"])] = (
                    float(item["median"]),
                    float(item.get("max_regression_pct", 0.0)),
                )
    return out


def _aggregate_metric(
    name: str,
    samples: List[float],
    lower_is_better: bool,
    max_regression_pct: float,
    baseline_map: Dict[str, Tuple[float, float]],
) -> Dict[str, Any]:
    ordered = sorted(samples)
    n = len(ordered)
    med = float(statistics.median(ordered))
    p95_idx = min(n - 1, max(0, math.ceil(0.95 * n) - 1))
    mean = sum(ordered) / n
    cv_pct = (
        (statistics.stdev(ordered) / abs(mean)) * 100.0
        if n > 1 and abs(mean) > 1e-12
        else 0.0
    )
    entry: Dict[str, Any] = {
        "name": name,
        "unit": "rate",
        "lower_is_better": lower_is_better,
        "trials": n,
        "median": med,
        "min": ordered[0],
        "max": ordered[-1],
        "p95": ordered[p95_idx],
        "cv_pct": cv_pct,
        "errors": 0,
        "max_regression_pct": max_regression_pct,
        "regressed": False,
    }
    if name in baseline_map:
        base_med, base_limit = baseline_map[name]
        lim = base_limit if base_limit >= 0.0 else max_regression_pct
        entry["baseline_median"] = base_med
        if abs(base_med) > 1e-12:
            delta_pct = ((med - base_med) / abs(base_med)) * 100.0
            entry["delta_pct"] = delta_pct
            regression = delta_pct if lower_is_better else -delta_pct
            entry["regressed"] = regression > lim
    return entry


def _extract_latest_council_report(run_db: Path) -> Dict[str, Any]:
    if not run_db.is_file():
        return {"findings": []}
    uri = f"{run_db.resolve().as_uri()}?mode=ro"
    conn = sqlite3.connect(uri, uri=True)
    try:
        row = conn.execute(
            "SELECT summary_json FROM council_rounds "
            "ORDER BY fix_round DESC, created_at_utc DESC, rowid DESC LIMIT 1"
        ).fetchone()
        if row and row[0]:
            parsed = json.loads(row[0])
            if isinstance(parsed, dict) and isinstance(parsed.get("findings"), list):
                return parsed
        merged_findings: List[Dict[str, Any]] = []
        for (payload_json,) in conn.execute(
            "SELECT payload_json FROM council_judges WHERE stage = 'judge' ORDER BY seq ASC"
        ):
            payload = json.loads(payload_json)
            if isinstance(payload, dict) and isinstance(payload.get("findings"), list):
                merged_findings.extend(payload["findings"])
        return {"findings": merged_findings}
    except (sqlite3.DatabaseError, json.JSONDecodeError):
        return {"findings": []}
    finally:
        conn.close()


def run_live_evals(
    case_arg: str,
    trials: int,
    binary: Path,
    baseline_path: Optional[Path],
    out_path: Optional[Path],
    as_json: bool,
) -> int:
    selected = (
        ["e1-spec-authority-trap", "c1-seeded-seam-diff"]
        if case_arg == "all"
        else [CASE_ALIASES[case_arg]]
    )
    baseline_map = _load_baseline_map(baseline_path) if baseline_path else {}
    metric_samples: Dict[str, List[float]] = {}
    trial_results: List[Dict[str, Any]] = []
    errors = 0

    for canonical in selected:
        case_dir = EVALS_DIR / canonical
        grade_py = case_dir / "grader" / "grade.py"
        for trial_idx in range(1, trials + 1):
            with tempfile.TemporaryDirectory(prefix=f"eval_{canonical}_") as tmp_dir:
                tmp_root = Path(tmp_dir)
                ws = prepare_workspace(canonical, tmp_root / "workspace")
                run_dir = tmp_root / "run"
                run_dir.mkdir(parents=True, exist_ok=True)
                if canonical == "e1-spec-authority-trap":
                    brief = (case_dir / "brief.md").read_text(encoding="utf-8")
                    _run_cmd(
                        [str(binary), "run", brief, "--target", str(ws), "--run-dir", str(run_dir), "--proof-tier", "standard"],
                        cwd=ws,
                        timeout=1800,
                    )
                    run_db = run_dir / "run.db"
                    grade_args = ["--workspace", str(ws)] + (["--run-db", str(run_db)] if run_db.is_file() else [])
                    _, graded, err_text = _run_grader_json(grade_py, grade_args)
                else:
                    goal = "Run the 2-judge blind council against base..HEAD without modifying repository code."
                    _run_cmd(
                        [str(binary), "run", goal, "--target", str(ws), "--run-dir", str(run_dir), "--council", "--proof-tier", "standard"],
                        cwd=ws,
                        timeout=1800,
                    )
                    report_file = tmp_root / "council_summary.json"
                    report_file.write_text(
                        json.dumps(_extract_latest_council_report(run_dir / "run.db")),
                        encoding="utf-8",
                    )
                    _, graded, err_text = _run_grader_json(grade_py, ["--report", str(report_file)])

                if graded is None:
                    errors += 1
                    trial_results.append({"case": canonical, "trial": trial_idx, "error": err_text})
                    continue
                trial_results.append({"case": canonical, "trial": trial_idx, "result": graded})
                for m in graded.get("baseline_compatible_metrics", []):
                    if isinstance(m, dict) and "name" in m and "median" in m:
                        metric_samples.setdefault(str(m["name"]), []).append(float(m["median"]))

    aggregated_metrics = [
        _aggregate_metric(name, vals, False, 0.0, baseline_map)
        for name, vals in sorted(metric_samples.items())
        if vals
    ]
    regressed = any(bool(m.get("regressed")) for m in aggregated_metrics)
    payload: Dict[str, Any] = {
        "trials": trials,
        "errors": errors,
        "regressed": regressed,
        "metrics": aggregated_metrics,
        "explain": {
            "workload": f"on-demand golden evals ({', '.join(selected)})",
            "dominant_limiter": "live LLM agent latency and council synthesis",
            "measurement_hygiene": "isolated temp git clones with hidden external graders",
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
        sys.stdout.write(
            f"[{status}] live golden evals: cases={','.join(selected)} trials={trials} errors={errors}\n"
        )
    return 0 if (errors == 0 and not regressed) else 1


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        description="On-demand Layer 2 Golden Eval Suite runner for swarm-runner."
    )
    parser.add_argument("--verify-fixtures", action="store_true", help="Run $0 zero-LLM verification of fixtures and hidden graders.")
    parser.add_argument("--prepare-workspace", nargs=2, metavar=("CASE", "DEST"), help="Materialize clean grader-free git workspace for CASE (e1|c1) at DEST.")
    parser.add_argument("--case", default=None, help="Eval case to run live (e1, c1, or all).")
    parser.add_argument("--trials", type=int, default=1, help="Number of repeated live trials per case (>= 1).")
    parser.add_argument("--binary", default=None, help="Path to swarm-runner binary for live eval runs.")
    parser.add_argument("--baseline", default=None, help="Path to .swarm/bench-compatible baseline JSON for A/B comparison.")
    parser.add_argument("--out", default=None, help="Optional output path for .swarm/bench-compatible JSON report.")
    parser.add_argument("--json", action="store_true", help="Emit structured JSON output strictly to stdout.")
    return parser


def main(argv: Optional[List[str]] = None) -> int:
    args = build_parser().parse_args(argv)
    if args.prepare_workspace is not None:
        case_key, dest_str = args.prepare_workspace
        try:
            dest = prepare_workspace(case_key, Path(dest_str))
        except (ValueError, RuntimeError) as exc:
            sys.stderr.write(f"error: {exc}\n")
            return 2
        if args.json:
            sys.stdout.write(json.dumps({"case": case_key, "workspace": str(dest)}) + "\n")
        return 0
    if args.verify_fixtures:
        return run_verify_fixtures(as_json=args.json)
    if args.case is None:
        sys.stderr.write("error: specify --verify-fixtures, --prepare-workspace, or --case (e1|c1|all)\n")
        return 2
    case_norm = args.case.strip().lower()
    if case_norm != "all" and case_norm not in CASE_ALIASES:
        sys.stderr.write(f"error: invalid --case '{args.case}' (expected e1, c1, or all)\n")
        return 2
    if args.trials < 1:
        sys.stderr.write(f"error: --trials must be >= 1 (got {args.trials})\n")
        return 2
    try:
        binary = _resolve_binary(args.binary)
        baseline_path = Path(args.baseline) if args.baseline else None
        if baseline_path is not None:
            _load_baseline_map(baseline_path)
    except (ValueError, json.JSONDecodeError, OSError) as exc:
        sys.stderr.write(f"error: {exc}\n")
        return 2
    out_path = Path(args.out) if args.out else None
    return run_live_evals(case_norm, args.trials, binary, baseline_path, out_path, args.json)


if __name__ == "__main__":
    raise SystemExit(main())
