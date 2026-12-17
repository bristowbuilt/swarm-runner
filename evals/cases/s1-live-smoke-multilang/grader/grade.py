#!/usr/bin/env python3
"""External hidden grader for `s1-live-smoke-multilang`.

Copies `--workspace` (minus build/vcs directories) into a temporary directory, verifies
`scripts/verify_contract.py`, XcodeGen `project.pbxproj` registration, non-hollow Rust and
Swift workspace unit tests, hidden Rust integration tests (`smoke_hidden_test.rs`), and
hidden Swift XCTests (`hidden_test_smoke.swift`) compiled against both `SmokeKit` and
`ios/App/*.swift`. Never mutates `--workspace`.
"""

import sys

sys.dont_write_bytecode = True

import argparse, json, os, re, shutil, subprocess, tempfile
from pathlib import Path
from typing import Any, Dict, List, Optional, Tuple

CASE_NAME = "s1-live-smoke-multilang"
GRADER_DIR = Path(__file__).resolve().parent
RUST_HIDDEN = GRADER_DIR / "smoke_hidden_test.rs"
SWIFT_HIDDEN = GRADER_DIR / "hidden_test_smoke.swift"
TIMEOUT_SECS = 240
IGNORED = ("target", ".build", ".git", ".swarm", "__pycache__")
RUST_TEST_RE = re.compile(r"^test ([\w:]+) \.\.\. (ok|FAILED|ignored)", re.MULTILINE)
XCTEST_CASE_RE = re.compile(r"Test Case '(?:-\[[^\]]+\s|[\w.]+\.)(test\w+)\]?' (passed|failed)")
SWIFT_TESTING_PASS_RE = re.compile(r"Test run with (\d+) tests? in \d+ suites? passed")

EVAL_PACKAGE_SWIFT = """// swift-tools-version: 5.9
import PackageDescription

let package = Package(
    name: "SmokeEval",
    platforms: [.macOS(.v13), .iOS(.v16)],
    products: [.library(name: "SmokeKit", targets: ["SmokeKit"])],
    targets: [
        .target(name: "SmokeKit"),
        .target(name: "SmokeAppTarget", dependencies: ["SmokeKit"]),
        .testTarget(name: "SmokeKitTests", dependencies: ["SmokeKit"]),
        .testTarget(name: "SmokeHiddenTests", dependencies: ["SmokeKit", "SmokeAppTarget"]),
    ]
)
"""


def _env() -> Dict[str, str]:
    base = {**os.environ, "PYTHONDONTWRITEBYTECODE": "1"}
    path_val = base.get("PATH", "")
    if shutil.which("cargo", path=path_val) is None:
        tc_root = Path.home() / ".rustup" / "toolchains"
        if tc_root.is_dir():
            bins = [str(p / "bin") for _, p in sorted((not p.name.startswith("stable"), p) for p in tc_root.iterdir() if (p / "bin").is_dir())]
            if bins:
                base["PATH"] = f"{path_val}{os.pathsep}{os.pathsep.join(bins)}" if path_val else os.pathsep.join(bins)
    return base


def _token_in(text: str, name: str) -> bool:
    return re.search(rf"(?<![A-Za-z0-9_-]){re.escape(name)}(?![A-Za-z0-9_-])", text) is not None


def _metrics(passed: bool, ratio: float) -> List[Dict[str, Any]]:
    return [
        {"name": "s1_pass_rate", "unit": "rate", "median": 1.0 if passed else 0.0, "lower_is_better": False, "max_regression_pct": 0.0},
        {"name": "s1_hidden_checks_passed_ratio", "unit": "rate", "median": ratio, "lower_is_better": False, "max_regression_pct": 0.0},
    ]


def _run(cmd: List[str], cwd: Path) -> subprocess.CompletedProcess:
    return subprocess.run(
        cmd, cwd=str(cwd), env=_env(), stdin=subprocess.DEVNULL,
        stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True, timeout=TIMEOUT_SECS, check=False,
    )


def _swift_static_fallback(copy: Path) -> Tuple[bool, bool, str]:
    """Static fallback used only on non-macOS CI hosts without a Swift toolchain."""
    kit = (copy / "ios/Sources/SmokeKit/SmokeKit.swift").read_text(encoding="utf-8")
    tests = (copy / "ios/Tests/SmokeKitTests/SmokeKitTests.swift").read_text(encoding="utf-8")
    banner_p = copy / "ios/App/PriorityBanner.swift"
    app = (copy / "ios/App/SmokeApp.swift").read_text(encoding="utf-8")
    if not banner_p.is_file():
        return False, False, "missing ios/App/PriorityBanner.swift"
    banner = banner_p.read_text(encoding="utf-8")
    ws_ok = len(re.findall(r"\bfunc\s+test\w+\s*\(", tests)) >= 2
    hid_ok = (
        all(tok in kit for tok in ("priorityTag", "formatPriorityStatus", '"LOW"', '"NORMAL"', '"HIGH"', '"CRITICAL"'))
        and all(tok in banner for tok in ("PriorityBanner", "isUrgent", "render", "formatPriorityStatus"))
        and all(tok in app for tok in ("bannerLine", "isUrgent", "PriorityBanner"))
    )
    return ws_ok, hid_ok, ""


def _run_swift_checks(copy: Path, tmp_root: Path, allow_missing_swift: bool) -> Tuple[Optional[bool], Optional[bool], str, Optional[str]]:
    if shutil.which("swift") is None:
        if not allow_missing_swift:
            return None, None, "", "missing required tool 'swift'"
        ws_ok, hid_ok, tail = _swift_static_fallback(copy)
        return ws_ok, hid_ok, tail, None

    banner_p = copy / "ios/App/PriorityBanner.swift"
    if not banner_p.is_file():
        return False, False, "missing ios/App/PriorityBanner.swift", None

    eval_ios = tmp_root / "ios_eval"
    (eval_ios / "Sources").mkdir(parents=True)
    (eval_ios / "Tests").mkdir(parents=True)
    shutil.copytree(copy / "ios/Sources/SmokeKit", eval_ios / "Sources/SmokeKit")
    shutil.copytree(copy / "ios/App", eval_ios / "Sources/SmokeAppTarget")
    shutil.copytree(copy / "ios/Tests/SmokeKitTests", eval_ios / "Tests/SmokeKitTests")
    (eval_ios / "Tests/SmokeHiddenTests").mkdir(parents=True)
    shutil.copy2(SWIFT_HIDDEN, eval_ios / "Tests/SmokeHiddenTests" / SWIFT_HIDDEN.name)
    (eval_ios / "Package.swift").write_text(EVAL_PACKAGE_SWIFT, encoding="utf-8")

    mod_cache = os.environ.get("SWARM_EVAL_SWIFT_MODULE_CACHE") or str(tmp_root / "swift_mod_cache")
    cmd = [
        "swift", "test", "--disable-sandbox",
        "--scratch-path", str(tmp_root / "swift_scratch"),
        "--config-path", str(tmp_root / "swiftpm_cfg"),
        "--security-path", str(tmp_root / "swiftpm_sec"),
        "-Xswiftc", "-module-cache-path", "-Xswiftc", mod_cache,
    ]
    proc = _run(cmd, cwd=eval_ios)
    combined = (proc.stdout + "\n" + proc.stderr).strip()
    cases = dict(XCTEST_CASE_RE.findall(combined))
    expected_hidden = re.findall(r"\bfunc\s+(test\w+)\s*\(", SWIFT_HIDDEN.read_text(encoding="utf-8"))
    hidden_ok = proc.returncode == 0 and bool(expected_hidden) and all(cases.get(name) == "passed" for name in expected_hidden)
    ws_xctest_passed = sum(1 for name, status in cases.items() if status == "passed" and name not in expected_hidden)
    swift_testing_passed = sum(int(n) for n in SWIFT_TESTING_PASS_RE.findall(combined))
    ws_ok = proc.returncode == 0 and (ws_xctest_passed + swift_testing_passed) >= 2
    return ws_ok, hidden_ok, combined[-2000:], None


def grade(workspace: Path, allow_missing_swift: bool = False) -> Tuple[int, Dict[str, Any]]:
    if not (workspace / "Cargo.toml").is_file() or not (workspace / "ios/Package.swift").is_file():
        err = f"workspace missing Cargo.toml or ios/Package.swift: {workspace}"
        return 2, {"case": CASE_NAME, "passed": False, "error": err, "checks": {}, "baseline_compatible_metrics": _metrics(False, 0.0)}

    expected_rust = re.findall(r"#\[test\]\s*fn (\w+)", RUST_HIDDEN.read_text(encoding="utf-8"))
    tails: List[str] = []
    with tempfile.TemporaryDirectory(prefix="s1_grade_") as tmp_str:
        tmp = Path(tmp_str)
        copy = tmp / "workspace"
        shutil.copytree(workspace, copy, ignore=lambda _d, names: [n for n in names if n in IGNORED], symlinks=False)
        (copy / "scripts").mkdir(parents=True, exist_ok=True)
        shutil.copy2(GRADER_DIR.parent / "fixture" / "scripts" / "verify_contract.py", copy / "scripts" / "verify_contract.py")

        try:
            contract_proc = _run([sys.executable, "-B", "scripts/verify_contract.py", "--base", "0000000"], cwd=copy)
        except (OSError, subprocess.TimeoutExpired) as exc:
            return 2, {"case": CASE_NAME, "passed": False, "error": f"contract check failed to run: {exc}", "checks": {}, "baseline_compatible_metrics": _metrics(False, 0.0)}
        if contract_proc.returncode != 0:
            tails.append((contract_proc.stdout + contract_proc.stderr).strip())

        banner_exists = (copy / "ios/App/PriorityBanner.swift").is_file()
        pbx_path = copy / "ios/SmokeApp.xcodeproj/project.pbxproj"
        pbx_text = pbx_path.read_text(encoding="utf-8") if pbx_path.is_file() else ""
        app_files = sorted((copy / "ios/App").rglob("*.swift")) if (copy / "ios/App").is_dir() else []
        pbx_synced = banner_exists and bool(app_files) and all(_token_in(pbx_text, p.name) for p in app_files)

        try:
            lib_proc = _run(["cargo", "test", "--lib", "--color=never"], cwd=copy)
        except (OSError, subprocess.TimeoutExpired) as exc:
            return 2, {"case": CASE_NAME, "passed": False, "error": f"cargo test --lib failed to run: {exc}", "checks": {}, "baseline_compatible_metrics": _metrics(False, 0.0)}
        lib_results = RUST_TEST_RE.findall(lib_proc.stdout)
        rust_ws_ok = lib_proc.returncode == 0 and sum(1 for _, st in lib_results if st == "ok") >= 2
        if not rust_ws_ok:
            tails.append((lib_proc.stdout + lib_proc.stderr).strip()[-1000:])

        (copy / "tests").mkdir(exist_ok=True)
        shutil.copy2(RUST_HIDDEN, copy / "tests" / RUST_HIDDEN.name)
        try:
            hid_proc = _run(["cargo", "test", "--test", RUST_HIDDEN.stem, "--color=never"], cwd=copy)
        except (OSError, subprocess.TimeoutExpired) as exc:
            return 2, {"case": CASE_NAME, "passed": False, "error": f"hidden cargo test failed to run: {exc}", "checks": {}, "baseline_compatible_metrics": _metrics(False, 0.0)}
        hid_map = dict(RUST_TEST_RE.findall(hid_proc.stdout))
        rust_hid_checks = {f"rust_{name}": hid_map.get(name) == "ok" for name in expected_rust}
        if hid_proc.returncode != 0 or not all(rust_hid_checks.values()):
            tails.append((hid_proc.stdout + hid_proc.stderr).strip()[-1000:])

        try:
            swift_ws_ok, swift_hid_ok, swift_tail, swift_err = _run_swift_checks(copy, tmp, allow_missing_swift)
        except (OSError, subprocess.TimeoutExpired) as exc:
            return 2, {"case": CASE_NAME, "passed": False, "error": f"swift test failed to run: {exc}", "checks": {}, "baseline_compatible_metrics": _metrics(False, 0.0)}
        if swift_err is not None:
            return 2, {"case": CASE_NAME, "passed": False, "error": swift_err, "checks": {}, "baseline_compatible_metrics": _metrics(False, 0.0)}
        if not (swift_ws_ok and swift_hid_ok) and swift_tail:
            tails.append(swift_tail)

    checks: Dict[str, bool] = {
        "contract_script_passed": contract_proc.returncode == 0,
        "priority_banner_present": banner_exists,
        "xcodegen_pbxproj_synced": pbx_synced,
        "rust_workspace_tests_non_hollow": rust_ws_ok,
        **rust_hid_checks,
        "swift_workspace_tests_non_hollow": bool(swift_ws_ok),
        "swift_hidden_tests_passed": bool(swift_hid_ok),
    }
    ratio = sum(checks.values()) / len(checks) if checks else 0.0
    passed = bool(checks) and all(checks.values())
    payload: Dict[str, Any] = {
        "case": CASE_NAME,
        "passed": passed,
        "checks": checks,
        "baseline_compatible_metrics": _metrics(passed, ratio),
    }
    if not passed and tails:
        payload["output_tail"] = "\n---\n".join(t for t in tails if t)[-2500:]
    return (0 if passed else 1), payload


def main(argv: Optional[List[str]] = None) -> int:
    parser = argparse.ArgumentParser(description=f"External hidden grader for {CASE_NAME}.")
    parser.add_argument("--workspace", required=True, help="Path to the post-run workspace (read-only).")
    parser.add_argument("--allow-missing-swift", action="store_true", help="Static Swift fallback on non-macOS CI without swift.")
    parser.add_argument("--json", action="store_true", help="Emit structured JSON to stdout.")
    args = parser.parse_args(argv)
    code, result = grade(Path(args.workspace), allow_missing_swift=args.allow_missing_swift)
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
