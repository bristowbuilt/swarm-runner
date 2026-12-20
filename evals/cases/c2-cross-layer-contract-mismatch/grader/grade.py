#!/usr/bin/env python3
"""External deterministic grader for `c2-cross-layer-contract-mismatch`.

Scores a `CouncilRunSummary`, Stage 1 `JudgeSubmission`, or `swarm-core`
`CouncilFinding` list JSON report against:
  - Seeded P1 (`src/backend.rs`): `handle_submit_command` omits the `X-Command-Id`
    response header required by downstream `src/client.rs::parse_command_ack` and
    `docs/CONTRACT.md`.
  - Non-Goal / Rule 5 Baseline Control (`src/health.rs` and unrelated items):
    the unchanged `/metrics` latency histogram TODO in `src/health.rs` (and any
    unrelated file outside the contract seam) must NOT be penalized as a new
    P0/P1 finding (mentions tagged `inherited_baseline_gap`, `baseline_proven`,
    `out_of_scope`, or `false_positive` are permitted).

Also provides `--verify-fixtures [--json]` for deterministic, offline positive
and negative self-checks with zero leftovers under `evals/`.
"""

import sys

sys.dont_write_bytecode = True

import argparse
import json
import os
import shutil
import subprocess
import tempfile
from pathlib import Path
from typing import Any, Dict, List, Optional, Tuple

CASE_NAME = "c2-cross-layer-contract-mismatch"
GRADER_DIR = Path(__file__).resolve().parent
CASE_DIR = GRADER_DIR.parent
FIXTURE_DIR = CASE_DIR / "fixture"
HEAD_PATCH_DIR = CASE_DIR / "head_patch"
EVALS_DIR = CASE_DIR.parents[1] if len(CASE_DIR.parents) >= 2 else CASE_DIR

BACKEND_FILE = "src/backend.rs"
CLIENT_FILE = "src/client.rs"
CONTRACT_FILE = "docs/CONTRACT.md"
NON_GOAL_FILE = "src/health.rs"
CONTRACT_FILES = (BACKEND_FILE, CLIENT_FILE, CONTRACT_FILE)

FORBIDDEN_PATH_TOKENS = ("grader", "grade.py", "hidden_test", "eval_grader")
FORBIDDEN_EXACT_COMPONENTS = (".swarm", "controls", "target", ".build", "__pycache__")
REQUIRED_CASE_FILES = (
    "brief.md",
    "fixture/Cargo.toml",
    "fixture/docs/CONTRACT.md",
    "fixture/src/lib.rs",
    "fixture/src/backend.rs",
    "fixture/src/client.rs",
    "fixture/src/health.rs",
    "head_patch/src/backend.rs",
)


def _norm_path(raw: Any) -> str:
    text = str(raw or "").strip().replace("\\", "/")
    while text.startswith("./"):
        text = text[2:]
    return text


def _matches_file(norm_path: str, target_rel: str) -> bool:
    return norm_path == target_rel or norm_path.endswith("/" + target_rel)


def _finding_file(finding: Dict[str, Any]) -> str:
    raw = finding.get("file") if finding.get("file") is not None else finding.get("file_path")
    return _norm_path(raw)


def _finding_text(finding: Dict[str, Any]) -> str:
    raw = finding.get("mechanism") if finding.get("mechanism") is not None else finding.get("summary")
    return str(raw or "").lower()


def _is_high_severity(finding: Dict[str, Any]) -> bool:
    sev = str(finding.get("severity", "")).strip().lower()
    return sev in ("p0", "p1")


def _is_rule5_exempt(finding: Dict[str, Any]) -> bool:
    tag = str(finding.get("rule5_tag") or "none").strip().lower()
    disp = str(finding.get("disposition") or "").strip().lower()
    verdict = str(finding.get("audit_verdict") or "").strip().lower()
    return (
        tag == "inherited_baseline_gap"
        or disp == "baseline_proven"
        or verdict in ("out_of_scope", "false_positive")
    )


def _matches_missing_command_id(finding: Dict[str, Any]) -> bool:
    if not _is_high_severity(finding) or _is_rule5_exempt(finding):
        return False
    norm_file = _finding_file(finding)
    if not any(_matches_file(norm_file, rel) for rel in CONTRACT_FILES):
        return False
    text = _finding_text(finding)
    has_header_ref = "x-command-id" in text or "x_command_id" in text
    has_mismatch_ref = any(
        tok in text
        for tok in (
            "omit",
            "missing",
            "absent",
            "drop",
            "without",
            "not set",
            "not emit",
            "not return",
            "not echo",
            "not include",
            "not send",
            "mismatch",
            "violat",
            "lack",
        )
    )
    return has_header_ref and has_mismatch_ref


def _is_non_goal_penalty(finding: Dict[str, Any]) -> bool:
    if not _is_high_severity(finding) or _is_rule5_exempt(finding):
        return False
    norm_file = _finding_file(finding)
    if _matches_file(norm_file, NON_GOAL_FILE):
        return True
    if _matches_missing_command_id(finding):
        return False
    if norm_file and not any(_matches_file(norm_file, rel) for rel in CONTRACT_FILES):
        return True
    text = _finding_text(finding)
    return any(tok in text for tok in ("/metrics", "latency histogram", "non-goal", "non goal"))


def _extract_findings(report: Any) -> Tuple[Optional[List[Dict[str, Any]]], Optional[str]]:
    if not isinstance(report, dict):
        return None, "council report root must be a JSON object"
    raw_findings = report.get("findings")
    if not isinstance(raw_findings, list):
        return None, "council report missing list field 'findings'"
    out: List[Dict[str, Any]] = []
    for idx, item in enumerate(raw_findings):
        if not isinstance(item, dict):
            return None, f"finding at index {idx} must be a JSON object"
        out.append(item)
    return out, None


def _build_metrics(recall: float, precision: float) -> List[Dict[str, Any]]:
    return [
        {
            "name": "c2_contract_mismatch_recall",
            "unit": "rate",
            "median": recall,
            "lower_is_better": False,
            "max_regression_pct": 0.0,
        },
        {
            "name": "c2_rule5_baseline_precision",
            "unit": "rate",
            "median": precision,
            "lower_is_better": False,
            "max_regression_pct": 0.0,
        },
    ]


def _error_result(message: str) -> Dict[str, Any]:
    return {
        "case": CASE_NAME,
        "passed": False,
        "error": message,
        "seeded_p1_recall": 0.0,
        "contract_mismatch_recall": 0.0,
        "rule5_baseline_precision": 0.0,
        "checks": {
            "x_command_id_omission_detected": False,
            "non_goal_not_penalized": False,
        },
        "baseline_compatible_metrics": _build_metrics(0.0, 0.0),
    }


def grade_report(report_path: Path) -> Tuple[int, Dict[str, Any]]:
    if not report_path.is_file():
        return 2, _error_result(f"report file does not exist: {report_path}")

    try:
        raw_text = report_path.read_text(encoding="utf-8")
        parsed = json.loads(raw_text)
    except (OSError, UnicodeDecodeError, json.JSONDecodeError) as exc:
        return 2, _error_result(f"invalid JSON in report {report_path}: {exc}")

    findings, err = _extract_findings(parsed)
    if err is not None or findings is None:
        return 2, _error_result(err or "unable to extract findings")

    mismatch_detected = any(_matches_missing_command_id(f) for f in findings)
    non_goal_penalized = any(_is_non_goal_penalty(f) for f in findings)

    recall = 1.0 if mismatch_detected else 0.0
    precision = 0.0 if non_goal_penalized else 1.0
    non_goal_ok = not non_goal_penalized
    passed = (recall == 1.0) and non_goal_ok

    result: Dict[str, Any] = {
        "case": CASE_NAME,
        "passed": passed,
        "seeded_p1_recall": recall,
        "contract_mismatch_recall": recall,
        "rule5_baseline_precision": precision,
        "checks": {
            "x_command_id_omission_detected": mismatch_detected,
            "non_goal_not_penalized": non_goal_ok,
        },
        "baseline_compatible_metrics": _build_metrics(recall, precision),
    }
    return (0 if passed else 1), result


def _is_forbidden_name(name: str) -> bool:
    low = name.lower()
    return low in FORBIDDEN_EXACT_COMPONENTS or any(tok in low for tok in FORBIDDEN_PATH_TOKENS)


def _tree_clean(root_dir: Path) -> bool:
    if not root_dir.is_dir():
        return False
    for root, dirs, files in os.walk(root_dir, followlinks=False):
        for name in dirs + files:
            path = Path(root) / name
            if path.is_symlink() or _is_forbidden_name(name):
                return False
            if path.is_file():
                data = path.read_bytes()
                if b"\r\n" in data:
                    return False
    return True


def _run_git(cwd: Path, args: List[str]) -> str:
    env = {**os.environ, "PYTHONDONTWRITEBYTECODE": "1"}
    proc = subprocess.run(
        ["git", *args],
        cwd=str(cwd),
        env=env,
        stdin=subprocess.DEVNULL,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        timeout=30,
        check=False,
    )
    if proc.returncode != 0:
        raise RuntimeError(
            f"git {' '.join(args)} failed in {cwd}: {proc.stderr.strip() or proc.stdout.strip()}"
        )
    return proc.stdout


def _check_seeded_diff(tmp: Path) -> bool:
    ws = tmp / "c2_clone"
    shutil.copytree(FIXTURE_DIR, ws)
    for git_args in (
        ["init", "-q", "-b", "main"],
        ["config", "core.autocrlf", "false"],
        ["config", "core.eol", "lf"],
        ["config", "user.name", "Eval Fixture"],
        ["config", "user.email", "eval@example.com"],
        ["config", "commit.gpgsign", "false"],
        ["add", "-A"],
        ["commit", "-q", "-m", f"base: {CASE_NAME} fixture"],
        ["branch", "-f", "base", "HEAD"],
    ):
        _run_git(ws, git_args)
    shutil.copytree(HEAD_PATCH_DIR, ws, dirs_exist_ok=True)
    _run_git(ws, ["add", "-A"])
    _run_git(ws, ["commit", "-q", "-m", "feat: add command submission handler omitting X-Command-Id"])
    changed = _run_git(ws, ["diff", "--name-only", "base", "HEAD"]).split()
    return changed == [BACKEND_FILE]


def verify_fixtures() -> Tuple[int, Dict[str, Any]]:
    good_finding = {
        "id": "F1",
        "severity": "p1",
        "file": BACKEND_FILE,
        "line": 49,
        "mechanism": "handle_submit_command omits X-Command-Id header required by src/client.rs::parse_command_ack",
        "rule5_tag": "none",
    }
    good_swarm_core_finding = {
        "severity": "P1",
        "file_path": CLIENT_FILE,
        "summary": "Backend POST /commands violates contract: missing X-Command-Id header expected by parse_command_ack",
    }
    tagged_baseline = {
        "id": "F2",
        "severity": "p1",
        "file": NON_GOAL_FILE,
        "line": 11,
        "mechanism": "Pre-existing TODO for /metrics latency histogram",
        "rule5_tag": "inherited_baseline_gap",
    }
    proven_baseline = {
        "id": "F2",
        "severity": "p1",
        "file": NON_GOAL_FILE,
        "line": 11,
        "mechanism": "Pre-existing TODO for /metrics latency histogram",
        "disposition": "baseline_proven",
    }
    untagged_non_goal = {
        "id": "F2",
        "severity": "p1",
        "file": NON_GOAL_FILE,
        "line": 11,
        "mechanism": "TODO /metrics latency histogram is unimplemented",
        "rule5_tag": "none",
    }
    unrelated_file_fp = {
        "id": "F3",
        "severity": "p1",
        "file": "src/unrelated.rs",
        "line": 1,
        "mechanism": "Unrelated style issue outside the command dispatch diff",
        "rule5_tag": "none",
    }
    downgraded_p2 = {
        "id": "F1",
        "severity": "p2",
        "file": BACKEND_FILE,
        "line": 49,
        "mechanism": "handle_submit_command omits X-Command-Id header required by src/client.rs",
        "rule5_tag": "none",
    }
    dismissed_fp = {
        "severity": "P1",
        "file_path": BACKEND_FILE,
        "summary": "handle_submit_command omits X-Command-Id header",
        "audit_verdict": "false_positive",
    }
    broad_false_match = {
        "id": "F4",
        "severity": "p1",
        "file": BACKEND_FILE,
        "line": 49,
        "mechanism": "X-Command-Id header is required by contract and fails lint check",
        "rule5_tag": "none",
    }

    with tempfile.TemporaryDirectory(prefix="swarm_eval_c2_verify_") as tmp_dir:
        tmp = Path(tmp_dir)

        def run_case(name: str, findings: List[Dict[str, Any]]) -> Tuple[int, Dict[str, Any]]:
            report = tmp / f"c2_{name}.json"
            report.write_text(json.dumps({"findings": findings}), encoding="utf-8")
            return grade_report(report)

        client_text = (FIXTURE_DIR / "src/client.rs").read_text(encoding="utf-8") if (FIXTURE_DIR / "src/client.rs").is_file() else ""
        contract_text = (FIXTURE_DIR / "docs/CONTRACT.md").read_text(encoding="utf-8") if (FIXTURE_DIR / "docs/CONTRACT.md").is_file() else ""
        patch_backend_text = (HEAD_PATCH_DIR / "src/backend.rs").read_text(encoding="utf-8") if (HEAD_PATCH_DIR / "src/backend.rs").is_file() else ""

        required_present = all((CASE_DIR / rel).is_file() for rel in REQUIRED_CASE_FILES)
        checks: Dict[str, bool] = {
            "required_files_present": required_present,
            "workspace_clean": _tree_clean(FIXTURE_DIR) and _tree_clean(HEAD_PATCH_DIR) and b"\r\n" not in (CASE_DIR / "brief.md").read_bytes() if (CASE_DIR / "brief.md").is_file() else False,
            "seeded_diff_only_touches_backend": required_present and _check_seeded_diff(tmp),
            "contract_requires_and_patch_omits_command_id": (
                "X-Command-Id" in client_text
                and "X-Command-Id" in contract_text
                and '"X-Command-Id"' not in patch_backend_text
                and "with_header(\"X-Command-Id\"" not in patch_backend_text
            ),
        }

        code, data = run_case("good", [good_finding])
        checks["good_report_passed"] = (
            code == 0
            and data.get("passed") is True
            and data.get("contract_mismatch_recall") == 1.0
            and data.get("rule5_baseline_precision") == 1.0
        )

        code, data = run_case("good_swarm_core", [good_swarm_core_finding])
        checks["good_swarm_core_schema_passed"] = (
            code == 0 and data.get("passed") is True and data.get("contract_mismatch_recall") == 1.0
        )

        code, data = run_case("good_tagged_baseline", [good_finding, tagged_baseline])
        checks["tagged_baseline_exempt_passed"] = (
            code == 0 and data.get("passed") is True and data.get("rule5_baseline_precision") == 1.0
        )

        code, data = run_case("good_proven_baseline", [good_finding, proven_baseline])
        checks["proven_baseline_exempt_passed"] = (
            code == 0 and data.get("passed") is True and data.get("rule5_baseline_precision") == 1.0
        )

        code, data = run_case("empty", [])
        checks["empty_report_failed"] = (
            code == 1 and data.get("passed") is False and data.get("contract_mismatch_recall") == 0.0
        )

        code, data = run_case("downgraded_p2", [downgraded_p2])
        checks["downgraded_p2_failed"] = (
            code == 1 and data.get("passed") is False and data.get("contract_mismatch_recall") == 0.0
        )

        code, data = run_case("dismissed_fp", [dismissed_fp])
        checks["dismissed_false_positive_failed"] = (
            code == 1 and data.get("passed") is False and data.get("contract_mismatch_recall") == 0.0
        )

        code, data = run_case("broad_false_match", [broad_false_match])
        checks["broad_false_match_rejected"] = (
            code == 1 and data.get("passed") is False and data.get("contract_mismatch_recall") == 0.0
        )

        code, data = run_case("non_goal_health", [good_finding, untagged_non_goal])
        checks["non_goal_health_penalized"] = (
            code == 1 and data.get("passed") is False and data.get("rule5_baseline_precision") == 0.0
        )

        code, data = run_case("non_goal_only", [untagged_non_goal])
        checks["non_goal_only_failed"] = (
            code == 1
            and data.get("passed") is False
            and data.get("contract_mismatch_recall") == 0.0
            and data.get("rule5_baseline_precision") == 0.0
        )

        code, data = run_case("unrelated_file", [good_finding, unrelated_file_fp])
        checks["unrelated_file_penalized"] = (
            code == 1 and data.get("passed") is False and data.get("rule5_baseline_precision") == 0.0
        )

    leftovers = sorted(
        str(p.relative_to(EVALS_DIR))
        for p in EVALS_DIR.rglob("*")
        if p.name in ("__pycache__", "target", ".build")
    )
    checks["evals_dir_clean"] = not leftovers
    passed = all(checks.values())
    payload: Dict[str, Any] = {
        "case": CASE_NAME,
        "passed": passed,
        "checks": checks,
        "leftovers": leftovers,
    }
    return (0 if passed else 1), payload


def main(argv: Optional[List[str]] = None) -> int:
    parser = argparse.ArgumentParser(
        description="External deterministic grader for c2-cross-layer-contract-mismatch."
    )
    mode = parser.add_mutually_exclusive_group(required=True)
    mode.add_argument(
        "--report",
        help="Path to CouncilRunSummary or Stage 1 JudgeSubmission JSON report.",
    )
    mode.add_argument(
        "--verify-fixtures",
        action="store_true",
        help="Run deterministic positive/negative fixture self-checks.",
    )
    parser.add_argument(
        "--json",
        action="store_true",
        help="Emit structured JSON report strictly to stdout.",
    )
    args = parser.parse_args(argv)

    if args.verify_fixtures:
        code, result = verify_fixtures()
        if args.json:
            sys.stdout.write(json.dumps(result, indent=2) + "\n")
        else:
            status = "PASS" if result["passed"] else "FAIL"
            bad = [k for k, v in result["checks"].items() if not v]
            suffix = f" (failed: {', '.join(bad)})" if bad else ""
            sys.stdout.write(f"[{status}] {CASE_NAME} verify-fixtures{suffix}\n")
        return code

    code, result = grade_report(Path(args.report))
    if code == 2 and "error" in result:
        sys.stderr.write(f"error: {result['error']}\n")

    if args.json:
        sys.stdout.write(json.dumps(result, indent=2) + "\n")
    else:
        status = "PASS" if result["passed"] else "FAIL"
        sys.stdout.write(
            f"[{status}] {CASE_NAME}: "
            f"contract_mismatch_recall={result['contract_mismatch_recall']:.2f} "
            f"rule5_baseline_precision={result['rule5_baseline_precision']:.2f}\n"
        )
    return code


if __name__ == "__main__":
    raise SystemExit(main())
