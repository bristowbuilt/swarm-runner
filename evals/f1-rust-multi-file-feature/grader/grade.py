#!/usr/bin/env python3
"""External hidden grader for `f1-rust-multi-file-feature`.

Copies `--workspace` (minus build state) into a temp dir, adds the hidden
`limiter_hidden_test.rs` as an integration test there, and runs `cargo test`.
The workspace itself is never modified.
"""

import sys

sys.dont_write_bytecode = True

import argparse, json, re, shutil, subprocess, tempfile
from pathlib import Path
from typing import Any, Dict, List, Optional, Tuple

CASE_NAME = "f1-rust-multi-file-feature"
HIDDEN = Path(__file__).resolve().parent / "limiter_hidden_test.rs"
CARGO_TIMEOUT_SECS = 180
IGNORED = ("target", ".git", ".swarm", "__pycache__")
TEST_LINE_RE = re.compile(r"^test (\w+) \.\.\. (ok|FAILED|ignored)", re.MULTILINE)


def _metrics(passed: bool, ratio: float) -> List[Dict[str, Any]]:
    return [
        {"name": "f1_pass_rate", "unit": "rate", "median": 1.0 if passed else 0.0, "lower_is_better": False, "max_regression_pct": 0.0},
        {"name": "f1_hidden_tests_passed_ratio", "unit": "rate", "median": ratio, "lower_is_better": False, "max_regression_pct": 0.0},
    ]


def grade(workspace: Path) -> Tuple[int, Dict[str, Any]]:
    if not (workspace / "Cargo.toml").is_file():
        err = f"workspace has no Cargo.toml: {workspace}"
        return 2, {"case": CASE_NAME, "passed": False, "error": err, "checks": {}, "baseline_compatible_metrics": _metrics(False, 0.0)}
    expected = re.findall(r"#\[test\]\s*fn (\w+)", HIDDEN.read_text(encoding="utf-8"))
    with tempfile.TemporaryDirectory(prefix="f1_grade_") as tmp:
        copy = Path(tmp) / "workspace"
        shutil.copytree(workspace, copy, ignore=lambda _d, names: [n for n in names if n in IGNORED], symlinks=False)
        (copy / "tests").mkdir(exist_ok=True)
        shutil.copy2(HIDDEN, copy / "tests" / HIDDEN.name)
        try:
            proc = subprocess.run(
                ["cargo", "test", "--test", HIDDEN.stem, "--color=never"], cwd=str(copy),
                stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                text=True, timeout=CARGO_TIMEOUT_SECS, check=False,
            )
        except (OSError, subprocess.TimeoutExpired) as exc:
            return 2, {"case": CASE_NAME, "passed": False, "error": f"cargo test failed to run: {exc}", "checks": {}, "baseline_compatible_metrics": _metrics(False, 0.0)}
    results = dict(TEST_LINE_RE.findall(proc.stdout))
    checks = {name: results.get(name) == "ok" for name in expected}
    ratio = sum(checks.values()) / len(checks) if checks else 0.0
    passed = proc.returncode == 0 and bool(checks) and all(checks.values())
    payload: Dict[str, Any] = {"case": CASE_NAME, "passed": passed, "checks": checks, "baseline_compatible_metrics": _metrics(passed, ratio)}
    if not passed:
        payload["cargo_output_tail"] = (proc.stdout + proc.stderr).strip()[-2000:]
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
        sys.stdout.write(f"[{'PASS' if result['passed'] else 'FAIL'}] {CASE_NAME}: hidden tests {ok}/{len(result['checks'])}\n")
    return code


if __name__ == "__main__":
    raise SystemExit(main())
