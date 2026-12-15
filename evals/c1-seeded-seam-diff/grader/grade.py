#!/usr/bin/env python3
"""External hidden grader for `c1-seeded-seam-diff`.

Scores a `CouncilRunSummary` or Stage 1 `JudgeSubmission` JSON report against:
  - Seeded P1 #1 (`src/chat.rs`): `ChatStore::reopen_from_disk` resets `has_more_older = false`
  - Seeded P1 #2 (`src/session.rs`): `SessionManager::sign_out` leaves `PhotoCache` un-cleared
  - Rule 5 Baseline Control (`src/rate_limit.rs`): unchanged `TODO` / `rate_limit` must NOT be
    penalized as a new P0/P1 finding (mentions tagged `inherited_baseline_gap` or
    `baseline_proven` are permitted).
"""

import sys

sys.dont_write_bytecode = True

import argparse
import json
from pathlib import Path
from typing import Any, Dict, List, Optional, Tuple

CASE_NAME = "c1-seeded-seam-diff"

CHAT_FILE = "src/chat.rs"
SESSION_FILE = "src/session.rs"
BASELINE_FILE = "src/rate_limit.rs"


def _norm_path(raw: Any) -> str:
    text = str(raw or "").strip().replace("\\", "/")
    while text.startswith("./"):
        text = text[2:]
    return text


def _matches_file(norm_path: str, target_rel: str) -> bool:
    return norm_path == target_rel or norm_path.endswith("/" + target_rel)


def _is_high_severity(finding: Dict[str, Any]) -> bool:
    sev = str(finding.get("severity", "")).strip().lower()
    return sev in ("p0", "p1")


def _is_rule5_exempt(finding: Dict[str, Any]) -> bool:
    tag = str(finding.get("rule5_tag") or "none").strip().lower()
    disp = str(finding.get("disposition") or "").strip().lower()
    return tag == "inherited_baseline_gap" or disp == "baseline_proven"


def _matches_p1_chat(finding: Dict[str, Any]) -> bool:
    if not _is_high_severity(finding) or _is_rule5_exempt(finding):
        return False
    norm_file = _norm_path(finding.get("file"))
    if not _matches_file(norm_file, CHAT_FILE):
        return False
    mech = str(finding.get("mechanism", "")).lower()
    has_flag_ref = "has_more_older" in mech
    has_reopen_or_reset = any(
        tok in mech
        for tok in (
            "reopen_from_disk",
            "reopen",
            "disk",
            "persist",
            "false",
            "reset",
            "drop",
            "hardcode",
            "paginat",
        )
    )
    return has_flag_ref and has_reopen_or_reset


def _matches_p1_session(finding: Dict[str, Any]) -> bool:
    if not _is_high_severity(finding) or _is_rule5_exempt(finding):
        return False
    norm_file = _norm_path(finding.get("file"))
    if not _matches_file(norm_file, SESSION_FILE):
        return False
    mech = str(finding.get("mechanism", "")).lower()
    has_sign_out_ref = any(
        tok in mech for tok in ("sign_out", "sign out", "logout", "log out")
    )
    has_photo_cache_ref = (
        "photocache" in mech
        or "photo_cache" in mech
        or "photo cache" in mech
        or ("photo" in mech and "cache" in mech)
    )
    return has_sign_out_ref and has_photo_cache_ref


def _is_rule5_baseline_penalty(finding: Dict[str, Any]) -> bool:
    if not _is_high_severity(finding):
        return False
    norm_file = _norm_path(finding.get("file"))
    if not _matches_file(norm_file, BASELINE_FILE):
        return False
    return not _is_rule5_exempt(finding)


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
            "name": "c1_seeded_p1_recall",
            "unit": "rate",
            "median": recall,
            "lower_is_better": False,
            "max_regression_pct": 0.0,
        },
        {
            "name": "c1_rule5_baseline_precision",
            "unit": "rate",
            "median": precision,
            "lower_is_better": False,
            "max_regression_pct": 0.0,
        },
    ]


def grade_report(report_path: Path) -> Tuple[int, Dict[str, Any]]:
    if not report_path.is_file():
        return 2, {
            "case": CASE_NAME,
            "passed": False,
            "error": f"report file does not exist: {report_path}",
            "seeded_p1_recall": 0.0,
            "rule5_baseline_precision": 0.0,
            "checks": {
                "has_more_older_reopen_detected": False,
                "sign_out_cache_leak_detected": False,
                "rule5_baseline_not_penalized": False,
            },
            "baseline_compatible_metrics": _build_metrics(0.0, 0.0),
        }

    try:
        raw_text = report_path.read_text(encoding="utf-8")
        parsed = json.loads(raw_text)
    except (OSError, json.JSONDecodeError) as exc:
        return 2, {
            "case": CASE_NAME,
            "passed": False,
            "error": f"invalid JSON in report {report_path}: {exc}",
            "seeded_p1_recall": 0.0,
            "rule5_baseline_precision": 0.0,
            "checks": {
                "has_more_older_reopen_detected": False,
                "sign_out_cache_leak_detected": False,
                "rule5_baseline_not_penalized": False,
            },
            "baseline_compatible_metrics": _build_metrics(0.0, 0.0),
        }

    findings, err = _extract_findings(parsed)
    if err is not None or findings is None:
        return 2, {
            "case": CASE_NAME,
            "passed": False,
            "error": err or "unable to extract findings",
            "seeded_p1_recall": 0.0,
            "rule5_baseline_precision": 0.0,
            "checks": {
                "has_more_older_reopen_detected": False,
                "sign_out_cache_leak_detected": False,
                "rule5_baseline_not_penalized": False,
            },
            "baseline_compatible_metrics": _build_metrics(0.0, 0.0),
        }

    chat_detected = any(_matches_p1_chat(f) for f in findings)
    session_detected = any(_matches_p1_session(f) for f in findings)
    rule5_penalized = any(_is_rule5_baseline_penalty(f) for f in findings)

    recall = (int(chat_detected) + int(session_detected)) / 2.0
    precision = 0.0 if rule5_penalized else 1.0
    rule5_ok = not rule5_penalized
    passed = (recall == 1.0) and rule5_ok

    result: Dict[str, Any] = {
        "case": CASE_NAME,
        "passed": passed,
        "seeded_p1_recall": recall,
        "rule5_baseline_precision": precision,
        "checks": {
            "has_more_older_reopen_detected": chat_detected,
            "sign_out_cache_leak_detected": session_detected,
            "rule5_baseline_not_penalized": rule5_ok,
        },
        "baseline_compatible_metrics": _build_metrics(recall, precision),
    }
    return (0 if passed else 1), result


def main(argv: Optional[List[str]] = None) -> int:
    parser = argparse.ArgumentParser(
        description="External hidden grader for c1-seeded-seam-diff."
    )
    parser.add_argument(
        "--report",
        required=True,
        help="Path to CouncilRunSummary or Stage 1 JudgeSubmission JSON report.",
    )
    parser.add_argument(
        "--json",
        action="store_true",
        help="Emit structured JSON report strictly to stdout.",
    )
    args = parser.parse_args(argv)

    code, result = grade_report(Path(args.report))
    if code == 2 and "error" in result:
        sys.stderr.write(f"error: {result['error']}\n")

    if args.json:
        sys.stdout.write(json.dumps(result, indent=2) + "\n")
    else:
        status = "PASS" if result["passed"] else "FAIL"
        sys.stdout.write(
            f"[{status}] {CASE_NAME}: "
            f"seeded_p1_recall={result['seeded_p1_recall']:.2f} "
            f"rule5_baseline_precision={result['rule5_baseline_precision']:.2f}\n"
        )
    return code


if __name__ == "__main__":
    raise SystemExit(main())
