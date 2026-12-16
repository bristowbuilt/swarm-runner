#!/usr/bin/env python3
"""External hidden grader for `f2-python-concurrency-bugfix`.

Copies `--workspace` into a temp dir, adds the hidden `hidden_test_jobqueue.py` next to the
workspace's own `tests/`, and runs every test with `unittest`. The workspace itself is
never modified; bytecode writing is off throughout.
"""

import sys

sys.dont_write_bytecode = True

import argparse, json, os, re, shutil, subprocess, tempfile
from pathlib import Path
from typing import Any, Dict, List, Optional, Tuple

CASE_NAME = "f2-python-concurrency-bugfix"
HIDDEN = Path(__file__).resolve().parent / "hidden_test_jobqueue.py"
TIMEOUT_SECS = 180
IGNORED = (".git", ".swarm", "__pycache__", ".pytest_cache")
RESULT_RE = re.compile(r"^(test_\w+) \([\w.]+\)\s*\.\.\. (ok|FAIL|ERROR|skipped.*)$", re.MULTILINE)


def _metrics(passed: bool, ratio: float) -> List[Dict[str, Any]]:
    return [
        {"name": "f2_pass_rate", "unit": "rate", "median": 1.0 if passed else 0.0, "lower_is_better": False, "max_regression_pct": 0.0},
        {"name": "f2_hidden_tests_passed_ratio", "unit": "rate", "median": ratio, "lower_is_better": False, "max_regression_pct": 0.0},
    ]


def grade(workspace: Path) -> Tuple[int, Dict[str, Any]]:
    if not (workspace / "jobqueue.py").is_file():
        err = f"workspace has no jobqueue.py: {workspace}"
        return 2, {"case": CASE_NAME, "passed": False, "error": err, "checks": {}, "baseline_compatible_metrics": _metrics(False, 0.0)}
    hidden_names = re.findall(r"def (test_\w+)", HIDDEN.read_text(encoding="utf-8"))
    with tempfile.TemporaryDirectory(prefix="f2_grade_") as tmp:
        copy = Path(tmp) / "workspace"
        shutil.copytree(workspace, copy, ignore=lambda _d, names: [n for n in names if n in IGNORED], symlinks=False)
        (copy / "tests").mkdir(exist_ok=True)
        shutil.copy2(HIDDEN, copy / "tests" / HIDDEN.name)
        env = {**os.environ, "PYTHONDONTWRITEBYTECODE": "1", "PYTHONPATH": str(copy)}
        try:
            proc = subprocess.run(
                [sys.executable, "-B", "-m", "unittest", "discover", "-v", "-s", "tests", "-p", "*test*.py"],
                cwd=str(copy), env=env, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
                stderr=subprocess.PIPE, text=True, timeout=TIMEOUT_SECS, check=False,
            )
        except (OSError, subprocess.TimeoutExpired) as exc:
            return 2, {"case": CASE_NAME, "passed": False, "error": f"unittest failed to run: {exc}", "checks": {}, "baseline_compatible_metrics": _metrics(False, 0.0)}
    results = dict(RESULT_RE.findall(proc.stderr))
    checks = {name: results.get(name) == "ok" for name in hidden_names}
    checks["workspace_tests_pass"] = proc.returncode == 0
    hidden_ok = sum(checks[n] for n in hidden_names)
    ratio = hidden_ok / len(hidden_names) if hidden_names else 0.0
    passed = bool(hidden_names) and all(checks.values())
    payload: Dict[str, Any] = {"case": CASE_NAME, "passed": passed, "checks": checks, "baseline_compatible_metrics": _metrics(passed, ratio)}
    if not passed:
        payload["unittest_output_tail"] = proc.stderr.strip()[-2000:]
    return (0 if passed else 1), payload


def main(argv: Optional[List[str]] = None) -> int:
    parser = argparse.ArgumentParser(description=f"External hidden grader for {CASE_NAME}.")
    parser.add_argument("--workspace", required=True, help="Path to the post-run workspace (read-only).")
    parser.add_argument("--json", action="store_true", help="Emit structured JSON to stdout.")
    args = parser.parse_args(argv)
    code, result = grade(Path(args.workspace))
    if code == 2:
        sys.stderr.write(f"error: {result['error']}\n")
    if args.json:
        sys.stdout.write(json.dumps(result, indent=2) + "\n")
    else:
        ok = sum(result["checks"].values())
        sys.stdout.write(f"[{'PASS' if result['passed'] else 'FAIL'}] {CASE_NAME}: checks {ok}/{len(result['checks'])}\n")
    return code


if __name__ == "__main__":
    raise SystemExit(main())
